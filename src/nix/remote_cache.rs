use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use serde_json::{Map, Value};

use crate::resolution::{NixFailure, NixFailureKind, NixToolchainPort};

use super::{NixCliAdapter, check_command_output, format_command};

pub(crate) const DEFAULT_REMOTE_CACHE: &str = "https://cache.nixos.org";

#[derive(Debug, Default)]
pub(crate) struct RemoteCacheMemo {
    pub recursive_missing: BTreeMap<(String, String), String>,
    pub recursive_ok: BTreeSet<(String, String)>,
    pub path_info: BTreeMap<(String, String), Option<Vec<String>>>,
}

pub(crate) fn missing_remote_path(
    adapter: &NixCliAdapter,
    cwd: &Path,
    installable: &str,
    store_urls: &[String],
) -> Result<Option<String>, NixFailure> {
    let urls: Vec<String> = if store_urls.is_empty() {
        vec![DEFAULT_REMOTE_CACHE.to_string()]
    } else {
        store_urls.to_vec()
    };

    let out_path = adapter.eval_raw(cwd, &format!("{installable}.outPath"))?;

    // Fast path: a complete closure in one cache.  A memo hit means this
    // package's closure was already proven available in this execution.
    for url in &urls {
        if adapter
            .remote_cache_memo
            .borrow()
            .recursive_ok
            .contains(&(url.clone(), out_path.clone()))
        {
            return Ok(None);
        }

        let key = (url.clone(), out_path.clone());
        if let Some(missing) = adapter
            .remote_cache_memo
            .borrow()
            .recursive_missing
            .get(&key)
        {
            if urls.len() == 1 {
                return Ok(Some(missing.clone()));
            }
            continue;
        }
        let args = [
            "path-info",
            "--recursive",
            "--store",
            url.as_str(),
            out_path.as_str(),
        ];
        let safe_url = crate::policy::redacted_cache(url);
        let command = format_command("nix", &args).replace(url, &safe_url);
        let fallback = format!("remote binary cache '{safe_url}' query failed");
        let out = run_store_query(adapter, cwd, &args, url)?;
        if let Err(mut error) = check_command_output(&command, &out, Some(&fallback)) {
            error.stderr = error.stderr.replace(url, &safe_url);
            error.summary = error.summary.replace(url, &safe_url);
            if error.kind != NixFailureKind::EvalOrBuildFailure
                || (urls.len() == 1 && !is_missing_path_error(&error.stderr))
            {
                return Err(error);
            }
            if is_missing_path_error(&error.stderr) {
                let missing = error
                    .stderr
                    .lines()
                    .filter(|line| is_missing_path_error(line))
                    .find_map(|line| line.split_once("/nix/store/"))
                    .map(|(_, name)| name.split([' ', '\'', '"']).next().unwrap_or_default())
                    .filter(|name| !name.is_empty())
                    .unwrap_or(&out_path)
                    .to_owned();
                adapter
                    .remote_cache_memo
                    .borrow_mut()
                    .recursive_missing
                    .insert(key, missing.clone());
                if urls.len() == 1 {
                    return Ok(Some(missing));
                }
            }
        } else {
            adapter
                .remote_cache_memo
                .borrow_mut()
                .recursive_ok
                .insert((url.clone(), out_path.clone()));
            return Ok(None);
        }
    }

    // Split-cache closure BFS: each store path is queried at most once per
    // cache during this run, even when several packages share dependencies.
    let mut visited: BTreeSet<String> = BTreeSet::new();
    let mut frontier = vec![out_path];
    while !frontier.is_empty() {
        let unresolved: Vec<String> = frontier
            .drain(..)
            .filter(|path| visited.insert(path.clone()))
            .collect();
        if unresolved.is_empty() {
            break;
        }

        let mut unresolved = unresolved;
        let mut next_refs = BTreeSet::new();
        for url in &urls {
            if unresolved.is_empty() {
                break;
            }
            let query_paths = uncached_paths(&adapter.remote_cache_memo.borrow(), url, &unresolved);
            if !query_paths.is_empty() {
                query_and_memoize_paths(adapter, cwd, url, &query_paths)?;
            }

            let mut found = BTreeSet::new();
            for path in &unresolved {
                let key = (url.clone(), path.clone());
                if let Some(Some(refs)) = adapter.remote_cache_memo.borrow().path_info.get(&key) {
                    found.insert(path.clone());
                    next_refs.extend(refs.iter().cloned());
                }
            }
            unresolved.retain(|path| !found.contains(path));
        }

        if let Some(path) = unresolved.into_iter().next() {
            return Ok(Some(path));
        }
        frontier.extend(next_refs);
    }
    Ok(None)
}

fn run_store_query(
    adapter: &NixCliAdapter,
    cwd: &Path,
    args: &[&str],
    url: &str,
) -> Result<crate::shared::process::CommandOutput, NixFailure> {
    adapter
        .run_raw_command(cwd, args, false)
        .map_err(|mut error| {
            let safe = crate::policy::redacted_cache(url);
            error.command = error.command.replace(url, &safe);
            error.summary = error.summary.replace(url, &safe);
            error.stderr = error.stderr.replace(url, &safe);
            error
        })
}

fn query_and_memoize_paths(
    adapter: &NixCliAdapter,
    cwd: &Path,
    store_url: &str,
    paths: &[String],
) -> Result<(), NixFailure> {
    let use_json_format = adapter.supports_json_format.get();
    let mut args = build_path_info_args(store_url, paths, use_json_format);
    let mut out = run_store_query(adapter, cwd, &args, store_url)?;
    if !out.status.success()
        && use_json_format
        && is_unrecognised_json_format_error(&out.stderr_lossy())
    {
        adapter.supports_json_format.set(false);
        args = build_path_info_args(store_url, paths, false);
        out = run_store_query(adapter, cwd, &args, store_url)?;
    }

    let display = crate::policy::redacted_cache(store_url);
    let command = format_command("nix", &args).replace(store_url, &display);
    let fallback = format!("remote binary cache '{display}' query failed");
    let parsed = match check_command_output(&command, &out, Some(&fallback)) {
        Ok((stdout, _)) => parse_path_info(&stdout).unwrap_or_default(),
        Err(mut error) => {
            error.stderr = error.stderr.replace(store_url, &display);
            error.summary = error.summary.replace(store_url, &display);
            if error.kind == NixFailureKind::NetworkInconclusive {
                return Err(error);
            }
            let parsed = parse_path_info(&error.stdout);
            if parsed.is_none() && !is_missing_path_error(&error.stderr) {
                return Err(error);
            }
            parsed.unwrap_or_default()
        }
    };

    let mut memo = adapter.remote_cache_memo.borrow_mut();
    for path in paths {
        memo.path_info.insert(
            (store_url.to_string(), path.clone()),
            parsed.get(path).cloned(),
        );
    }
    Ok(())
}

fn build_path_info_args<'a>(
    store_url: &'a str,
    paths: &'a [String],
    use_json_format: bool,
) -> Vec<&'a str> {
    let mut args = Vec::with_capacity(4 + usize::from(use_json_format) * 2 + paths.len());
    args.extend(["path-info", "--json"]);
    if use_json_format {
        args.extend(["--json-format", "1"]);
    }
    args.extend(["--store", store_url]);
    args.extend(paths.iter().map(String::as_str));
    args
}

fn is_unrecognised_json_format_error(stderr: &str) -> bool {
    let lower = stderr.to_ascii_lowercase();
    lower.contains("--json-format")
        && (lower.contains("unrecognised")
            || lower.contains("unrecognized")
            || lower.contains("unknown"))
}

fn is_missing_path_error(stderr: &str) -> bool {
    let lower = stderr.to_ascii_lowercase();
    const PATTERNS: &[&str] = &[
        "does not exist",
        "is not valid",
        "no such path",
        "404",
        "not found",
    ];
    PATTERNS.iter().any(|pattern| lower.contains(pattern))
}

fn parse_path_info(stdout: &str) -> Option<BTreeMap<String, Vec<String>>> {
    let value = serde_json::from_str::<Value>(stdout.trim()).ok()?;
    let mut result = BTreeMap::new();

    match value {
        Value::Object(object) => {
            for (path, info) in object {
                if let Some(info) = info.as_object() {
                    if info.get("valid").and_then(Value::as_bool) == Some(false) {
                        continue;
                    }
                    result.insert(path, extract_references(info));
                }
            }
            Some(result)
        }
        Value::Array(items) => {
            for item in items {
                let Some(info) = item.as_object() else {
                    continue;
                };
                if info.get("valid").and_then(Value::as_bool) == Some(false) {
                    continue;
                }
                if let Some(path) = info.get("path").and_then(Value::as_str) {
                    result.insert(path.to_string(), extract_references(info));
                }
            }
            Some(result)
        }
        _ => None,
    }
}

fn extract_references(info: &Map<String, Value>) -> Vec<String> {
    info.get("references")
        .and_then(Value::as_array)
        .map(|values| {
            values
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

fn uncached_paths(memo: &RemoteCacheMemo, store_url: &str, paths: &[String]) -> Vec<String> {
    paths
        .iter()
        .filter(|path| {
            !memo
                .path_info
                .contains_key(&(store_url.to_string(), (*path).clone()))
        })
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_object_and_legacy_array_path_info_formats() {
        let object_parsed = parse_path_info(
            r#"{"/nix/store/root":{"references":["/nix/store/base"]},"/nix/store/missing":null}"#,
        )
        .expect("object path-info JSON");
        assert_eq!(
            object_parsed.get("/nix/store/root"),
            Some(&vec!["/nix/store/base".to_string()])
        );
        assert!(!object_parsed.contains_key("/nix/store/missing"));

        let array_parsed = parse_path_info(
            r#"[{"path":"/nix/store/root","references":["/nix/store/base"]},{"path":"/nix/store/leaf","valid":true,"references":[]},{"path":"/nix/store/missing","valid":false}]"#,
        )
        .expect("legacy array path-info JSON");
        assert_eq!(
            array_parsed.get("/nix/store/root"),
            Some(&vec!["/nix/store/base".to_string()])
        );
        assert_eq!(array_parsed.get("/nix/store/leaf"), Some(&Vec::new()));
        assert!(!array_parsed.contains_key("/nix/store/missing"));

        assert!(parse_path_info("not json").is_none());
        assert!(parse_path_info("").is_none());
    }

    #[test]
    fn detects_unrecognised_json_format_flag() {
        assert!(is_unrecognised_json_format_error(
            "error: unrecognised flag '--json-format'"
        ));
        assert!(is_unrecognised_json_format_error(
            "error: unrecognized flag '--json-format'"
        ));
        assert!(is_unrecognised_json_format_error(
            "error: unknown option '--json-format'"
        ));
        assert!(!is_unrecognised_json_format_error(
            "error: unrecognised flag '--other'"
        ));
        assert!(!is_unrecognised_json_format_error(
            "error: path '/nix/store/missing' is not valid"
        ));

        let paths = vec!["/nix/store/root".to_string()];
        let with_flag = build_path_info_args("https://cache.example", &paths, true);
        assert!(with_flag.contains(&"--json-format"));
        let without_flag = build_path_info_args("https://cache.example", &paths, false);
        assert!(!without_flag.contains(&"--json-format"));
        assert!(NixCliAdapter::new().supports_json_format.get());
    }

    #[test]
    fn distinguishes_missing_path_stderr_from_fatal_error() {
        assert!(is_missing_path_error(
            "error: path '/nix/store/abc-foo' is not valid"
        ));
        assert!(is_missing_path_error(
            "error: store path '/nix/store/abc-foo' does not exist"
        ));
        assert!(is_missing_path_error(
            "error: no such path '/nix/store/abc-foo'"
        ));
        assert!(is_missing_path_error(
            "error: HTTP error 404 fetching narinfo"
        ));
        assert!(is_missing_path_error("error: narinfo not found"));

        assert!(!is_missing_path_error("error: unrecognised flag '--bogus'"));
        assert!(!is_missing_path_error(
            "error: cannot open connection to remote store 'https://cache.invalid'"
        ));
        assert!(!is_missing_path_error("error: invalid URI 'not-a-uri'"));
        assert!(!is_missing_path_error(""));
    }

    #[test]
    fn memoized_shared_paths_are_not_scheduled_again() {
        let mut memo = RemoteCacheMemo::default();
        let paths = vec!["/nix/store/root".to_string(), "/nix/store/base".to_string()];
        assert_eq!(
            uncached_paths(&memo, "https://cache.example", &paths),
            paths
        );
        memo.path_info.insert(
            (
                "https://cache.example".to_string(),
                "/nix/store/root".to_string(),
            ),
            Some(vec!["/nix/store/base".to_string()]),
        );
        memo.path_info.insert(
            (
                "https://cache.example".to_string(),
                "/nix/store/base".to_string(),
            ),
            Some(Vec::new()),
        );
        assert!(uncached_paths(&memo, "https://cache.example", &paths).is_empty());
    }
}

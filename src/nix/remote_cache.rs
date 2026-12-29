use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;

use serde_json::{Map, Value};

use crate::resolution::{BuildProbePort, NixFailure, NixFailureKind};

use super::{
    NetworkCheckMode, NixCliAdapter, check_command_output, contains_ascii_ci, format_command,
    run_process,
};

const DEFAULT_REMOTE_CACHE: &str = "https://cache.nixos.org";

const MISSING_PATH_PATTERNS: &[&str] = &[
    "does not exist",
    "is not valid",
    "no such path",
    "404",
    "not found",
];

#[derive(Debug, Default)]
pub(crate) struct RemoteCacheMemo {
    pub(crate) recursive_missing: HashMap<String, HashMap<String, String>>,
    pub(crate) recursive_ok: HashMap<String, HashSet<String>>,
    pub(crate) path_info: HashMap<String, HashMap<String, Option<Vec<String>>>>,
}

impl RemoteCacheMemo {
    fn is_recursive_ok(&self, url: &str, out_path: &str) -> bool {
        self.recursive_ok
            .get(url)
            .is_some_and(|paths| paths.contains(out_path))
    }

    fn recursive_missing(&self, url: &str, out_path: &str) -> Option<&str> {
        self.recursive_missing
            .get(url)
            .and_then(|paths| paths.get(out_path))
            .map(String::as_str)
    }

    fn has_path_info(&self, url: &str, path: &str) -> bool {
        self.path_info
            .get(url)
            .is_some_and(|paths| paths.contains_key(path))
    }
}

pub(crate) fn missing_remote_path(
    adapter: &NixCliAdapter,
    cwd: &Path,
    installable: &str,
    store_urls: &[String],
) -> Result<Option<String>, NixFailure> {
    let urls: Vec<&str> = if store_urls.is_empty() {
        vec![DEFAULT_REMOTE_CACHE]
    } else {
        store_urls.iter().map(String::as_str).collect()
    };

    let out_path = adapter.eval_raw(cwd, &format!("{installable}.outPath"))?;

    // Fast path: a complete closure in one cache. A memo hit means this
    // package's closure was already proven available in this execution.
    if let Some(result) = probe_recursive_fast_path(adapter, cwd, &urls, &out_path)? {
        return Ok(result);
    }

    // Split-cache closure BFS: each store path is queried at most once per
    // cache during this run, even when several packages share dependencies.
    split_cache_closure_bfs(adapter, cwd, &urls, out_path)
}

/// Returns `Ok(Some(outcome))` when the fast path decided availability, or
/// `Ok(None)` when multiple caches need split-closure BFS.
fn probe_recursive_fast_path(
    adapter: &NixCliAdapter,
    cwd: &Path,
    urls: &[&str],
    out_path: &str,
) -> Result<Option<Option<String>>, NixFailure> {
    for &url in urls {
        {
            let memo = adapter.remote_cache_memo.borrow();
            if memo.is_recursive_ok(url, out_path) {
                return Ok(Some(None));
            }
            if let Some(missing) = memo.recursive_missing(url, out_path) {
                if urls.len() == 1 {
                    return Ok(Some(Some(missing.to_owned())));
                }
                continue;
            }
        }

        let mut args = vec!["path-info", "--recursive"];
        args.extend(super::REMOTE_METADATA_OPTIONS);
        args.extend(["--store", url, out_path]);
        let safe_url = crate::policy::redacted_cache(url);
        let fallback = format!("remote binary cache '{safe_url}' query failed");
        let out = run_store_query(cwd, &args, url)?;
        if let Err(mut error) = check_command_output(
            || crate::policy::redact_cache_url_in(&format_command("nix", &args), url),
            &out,
            Some(&fallback),
            NetworkCheckMode::AlsoWarnOnSuccess,
        ) {
            redact_failure(&mut error, url);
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
                    .unwrap_or(out_path)
                    .to_owned();
                adapter
                    .remote_cache_memo
                    .borrow_mut()
                    .recursive_missing
                    .entry(url.to_owned())
                    .or_default()
                    .insert(out_path.to_owned(), missing.clone());
                if urls.len() == 1 {
                    return Ok(Some(Some(missing)));
                }
            }
        } else {
            adapter
                .remote_cache_memo
                .borrow_mut()
                .recursive_ok
                .entry(url.to_owned())
                .or_default()
                .insert(out_path.to_owned());
            return Ok(Some(None));
        }
    }
    Ok(None)
}

fn split_cache_closure_bfs(
    adapter: &NixCliAdapter,
    cwd: &Path,
    urls: &[&str],
    out_path: String,
) -> Result<Option<String>, NixFailure> {
    let mut visited: HashSet<String> = HashSet::new();
    let mut frontier = vec![out_path];
    while !frontier.is_empty() {
        let mut unresolved: Vec<String> = Vec::with_capacity(frontier.len());
        for path in frontier.drain(..) {
            if visited.insert(path.clone()) {
                unresolved.push(path);
            }
        }
        if unresolved.is_empty() {
            break;
        }

        let mut next_refs = BTreeSet::new();
        for &url in urls {
            if unresolved.is_empty() {
                break;
            }
            let query_paths: Vec<String> = {
                let memo = adapter.remote_cache_memo.borrow();
                uncached_paths(&memo, url, &unresolved)
                    .into_iter()
                    .map(str::to_owned)
                    .collect()
            };
            if !query_paths.is_empty() {
                query_and_memoize_paths(adapter, cwd, url, &query_paths)?;
            }

            let memo = adapter.remote_cache_memo.borrow();
            let by_path = memo.path_info.get(url);
            unresolved.retain(|path| {
                if let Some(Some(refs)) = by_path.and_then(|map| map.get(path)) {
                    next_refs.extend(refs.iter().cloned());
                    false
                } else {
                    true
                }
            });
        }

        if let Some(path) = unresolved.into_iter().next() {
            return Ok(Some(path));
        }
        frontier.extend(next_refs);
    }
    Ok(None)
}

fn redact_failure(error: &mut NixFailure, raw_url: &str) {
    error.command = crate::policy::redact_cache_url_in(&error.command, raw_url);
    error.summary = crate::policy::redact_cache_url_in(&error.summary, raw_url);
    error.stderr = crate::policy::redact_cache_url_in(&error.stderr, raw_url);
    error.stdout = crate::policy::redact_cache_url_in(&error.stdout, raw_url);
}

fn run_store_query(
    cwd: &Path,
    args: &[&str],
    url: &str,
) -> Result<crate::shared::process::CommandOutput, NixFailure> {
    run_process(cwd, "nix", args, false).map_err(|mut error| {
        redact_failure(&mut error, url);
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
    let mut out = run_store_query(cwd, &args, store_url)?;
    if !out.status.success()
        && use_json_format
        && is_unrecognised_json_format_error(&out.stderr_lossy())
    {
        adapter.supports_json_format.set(false);
        args = build_path_info_args(store_url, paths, false);
        out = run_store_query(cwd, &args, store_url)?;
    }

    let display = crate::policy::redacted_cache(store_url);
    let fallback = format!("remote binary cache '{display}' query failed");
    let parsed = match check_command_output(
        || crate::policy::redact_cache_url_in(&format_command("nix", &args), store_url),
        &out,
        Some(&fallback),
        NetworkCheckMode::AlsoWarnOnSuccess,
    ) {
        Ok((stdout, _)) => parse_path_info_output(&stdout, &args, store_url)?,
        Err(mut error) => {
            redact_failure(&mut error, store_url);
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
    let entries = memo.path_info.entry(store_url.to_owned()).or_default();
    for path in paths {
        entries.insert(path.clone(), parsed.get(path).cloned());
    }
    Ok(())
}

fn build_path_info_args<'a>(
    store_url: &'a str,
    paths: &'a [String],
    use_json_format: bool,
) -> Vec<&'a str> {
    let mut args = Vec::with_capacity(
        4 + super::REMOTE_METADATA_OPTIONS.len() + usize::from(use_json_format) * 2 + paths.len(),
    );
    args.extend(["path-info", "--json"]);
    if use_json_format {
        args.extend(["--json-format", "1"]);
    }
    args.extend(super::REMOTE_METADATA_OPTIONS);
    args.extend(["--store", store_url]);
    args.extend(paths.iter().map(String::as_str));
    args
}

fn is_unrecognised_json_format_error(stderr: &str) -> bool {
    contains_ascii_ci(stderr, "--json-format")
        && (contains_ascii_ci(stderr, "unrecognised")
            || contains_ascii_ci(stderr, "unrecognized")
            || contains_ascii_ci(stderr, "unknown"))
}

fn is_missing_path_error(stderr: &str) -> bool {
    MISSING_PATH_PATTERNS
        .iter()
        .any(|pattern| contains_ascii_ci(stderr, pattern))
}

fn parse_path_info_output(
    stdout: &str,
    args: &[&str],
    store_url: &str,
) -> Result<BTreeMap<String, Vec<String>>, NixFailure> {
    if let Some(parsed) = parse_path_info(stdout) {
        return Ok(parsed);
    }
    let display = crate::policy::redacted_cache(store_url);
    let mut error = NixFailure::validation(
        format_command("nix", args),
        format!("remote binary cache '{display}' returned invalid path-info JSON"),
    );
    error.stdout = stdout.to_owned();
    redact_failure(&mut error, store_url);
    Err(error)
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

fn uncached_paths<'a>(
    memo: &RemoteCacheMemo,
    store_url: &str,
    paths: &'a [String],
) -> Vec<&'a str> {
    paths
        .iter()
        .map(String::as_str)
        .filter(|path| !memo.has_path_info(store_url, path))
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
            vec!["/nix/store/root", "/nix/store/base"]
        );
        let cache = memo
            .path_info
            .entry("https://cache.example".to_string())
            .or_default();
        cache.insert(
            "/nix/store/root".to_string(),
            Some(vec!["/nix/store/base".to_string()]),
        );
        cache.insert("/nix/store/base".to_string(), Some(Vec::new()));
        assert!(uncached_paths(&memo, "https://cache.example", &paths).is_empty());
    }

    #[test]
    fn redact_failure_strips_credentials_and_tokens_from_all_fields_including_stdout() {
        let raw_url = "https://alice:secret@cache.example.org/nix?token=topsecret#frag";
        let mut failure = NixFailure {
            kind: NixFailureKind::NetworkInconclusive,
            command: format!("nix path-info --store {raw_url} /nix/store/abc"),
            exit_code: Some(1),
            stdout: "detail: https://alice:secret@cache.example.org/nix/nix-cache-info?token=topsecret".to_string(),
            stderr: "warning: unable to download 'https://alice:secret@cache.example.org/nix/abc.narinfo?token=topsecret#frag': HTTP error 403".to_string(),
            summary: "unable to download https://alice:secret@cache.example.org/nix/abc.narinfo?token=topsecret".to_string(),
        };
        redact_failure(&mut failure, raw_url);
        for field in [
            &failure.command,
            &failure.summary,
            &failure.stderr,
            &failure.stdout,
        ] {
            for secret in ["alice", "secret", "topsecret", "frag"] {
                assert!(!field.contains(secret), "field {field:?} leaked {secret}");
            }
        }
    }

    #[test]
    fn exit_zero_invalid_path_info_json_returns_redacted_validation_error() {
        let raw_url = "https://alice:secret@cache.example.org?token=topsecret";
        let args = ["path-info", "--json", "--store", raw_url, "/nix/store/abc"];
        let err = parse_path_info_output("not-valid-json", &args, raw_url)
            .expect_err("invalid JSON on exit 0 must error");
        assert!(err.summary.contains("invalid path-info JSON"), "{err}");
        for secret in ["alice", "secret", "topsecret"] {
            assert!(!err.command.contains(secret));
            assert!(!err.summary.contains(secret));
        }
    }
}

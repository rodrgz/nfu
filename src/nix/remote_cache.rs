use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use serde_json::Value;

use crate::resolution::{NixFailure, NixFailureKind};

use super::process::CommandOutput;
use super::{NixCliAdapter, first_meaningful_line, is_network_error_text};

pub(crate) const DEFAULT_REMOTE_CACHE: &str = "https://cache.nixos.org";

#[derive(Debug, Default)]
pub(crate) struct RemoteCacheMemo {
    pub recursive_ok: BTreeSet<(String, String)>,
    pub path_info: BTreeMap<(String, String), Option<Vec<String>>>,
}

impl NixCliAdapter {
    pub(crate) fn remote_caches_have_closure_impl(
        &self,
        cwd: &Path,
        installable: &str,
        store_urls: &[String],
    ) -> Result<bool, NixFailure> {
        let urls: Vec<String> = if store_urls.is_empty() {
            vec![DEFAULT_REMOTE_CACHE.to_string()]
        } else {
            store_urls.to_vec()
        };

        let out_path = self.eval_raw_impl(cwd, &format!("{}.outPath", installable))?;

        // Fast path: a complete closure in one cache.  A memo hit means this
        // package's closure was already proven available in this execution.
        for url in &urls {
            if self
                .remote_cache_memo
                .borrow()
                .recursive_ok
                .contains(&(url.clone(), out_path.clone()))
            {
                return Ok(true);
            }

            let args = vec![
                "path-info".to_string(),
                "--recursive".to_string(),
                "--store".to_string(),
                url.clone(),
                out_path.clone(),
            ];
            let out = self.run_raw_command(cwd, &args, false)?;
            if let Err(error) = check_remote_output(&args, &out, url) {
                if error.kind == NixFailureKind::NetworkInconclusive {
                    return Err(error);
                }
            } else {
                self.remote_cache_memo
                    .borrow_mut()
                    .recursive_ok
                    .insert((url.clone(), out_path.clone()));
                return Ok(true);
            }
        }

        if urls.len() <= 1 {
            return Ok(false);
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
                let query_paths =
                    uncached_paths(&self.remote_cache_memo.borrow(), url, &unresolved);
                if !query_paths.is_empty() {
                    self.query_and_memoize_paths(cwd, url, &query_paths)?;
                }

                let mut found = BTreeSet::new();
                for path in &unresolved {
                    let key = (url.clone(), path.clone());
                    if let Some(Some(refs)) = self.remote_cache_memo.borrow().path_info.get(&key) {
                        found.insert(path.clone());
                        next_refs.extend(refs.iter().cloned());
                    }
                }
                unresolved.retain(|path| !found.contains(path));
            }

            if !unresolved.is_empty() {
                return Ok(false);
            }
            frontier.extend(next_refs);
        }
        Ok(true)
    }

    fn query_and_memoize_paths(
        &self,
        cwd: &Path,
        store_url: &str,
        paths: &[String],
    ) -> Result<(), NixFailure> {
        let mut args = vec![
            "path-info".to_string(),
            "--json".to_string(),
            "--json-format".to_string(),
            "1".to_string(),
            "--store".to_string(),
            store_url.to_string(),
        ];
        args.extend(paths.iter().cloned());
        let out = self.run_raw_command(cwd, &args, false)?;
        if let Err(error) = check_remote_output(&args, &out, store_url) {
            if error.kind == NixFailureKind::NetworkInconclusive {
                return Err(error);
            }
        }

        let parsed = parse_path_info(&out.stdout);
        let mut memo = self.remote_cache_memo.borrow_mut();
        for path in paths {
            memo.path_info.insert(
                (store_url.to_string(), path.clone()),
                parsed.get(path).cloned().unwrap_or(None),
            );
        }
        Ok(())
    }
}

fn check_remote_output(
    args: &[String],
    out: &CommandOutput,
    store_url: &str,
) -> Result<(), NixFailure> {
    let command = format!("nix {}", args.join(" "));
    let combined = format!("{}\n{}", out.stdout, out.stderr);
    if is_network_error_text(&combined) {
        return Err(NixFailure {
            kind: NixFailureKind::NetworkInconclusive,
            command,
            exit_code: out.status.code(),
            stdout: out.stdout.clone(),
            stderr: out.stderr.clone(),
            summary: first_meaningful_line(&out.stderr)
                .unwrap_or_else(|| format!("remote binary cache '{}' query failed", store_url)),
        });
    }
    if !out.status.success() {
        return Err(NixFailure {
            kind: NixFailureKind::EvalOrBuildFailure,
            command,
            exit_code: out.status.code(),
            stdout: out.stdout.clone(),
            stderr: out.stderr.clone(),
            summary: first_meaningful_line(&out.stderr)
                .unwrap_or_else(|| format!("remote binary cache '{}' query failed", store_url)),
        });
    }
    Ok(())
}

fn parse_path_info(stdout: &str) -> BTreeMap<String, Option<Vec<String>>> {
    let mut result = BTreeMap::new();
    let Ok(value) = serde_json::from_str::<Value>(stdout.trim()) else {
        return result;
    };

    if let Some(object) = value.as_object() {
        for (path, info) in object {
            if let Some(info) = info.as_object() {
                let refs = info
                    .get("references")
                    .and_then(Value::as_array)
                    .map(|values| {
                        values
                            .iter()
                            .filter_map(Value::as_str)
                            .map(str::to_string)
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                result.insert(path.clone(), Some(refs));
            }
        }
    }
    result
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
    fn parses_current_object_path_info_format() {
        let parsed = parse_path_info(
            r#"{"/nix/store/root":{"references":["/nix/store/base"]},"/nix/store/missing":null}"#,
        );
        assert_eq!(
            parsed.get("/nix/store/root"),
            Some(&Some(vec!["/nix/store/base".to_string()]))
        );
        assert!(!parsed.contains_key("/nix/store/missing"));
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

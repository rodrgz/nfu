use std::collections::HashMap;
use std::path::Path;

use crate::policy::CacheUrl;
use crate::resolution::{BuildProbePort, NixFailure, NixFailureKind};

use super::{NetworkCheckMode, NixCliAdapter, check_command_output, format_command, run_process};

/// For each cache and output path asked during this run, the first path of the
/// closure that the cache misses, or `None` when it has all of them.
pub(crate) type RemoteCacheMemo = HashMap<(CacheUrl, String), Option<String>>;

pub(crate) fn missing_remote_path(
    adapter: &NixCliAdapter,
    cwd: &Path,
    installable: &str,
    cache: &CacheUrl,
) -> Result<Option<String>, NixFailure> {
    let out_path = adapter.eval_raw(cwd, &format!("{installable}.outPath"))?;
    let key = (cache.clone(), out_path);
    if let Some(known) = adapter.remote_cache_memo.borrow().get(&key) {
        return Ok(known.clone());
    }

    let mut args = vec!["path-info", "--recursive"];
    args.extend(super::REMOTE_METADATA_OPTIONS);
    args.extend(["--store", cache.as_str(), &key.1]);
    let checked = run_process(cwd, "nix", &args, false).and_then(|out| {
        let fallback = format!("remote binary cache '{cache}' query failed");
        check_command_output(
            || format_command("nix", &args),
            &out,
            Some(&fallback),
            NetworkCheckMode::AlsoWarnOnSuccess,
        )
    });
    let missing = match checked {
        Ok(_) => None,
        Err(mut error) => {
            redact_failure(&mut error, cache);
            // Nix says any other failure, such as of a proxy, in its own words.
            match missing_store_path(&error.stderr) {
                Some(path) if error.kind == NixFailureKind::EvalOrBuildFailure => {
                    Some(path.to_owned())
                }
                _ => return Err(error),
            }
        }
    };
    adapter
        .remote_cache_memo
        .borrow_mut()
        .insert(key, missing.clone());
    Ok(missing)
}

/// The store path that Nix says the cache does not have.
fn missing_store_path(stderr: &str) -> Option<&str> {
    stderr.lines().map(str::trim).find_map(|line| {
        let (_, quoted) = line.strip_prefix("error:")?.split_once('\'')?;
        let (path, problem) = quoted.split_once('\'')?;
        let name = path.strip_prefix("/nix/store/")?;
        let missing = ["is not valid", "does not exist"]
            .iter()
            .any(|missing| problem.trim_start().starts_with(missing));
        (missing && !name.is_empty() && !name.contains('/')).then_some(path)
    })
}

fn redact_failure(error: &mut NixFailure, cache: &CacheUrl) {
    for text in [
        &mut error.command,
        &mut error.summary,
        &mut error.stderr,
        &mut error.stdout,
    ] {
        *text = cache.redact_in(text);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_absent_store_path_is_a_cache_miss() {
        for stderr in [
            "error: path '/nix/store/abc-foo' is not valid",
            "error: store path '/nix/store/abc-foo' does not exist",
            "don't know how to build these paths:\n  /nix/store/out\nerror:\n       … while x\n\n       error: path '/nix/store/abc-foo' is not valid\n",
        ] {
            assert_eq!(
                missing_store_path(stderr),
                Some("/nix/store/abc-foo"),
                "{stderr}"
            );
        }
        for stderr in [
            "",
            "error: unrecognised flag '--bogus'",
            "error: cannot open connection to remote store 'https://cache.invalid'",
            "error: 'https://cache.invalid/404' does not appear to be a binary cache",
            "error: HTTP error 404 fetching narinfo",
            "error: path '/etc/ssl/certs/ca.crt' does not exist",
            "error: path '/nix/store/abc-cacert/etc/ca.crt' does not exist",
            "error: setting 'netrc-file' is not valid",
            "warning: path '/nix/store/abc-foo' is not valid",
            "proxy: command not found",
        ] {
            assert_eq!(missing_store_path(stderr), None, "{stderr}");
        }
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
        redact_failure(&mut failure, &CacheUrl::parse(raw_url).unwrap());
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
}

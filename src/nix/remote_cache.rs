use std::collections::HashMap;
use std::path::Path;

use crate::policy::{redact_cache_url_in, redacted_cache};
use crate::resolution::{BuildProbePort, NixFailure, NixFailureKind};

use super::{
    NetworkCheckMode, NixCliAdapter, check_command_output, contains_ascii_ci, format_command,
    run_process,
};

const MISSING_PATH_PATTERNS: &[&str] = &[
    "does not exist",
    "is not valid",
    "no such path",
    "404",
    "not found",
];

/// For each cache and output path asked during this run, the first path of the
/// closure that the cache misses, or `None` when it has all of them.
pub(crate) type RemoteCacheMemo = HashMap<(String, String), Option<String>>;

pub(crate) fn missing_remote_path(
    adapter: &NixCliAdapter,
    cwd: &Path,
    installable: &str,
    url: &str,
) -> Result<Option<String>, NixFailure> {
    let out_path = adapter.eval_raw(cwd, &format!("{installable}.outPath"))?;
    let key = (url.to_owned(), out_path);
    if let Some(known) = adapter.remote_cache_memo.borrow().get(&key) {
        return Ok(known.clone());
    }

    let mut args = vec!["path-info", "--recursive"];
    args.extend(super::REMOTE_METADATA_OPTIONS);
    args.extend(["--store", url, &key.1]);
    let checked = run_process(cwd, "nix", &args, false).and_then(|out| {
        let fallback = format!("remote binary cache '{}' query failed", redacted_cache(url));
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
            redact_failure(&mut error, url);
            if error.kind != NixFailureKind::EvalOrBuildFailure
                || !is_missing_path_error(&error.stderr)
            {
                return Err(error);
            }
            Some(
                first_missing_path(&error.stderr)
                    .unwrap_or(&key.1)
                    .to_owned(),
            )
        }
    };
    adapter
        .remote_cache_memo
        .borrow_mut()
        .insert(key, missing.clone());
    Ok(missing)
}

fn first_missing_path(stderr: &str) -> Option<&str> {
    stderr
        .lines()
        .filter(|line| is_missing_path_error(line))
        .find_map(|line| line.split_once("/nix/store/"))
        .and_then(|(_, name)| name.split([' ', '\'', '"']).next())
        .filter(|name| !name.is_empty())
}

fn redact_failure(error: &mut NixFailure, raw_url: &str) {
    for text in [
        &mut error.command,
        &mut error.summary,
        &mut error.stderr,
        &mut error.stdout,
    ] {
        *text = redact_cache_url_in(text, raw_url);
    }
}

fn is_missing_path_error(stderr: &str) -> bool {
    MISSING_PATH_PATTERNS
        .iter()
        .any(|pattern| contains_ascii_ci(stderr, pattern))
}

#[cfg(test)]
mod tests {
    use super::*;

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
}

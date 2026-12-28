//! Bounded lookup of published revisions. S3 lists lexicographically, whereas
//! publication numbers are numeric and can span several development series.
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::Path;
use std::time::{Duration, Instant};

use crate::lockfile::{FlakeLock, LockedSource};
use crate::resolution::{EvalDiag, EvalFailureKind, ReleaseArchivePort};

use super::{check_command_output, format_command, run_process};

const BUCKET: &str = "https://nix-releases.s3.eu-west-1.amazonaws.com";
const MAX_PAGES: usize = 16;
const LIMIT: usize = 10;

fn inconclusive(reason: impl std::fmt::Display) -> EvalDiag {
    EvalDiag::from_error(
        format!("inconclusive release archive lookup: {reason}"),
        EvalFailureKind::Network,
    )
}

fn is_sha(rev: &str) -> bool {
    rev.len() == 40 && rev.bytes().all(|b| b.is_ascii_hexdigit())
}

struct Channel {
    name: String,
    rev: String,
    prefix: String,
}

impl Channel {
    fn resolve(lock: &FlakeLock, input: &str) -> Result<Self, &'static str> {
        let (original, locked) = lock
            .root_input_origin(input)
            .map_err(|_| "invalid primary input")?;
        if !locked.is_official_nixpkgs() || !original.is_official_nixpkgs() {
            return Err("unsupported source (requires github:NixOS/nixpkgs)");
        }
        let name = original.r#ref.ok_or("missing original channel reference")?;
        let prefix = channel_prefix(&name).ok_or("unsupported or ambiguous channel")?;
        let rev = locked
            .rev()
            .filter(|rev| is_sha(rev))
            .ok_or("missing full candidate revision")?
            .to_owned();
        Ok(Self { name, rev, prefix })
    }
}

fn valid_series(version: &str) -> bool {
    version.len() == 5
        && version.as_bytes().get(2) == Some(&b'.')
        && version
            .bytes()
            .enumerate()
            .all(|(i, b)| i == 2 || b.is_ascii_digit())
}

fn channel_prefix(name: &str) -> Option<String> {
    let (family, branch) = name.split_once('-')?;
    let stable = branch
        .strip_suffix("-small")
        .or_else(|| branch.strip_suffix("-darwin"))
        .unwrap_or(branch);
    let series = valid_series(stable);
    match (family, branch) {
        ("nixos", "unstable" | "unstable-small") => Some(format!("nixos/{branch}/")),
        ("nixpkgs", "unstable") => Some("nixpkgs/".into()),
        ("nixos", _) if series && !branch.ends_with("-darwin") => Some(format!("nixos/{branch}/")),
        // The stable nixpkgs channel used the -darwin suffix until 26.11.
        ("nixpkgs", _)
            if series
                && !branch.ends_with("-small")
                && branch.ends_with("-darwin") == (stable < "26.11") =>
        {
            Some(format!("nixpkgs/{branch}/"))
        }
        _ => None,
    }
}

#[derive(Debug, Eq, PartialEq, Ord, PartialOrd)]
struct Publication {
    series: String,
    number: u64,
    key: String,
    short: String,
}

impl Publication {
    fn parse(prefix: &str, key: &str) -> Option<Self> {
        let family = prefix.split_once('/')?.0;
        let name = key
            .strip_prefix(prefix)?
            .strip_suffix('/')?
            .strip_prefix(family)?
            .strip_prefix('-')?;
        let (version, short) = name.rsplit_once('.')?;
        if !(7..=40).contains(&short.len()) || !short.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        let (series, number) = if prefix == "nixpkgs/" || prefix.starts_with("nixos/unstable") {
            version.split_once("pre")?
        } else {
            let (series, number) = version.rsplit_once('.')?;
            if prefix
                .strip_prefix(family)?
                .strip_prefix('/')?
                .split(['-', '/'])
                .next()?
                != series
            {
                return None;
            }
            (series, number)
        };
        if !valid_series(series) {
            return None;
        }
        Some(Self {
            series: series.into(),
            number: number.parse().ok()?,
            key: key.into(),
            short: short.into(),
        })
    }
}

fn fetch(worktree: &Path, url: &str) -> Result<String, EvalDiag> {
    // No shell, curlrc, redirects or configurable endpoints. Requests are
    // sequential so that the first cache hit stops further metadata lookups.
    let args = [
        "--disable",
        "--fail",
        "--silent",
        "--show-error",
        "--connect-timeout",
        "5",
        "--max-time",
        "15",
        "--max-filesize",
        "2097152",
        "--retry",
        "1",
        "--retry-max-time",
        "20",
        url,
    ];
    let output = run_process(worktree, "curl", &args, false)
        .and_then(|out| check_command_output(|| "curl (nix-releases)".to_owned(), &out, None))
        .map_err(|err| {
            EvalDiag::from_nix(
                &err,
                "inconclusive archive query",
                "inconclusive archive query",
                EvalFailureKind::Network,
            )
        })?;
    Ok(output.0)
}

fn token_param(token: &str) -> String {
    let mut result = String::with_capacity(token.len());
    for byte in token.bytes() {
        if byte.is_ascii_alphanumeric() {
            result.push(byte as char);
        } else {
            let _ = write!(result, "%{byte:02X}");
        }
    }
    result
}

// S3 ListObjectsV2 has one top-level Prefix, and one Prefix within each
// CommonPrefixes. Only consume the latter. The opaque token uses base64.
fn publications(
    prefix: &str,
    mut get: impl FnMut(&str) -> Result<String, EvalDiag>,
) -> Result<Vec<Publication>, EvalDiag> {
    let base = format!("{BUCKET}/?list-type=2&delimiter=/&prefix={prefix}");
    let mut url = base.clone();
    let mut entries = BTreeSet::new();
    for _ in 0..MAX_PAGES {
        let body = get(&url)?;
        if !body.contains("<ListBucketResult") || !body.trim_end().ends_with("</ListBucketResult>")
        {
            return Err(inconclusive("invalid S3 listing"));
        }
        for item in body.split("<CommonPrefixes>").skip(1) {
            let (_, start) = item
                .split_once("<Prefix>")
                .ok_or_else(|| inconclusive("missing release prefix"))?;
            let (key, _) = start
                .split_once("</Prefix>")
                .ok_or_else(|| inconclusive("incomplete release prefix"))?;
            if let Some(entry) = Publication::parse(prefix, key) {
                entries.insert(entry);
            }
        }
        if body.contains("<IsTruncated>false</IsTruncated>") {
            return Ok(entries.into_iter().rev().collect());
        }
        let token = body
            .split_once("<NextContinuationToken>")
            .and_then(|(_, rest)| rest.split_once("</NextContinuationToken>"))
            .map(|(token, _)| token)
            .filter(|t| !t.is_empty() && body.contains("<IsTruncated>true</IsTruncated>"))
            .ok_or_else(|| inconclusive("invalid S3 pagination"))?;
        url = format!("{base}&continuation-token={}", token_param(token));
    }
    Err(inconclusive(format!("listing exceeded {MAX_PAGES} pages")))
}

#[derive(Debug, Default)]
struct Index {
    entries: Vec<Publication>,
    revisions: BTreeMap<String, String>,
}

fn lookup_revision(
    revisions: &mut BTreeMap<String, String>,
    entry: &Publication,
    get: &mut impl FnMut(&str) -> Result<String, EvalDiag>,
) -> Result<String, EvalDiag> {
    if let Some(sha) = revisions.get(&entry.key) {
        return Ok(sha.clone());
    }
    let body = get(&format!("{BUCKET}/{}git-revision", entry.key))?;
    let sha = body.trim();
    if !is_sha(sha) || !sha.starts_with(&entry.short) {
        return Err(inconclusive(format!(
            "invalid git-revision for {}",
            entry.key
        )));
    }
    revisions.insert(entry.key.clone(), sha.into());
    Ok(sha.into())
}

impl Index {
    fn earlier(
        &mut self,
        candidate: &str,
        index: usize,
        mut get: impl FnMut(&str) -> Result<String, EvalDiag>,
    ) -> Result<Option<String>, EvalDiag> {
        let mut seen = BTreeSet::new();
        let mut before: Option<(&str, u64)> = None;
        for entry in &self.entries {
            if let Some((series, number)) = before {
                if (entry.series.as_str(), entry.number) >= (series, number) {
                    continue;
                }
                let sha = lookup_revision(&mut self.revisions, entry, &mut get)?;
                if sha != candidate && seen.insert(sha.clone()) && seen.len() > index {
                    return Ok(Some(sha));
                }
            } else if candidate.starts_with(&entry.short)
                && lookup_revision(&mut self.revisions, entry, &mut get)? == candidate
            {
                before = Some((entry.series.as_str(), entry.number));
            }
        }
        Ok(None)
    }
}

fn pin(worktree: &Path, primary: &LockedSource, rev: &str) -> Result<LockedSource, EvalDiag> {
    let (Some(owner), Some(repo)) = (primary.fields.get("owner"), primary.fields.get("repo"))
    else {
        return Err(EvalDiag::from_error(
            "primary locked source missing owner or repo",
            EvalFailureKind::LocalModule,
        ));
    };
    let uri = format!("github:{owner}/{repo}/{rev}");
    let args = ["flake", "metadata", "--json", &uri];
    let (json, _) = run_process(worktree, "nix", &args, false)
        .and_then(|out| check_command_output(|| format_command("nix", &args), &out, None))
        .map_err(|err| {
            EvalDiag::from_nix(
                &err,
                "inconclusive publication fetch",
                "cannot pin publication",
                EvalFailureKind::Other,
            )
        })?;
    let metadata: serde_json::Value =
        serde_json::from_str(&json).map_err(|e| EvalDiag::from_error(e, EvalFailureKind::Other))?;
    let locked_value = metadata.get("locked").ok_or_else(|| {
        EvalDiag::from_error(
            "Nix flake metadata response missing 'locked' section",
            EvalFailureKind::Other,
        )
    })?;
    let source = LockedSource::from_json(locked_value)
        .map_err(|e| EvalDiag::from_error(e, EvalFailureKind::Other))?;
    if !source.is_official_nixpkgs() || source.rev() != Some(rev) {
        return Err(EvalDiag::from_error(
            "Nix returned a different source than requested",
            EvalFailureKind::Other,
        ));
    }
    Ok(source)
}

#[derive(Debug, Default)]
struct Releases {
    channels: BTreeMap<String, Index>,
    pinned: BTreeMap<String, LockedSource>,
    pages: usize,
    listing_time: Duration,
}

impl Releases {
    fn description(&self, lock: &FlakeLock, input: &str) -> String {
        let channel = match Channel::resolve(lock, input) {
            Ok(channel) => channel,
            Err(reason) => return reason.to_string(),
        };
        let mut text = format!("{} {}", channel.name, channel.rev);
        if let Some(index) = self.channels.get(&channel.name)
            && !index.revisions.values().any(|rev| rev == &channel.rev)
        {
            text.push_str(" (candidate absent from archive, cannot establish publication order)");
        }
        text
    }

    fn metrics(&self) -> String {
        let revisions: usize = self
            .channels
            .values()
            .map(|index| index.revisions.len())
            .sum();
        format!(
            "{} archive page(s) in {:.2}s, {revisions} revision(s), {} pinned",
            self.pages,
            self.listing_time.as_secs_f64(),
            self.pinned.len()
        )
    }

    fn source(
        &mut self,
        lock: &FlakeLock,
        input: &str,
        index: usize,
        worktree: &Path,
    ) -> Result<Option<LockedSource>, EvalDiag> {
        let Ok(channel) = Channel::resolve(lock, input) else {
            return Ok(None);
        };
        if index >= LIMIT {
            return Ok(None);
        }
        let archive = self.channels.entry(channel.name);
        let archive = match archive {
            std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::btree_map::Entry::Vacant(entry) => {
                let start = Instant::now();
                let entries = publications(&channel.prefix, |url| {
                    self.pages += 1;
                    fetch(worktree, url)
                })?;
                self.listing_time += start.elapsed();
                entry.insert(Index {
                    entries,
                    ..Index::default()
                })
            }
        };
        let Some(sha) = archive.earlier(&channel.rev, index, |url| fetch(worktree, url))? else {
            return Ok(None);
        };
        if let Some(source) = self.pinned.get(&sha) {
            return Ok(Some(source.clone()));
        }
        let primary = lock
            .root_input_locked(input)
            .map_err(|e| EvalDiag::from_error(e, EvalFailureKind::LocalModule))?;
        let source = pin(worktree, &primary, &sha)?;
        self.pinned.insert(sha, source.clone());
        Ok(Some(source))
    }
}

/// Anti-Corruption Layer adapter for the public `nix-releases` S3 archive.
#[derive(Debug, Default)]
pub(crate) struct S3ReleaseArchiveAdapter {
    inner: RefCell<Releases>,
}

impl S3ReleaseArchiveAdapter {
    pub(crate) fn new() -> Self {
        Self::default()
    }
}

impl ReleaseArchivePort for S3ReleaseArchiveAdapter {
    fn limit(&self) -> usize {
        LIMIT
    }

    fn describe(&self, lock: &FlakeLock, input: &str) -> String {
        self.inner.borrow().description(lock, input)
    }

    fn source(
        &self,
        lock: &FlakeLock,
        input: &str,
        index: usize,
        worktree: &Path,
    ) -> Result<Option<LockedSource>, EvalDiag> {
        self.inner.borrow_mut().source(lock, input, index, worktree)
    }

    fn metrics(&self) -> String {
        self.inner.borrow().metrics()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn resolves_official_channels_through_follows_and_excludes_forks() {
        let mut data = json!({"nodes":{
            "root":{"inputs":{"nixos-unstable":["other"],"other":"pkgs_2"}},
            "pkgs_2":{
                "original":{"type":"github","owner":"NixOS","repo":"nixpkgs","ref":"nixos-25.11-small"},
                "locked":{"type":"github","owner":"nixos","repo":"nixpkgs","rev":"a".repeat(40),"narHash":"sha256-xxx"}
            }
        },"root":"root","version":7});
        let lock = data.to_string().parse().unwrap();
        let channel = Channel::resolve(&lock, "nixos-unstable").unwrap();
        assert_eq!(channel.prefix, "nixos/25.11-small/");
        data["nodes"]["pkgs_2"]["locked"]["owner"] = json!("fork");
        let lock = data.to_string().parse().unwrap();
        assert!(Channel::resolve(&lock, "nixos-unstable").is_err());
        assert_eq!(
            channel_prefix("nixpkgs-unstable").as_deref(),
            Some("nixpkgs/")
        );
        assert_eq!(
            channel_prefix("nixos-unstable-small").as_deref(),
            Some("nixos/unstable-small/")
        );
        assert_eq!(
            channel_prefix("nixpkgs-25.11-darwin").as_deref(),
            Some("nixpkgs/25.11-darwin/")
        );
        assert_eq!(
            channel_prefix("nixpkgs-26.11").as_deref(),
            Some("nixpkgs/26.11/")
        );
        assert!(channel_prefix("nixos-master").is_none());
        assert!(channel_prefix("nixpkgs-25.11").is_none());
    }

    #[test]
    fn pages_are_merged_before_numeric_sort_and_full_revisions_loaded_once() {
        let mut pages = 0;
        let entries = publications("nixos/unstable/", |url| {
            pages += 1;
            let (token,keys) = if pages == 1 {
                ("<IsTruncated>true</IsTruncated><NextContinuationToken>a+b/=</NextContinuationToken>",
                vec!["nixos/unstable/nixos-26.11pre9.bbbbbbbbbbbb/","nixos/unstable/nixos-26.11pre10.aaaaaaaaaaaa/", "nixos/unstable-small/nixos-26.11pre8.111111111111/"])
            } else {
                assert!(url.ends_with("continuation-token=a%2Bb%2F%3D"));
                ("<IsTruncated>false</IsTruncated>", vec!["nixos/unstable/nixos-26.11pre11.ffffffffffff/", "nixos/unstable/nixos-26.11pre9.bbbbbbbbbbbb/","nixos/unstable/nixos-26.11pre7.bbbbbbbbbbbb/", "nixos/unstable/nixos-26.05pre900.cccccccccccc/"])
            };
            let entries=keys.into_iter().map(|key|format!("<CommonPrefixes><Prefix>{key}</Prefix></CommonPrefixes>")).collect::<String>();
            Ok(format!("<ListBucketResult>{token}{entries}</ListBucketResult>"))
        }).unwrap();
        assert_eq!(pages, 2);
        assert_eq!(entries.len(), 5);
        let mut index = Index {
            entries,
            ..Index::default()
        };
        let mut requests = 0;
        let mut get = |url: &str| {
            requests += 1;
            let (_, key) = url
                .strip_suffix("/git-revision")
                .unwrap()
                .rsplit_once('.')
                .unwrap();
            assert_ne!(key, "ffffffffffff");
            Ok(key[..1].repeat(40))
        };
        let candidate = "a".repeat(40);
        assert_eq!(
            index.earlier(&candidate, 0, &mut get).unwrap(),
            Some("b".repeat(40))
        );
        assert_eq!(
            index.earlier(&candidate, 1, &mut get).unwrap(),
            Some("c".repeat(40))
        );
        assert_eq!(
            index.earlier(&candidate, 0, &mut get).unwrap(),
            Some("b".repeat(40))
        );
        assert!(
            index
                .earlier(&"d".repeat(40), 0, &mut get)
                .unwrap()
                .is_none()
        );
        assert_eq!(requests, 4);
    }

    #[test]
    fn bounded_and_inconclusive_responses_are_errors() {
        let mut count = 0;
        let error = publications("nixos/unstable/", |_| {
            count+=1;
            Ok("<ListBucketResult><IsTruncated>true</IsTruncated><NextContinuationToken>more</NextContinuationToken></ListBucketResult>".into())
        }).unwrap_err();
        assert_eq!(count, MAX_PAGES);
        assert_eq!(error.kind, EvalFailureKind::Network);
        assert!(publications("nixpkgs/", |_| Ok("<error/>".into())).is_err());
        let mut index = Index {
            entries: vec![
                Publication::parse("nixos/25.11/", "nixos/25.11/nixos-25.11.15.aaaaaaaaaaaa/")
                    .unwrap(),
            ],
            ..Index::default()
        };
        assert!(
            index
                .earlier(&"a".repeat(40), 0, |_| Ok("b".repeat(40)))
                .is_err()
        );
        assert!(
            Publication::parse(
                "nixpkgs/",
                "nixpkgs/25.11-darwin/nixpkgs-25.11.42.aaaaaaaaaaaa/"
            )
            .is_none()
        );
        assert!(
            Publication::parse("nixpkgs/", "nixpkgs/nixpkgs-25.11pre42.aaaaaaaaaaaa/").is_some()
        );
    }

    #[test]
    fn publication_and_channel_parsers_never_panic_on_arbitrary_utf8() {
        let mut seed: u64 = 0x517c_c1b7_2722_0a95;
        let alphabet = [
            'n', 'i', 'x', 'o', 's', 'p', 'r', 'e', '0', '2', '5', 'a', '.', '-', '/', 'é', '🦀',
        ];
        for len in 0..=40 {
            for _ in 0..24 {
                let mut candidate = String::with_capacity(len);
                for _ in 0..len {
                    seed ^= seed << 13;
                    seed ^= seed >> 7;
                    seed ^= seed << 17;
                    candidate.push(alphabet[(seed as usize) % alphabet.len()]);
                }
                let _ = channel_prefix(&candidate);
                let _ = Publication::parse("nixos/unstable/", &candidate);
                let _ = Publication::parse("nixpkgs/", &candidate);
            }
        }
    }
}

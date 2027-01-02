use std::fmt;
use std::net::{Ipv4Addr, Ipv6Addr};

use serde::{Deserialize, Serialize};

use super::{PolicyError, Result};

/// Validated remote HTTP(S) binary cache URL.
///
/// Always redacts credentials and query strings in both `Display` and `Debug`.
#[derive(Clone, PartialEq, Eq, Hash)]
pub(crate) struct CacheUrl(String);

impl CacheUrl {
    pub(crate) fn parse(raw: &str) -> Option<Self> {
        valid_cache(raw).then(|| Self(raw.to_owned()))
    }

    /// The public cache of the official channels.
    pub(crate) fn nixos_org() -> Self {
        Self("https://cache.nixos.org".to_owned())
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }

    #[must_use]
    pub(crate) fn redacted(&self) -> String {
        redacted_cache(&self.0)
    }

    pub(crate) fn has_sensitive_components(&self) -> bool {
        self.0.contains(['@', '?', '#'])
    }

    /// `text` without the credentials of this cache, or of any other URL.
    #[must_use]
    pub(crate) fn redact_in(&self, text: &str) -> String {
        redact_cache_url_in(text, &self.0)
    }
}

impl fmt::Debug for CacheUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "CacheUrl(\"{self}\")")
    }
}

impl fmt::Display for CacheUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&redacted_cache(&self.0))
    }
}

/// What nfu can try when the primary package can't be used.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum FallbackStep {
    Cache(CacheUrl),
    Build,
    LastKnownGood,
    Secondary,
}

impl fmt::Display for FallbackStep {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Cache(url) => write!(f, "cache:{url}"),
            Self::Build => f.write_str("build"),
            Self::LastKnownGood => f.write_str("last_known_good"),
            Self::Secondary => f.write_str("secondary"),
        }
    }
}

/// The steps after `primary`, which starts every written order. None repeats.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "Vec<String>", into = "Vec<String>")]
pub(crate) struct FallbackOrder(Vec<FallbackStep>);

impl FallbackOrder {
    /// `source` names the settings that hold the order.
    pub(super) fn parse(order: &[String], source: &str) -> Result<Self> {
        let invalid = |problem: String| PolicyError::Invalid(format!("{source}.order{problem}"));
        if order.first().map(String::as_str) != Some("primary") {
            return Err(invalid(" must start with primary".into()));
        }
        let mut steps = Vec::with_capacity(order.len() - 1);
        for (index, name) in order.iter().enumerate().skip(1) {
            let step = match name.as_str() {
                "primary" => return Err(invalid(" contains duplicate entry primary".into())),
                "last_known_good" => FallbackStep::LastKnownGood,
                "secondary" => FallbackStep::Secondary,
                "build" => FallbackStep::Build,
                value => match value.strip_prefix("cache:").map(CacheUrl::parse) {
                    Some(Some(url)) => FallbackStep::Cache(url),
                    Some(None) => {
                        return Err(invalid(format!(
                            "[{index}] requires a valid HTTP(S) cache URL"
                        )));
                    }
                    None => {
                        return Err(invalid(format!(
                            "[{index}] is unknown; expected primary, cache:<url>, build, last_known_good or secondary"
                        )));
                    }
                },
            };
            if steps.contains(&step) {
                return Err(invalid(format!(" contains duplicate entry {step}")));
            }
            steps.push(step);
        }
        Ok(Self(steps))
    }

    pub(crate) fn steps(&self) -> &[FallbackStep] {
        &self.0
    }

    #[cfg(test)]
    pub(crate) fn of(steps: Vec<FallbackStep>) -> Self {
        Self(steps)
    }
}

/// Reads a saved order by the rules of the settings.
impl TryFrom<Vec<String>> for FallbackOrder {
    type Error = PolicyError;

    fn try_from(order: Vec<String>) -> Result<Self> {
        Self::parse(&order, "saved")
    }
}

impl From<FallbackOrder> for Vec<String> {
    fn from(order: FallbackOrder) -> Self {
        let steps = order.0.iter().map(|step| match step {
            // `Display` leaves out a part of the URL.
            FallbackStep::Cache(url) => format!("cache:{}", url.as_str()),
            step => step.to_string(),
        });
        std::iter::once("primary".to_owned()).chain(steps).collect()
    }
}

fn redacted_cache(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return "<cache>".to_string();
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    format!(
        "{scheme}://{}",
        authority.rsplit('@').next().unwrap_or_default()
    )
}

fn redact_cache_url_in(text: &str, raw_url: &str) -> String {
    let safe_url = redacted_cache(raw_url);
    let mut out = String::with_capacity(text.len());
    let mut pos = 0;

    while pos < text.len() {
        let rest = &text[pos..];
        let next_http = rest.find("http://");
        let next_https = rest.find("https://");
        let rel = match (next_http, next_https) {
            (Some(a), Some(b)) => a.min(b),
            (Some(a), None) | (None, Some(a)) => a,
            (None, None) => {
                out.push_str(rest);
                break;
            }
        };
        let url_start = pos + rel;
        out.push_str(&text[pos..url_start]);

        // Up to what no cache URL has. A quote or a parenthesis can be part of a
        // password, so one only ends the URL where the word ends too.
        let after_start = &text[url_start..];
        let word = after_start
            .bytes()
            .position(|b| !in_cache_url(b))
            .map_or(after_start, |end| &after_start[..end]);
        let found = word.trim_end_matches(['\'', ')', ',', ':', ';', '.']);
        if found == raw_url || found.contains(['@', '?', '#']) {
            out.push_str(&redacted_cache(found));
        } else {
            out.push_str(found);
        }
        pos = url_start + found.len();
    }

    if out.contains(raw_url) {
        out.replace(raw_url, &safe_url)
    } else {
        out
    }
}

fn in_cache_url(byte: u8) -> bool {
    byte.is_ascii_graphic() && !b"\\<>\"{}|^`".contains(&byte)
}

// Binary caches must be remote HTTP(S) stores, never a local Nix store.
fn valid_cache(url: &str) -> bool {
    let Some(("http" | "https", rest)) = url.split_once("://") else {
        return false;
    };
    if url.bytes().any(|b| !in_cache_url(b))
        || url.match_indices('%').any(|(i, _)| {
            !url.get(i + 1..i + 3)
                .is_some_and(|s| s.bytes().all(|b| b.is_ascii_hexdigit()))
        })
    {
        return false;
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if authority.matches('@').count() > 1 {
        return false;
    }
    let host_port = authority.rsplit('@').next().unwrap_or_default();
    let host = match host_port.rsplit_once(':') {
        Some((host, port)) if !host_port.ends_with(']') => {
            if port.parse::<u16>().is_err() || port.starts_with('+') {
                return false;
            }
            host
        }
        _ => host_port,
    };
    if let Some(addr) = host.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        return addr.parse::<Ipv6Addr>().is_ok();
    }
    if host.bytes().all(|c| c.is_ascii_digit() || c == b'.') {
        return host.parse::<Ipv4Addr>().is_ok();
    }
    host.len() <= 253
        && host
            .strip_suffix('.')
            .unwrap_or(host)
            .split('.')
            .all(|label| {
                (1..=63).contains(&label.len())
                    && !label.starts_with('-')
                    && !label.ends_with('-')
                    && label
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || c == b'-')
            })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_and_display_both_redact_credentials_and_query_tokens() {
        let raw = "https://alice:super-secret@cache.example.org:8443/path?token=topsecret#frag";
        let url = CacheUrl::parse(raw).expect("valid cache URL");

        let display = format!("{url}");
        let debug = format!("{url:?}");
        assert_eq!(display, "https://cache.example.org:8443");
        assert_eq!(debug, "CacheUrl(\"https://cache.example.org:8443\")");
        for secret in ["alice", "super-secret", "topsecret", "frag"] {
            assert!(!display.contains(secret), "display leaked {secret}");
            assert!(!debug.contains(secret), "debug leaked {secret}");
        }
    }

    #[test]
    fn redact_cache_url_in_sanitizes_derived_nix_request_paths_and_tokens() {
        let raw = "https://alice:super-secret@cache.example.org:8443/nix?token=topsecret#frag";
        let text = "warning: unable to download 'https://alice:super-secret@cache.example.org:8443/nix/abc123.narinfo?token=topsecret#frag': HTTP error 403";
        let sanitized = redact_cache_url_in(text, raw);
        assert_eq!(
            sanitized,
            "warning: unable to download 'https://cache.example.org:8443': HTTP error 403"
        );
        for secret in ["alice", "super-secret", "topsecret", "frag"] {
            assert!(!sanitized.contains(secret), "leaked {secret}");
        }
    }

    #[test]
    fn redacts_secrets_with_quotes_and_parentheses() {
        for raw in [
            "https://al'ice:se(cret)word@cache.example.org/nix",
            "https://cache.example.org/nix?token=se'cret(word)",
            "https://cache.example.org/nix#se)cret,word",
        ] {
            let url = CacheUrl::parse(raw).expect("valid cache URL");
            let (base, rest) = raw.split_at(raw.find("/nix").unwrap() + 4);
            let narinfo = format!("{base}/abc.narinfo{rest}");
            for text in [
                format!("warning: unable to download '{narinfo}': HTTP error 403"),
                format!("warning: unable to download \"{narinfo}\": HTTP error 403"),
                format!("error: cache '{raw}' failed"),
                format!("command (--store {raw}), then {narinfo}"),
                raw.to_owned(),
            ] {
                let redacted = url.redact_in(&text);
                assert!(redacted.contains("https://cache.example.org"), "{redacted}");
                for secret in ["ice", "cret", "word", "token"] {
                    assert!(!redacted.contains(secret), "{redacted}");
                }
            }
        }

        let url = CacheUrl::parse("https://cache.example.org").unwrap();
        for text in [
            "see https://example.org/a/b (or 'https://example.org/c').",
            "warning: 'https://example.org/c': timed out; retrying",
        ] {
            assert_eq!(url.redact_in(text), text);
        }
    }

    #[test]
    fn parser_never_panics_on_arbitrary_utf8_and_redacts_if_accepted() {
        let mut seed: u64 = 0x9e37_79b9_7f4a_7c15;
        let alphabet = [
            'a', 'Z', '0', '.', '-', ':', '/', '@', '?', '#', '%', '[', ']', ' ', 'é', '🦀', '\\',
            '\0', '\n',
        ];
        for len in 0..=48 {
            for _ in 0..32 {
                let mut candidate = String::with_capacity(len);
                for _ in 0..len {
                    seed ^= seed << 13;
                    seed ^= seed >> 7;
                    seed ^= seed << 17;
                    let idx = (seed as usize) % alphabet.len();
                    candidate.push(alphabet[idx]);
                }
                if let Some(url) = CacheUrl::parse(&candidate) {
                    assert!(
                        url.as_str().starts_with("http://") || url.as_str().starts_with("https://")
                    );
                    let _ = format!("{url} {url:?}");
                }
                let _ = redacted_cache(&candidate);
            }
        }
    }
}

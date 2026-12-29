use std::fmt;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use thiserror::Error;

use super::{PolicyError, Result};

/// Error returned when parsing a non-HTTP(S) or malformed binary cache URL.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("invalid HTTP(S) binary cache URL")]
pub(crate) struct InvalidCacheUrl;

/// Validated remote HTTP(S) binary cache URL.
///
/// Always redacts credentials and query strings in both `Display` and `Debug`.
#[derive(Clone, PartialEq, Eq, Deserialize)]
#[serde(try_from = "String")]
pub(crate) struct CacheUrl(String);

impl CacheUrl {
    pub(crate) fn parse(raw: &str) -> Option<Self> {
        valid_cache(raw).then(|| Self(raw.to_owned()))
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
}

impl Serialize for CacheUrl {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&self.0)
    }
}

impl FromStr for CacheUrl {
    type Err = InvalidCacheUrl;

    fn from_str(raw: &str) -> std::result::Result<Self, Self::Err> {
        Self::parse(raw).ok_or(InvalidCacheUrl)
    }
}

impl TryFrom<String> for CacheUrl {
    type Error = InvalidCacheUrl;

    fn try_from(raw: String) -> std::result::Result<Self, Self::Error> {
        if valid_cache(&raw) {
            Ok(Self(raw))
        } else {
            Err(InvalidCacheUrl)
        }
    }
}

impl fmt::Debug for CacheUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("CacheUrl(\"")?;
        write_redacted_cache(&self.0, f)?;
        f.write_str("\")")
    }
}

impl fmt::Display for CacheUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write_redacted_cache(&self.0, f)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum FallbackStep {
    Primary,
    Cache(CacheUrl),
    Build,
    LastKnownGood,
    Secondary,
}

impl fmt::Display for FallbackStep {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Primary => f.write_str("primary"),
            Self::Cache(url) => write!(f, "cache:{url}"),
            Self::Build => f.write_str("build"),
            Self::LastKnownGood => f.write_str("last_known_good"),
            Self::Secondary => f.write_str("secondary"),
        }
    }
}

impl Serialize for FallbackStep {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        match self {
            Self::Primary => serializer.serialize_str("primary"),
            Self::Build => serializer.serialize_str("build"),
            Self::LastKnownGood => serializer.serialize_str("last_known_good"),
            Self::Secondary => serializer.serialize_str("secondary"),
            Self::Cache(url) => {
                let value = format!("cache:{}", url.as_str());
                serializer.serialize_str(&value)
            }
        }
    }
}

impl<'de> Deserialize<'de> for FallbackStep {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = String::deserialize(deserializer)?;
        match raw.as_str() {
            "primary" => Ok(Self::Primary),
            "build" => Ok(Self::Build),
            "last_known_good" => Ok(Self::LastKnownGood),
            "secondary" => Ok(Self::Secondary),
            _ => match raw.strip_prefix("cache:").and_then(CacheUrl::parse) {
                Some(url) => Ok(Self::Cache(url)),
                None => Err(serde::de::Error::custom(
                    "invalid fallback step in cached policy",
                )),
            },
        }
    }
}

fn write_redacted_cache(url: &str, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    let Some((scheme, rest)) = url.split_once("://") else {
        return f.write_str("<cache>");
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let host = authority.rsplit('@').next().unwrap_or_default();
    write!(f, "{scheme}://{host}")
}

#[must_use]
pub(crate) fn redacted_cache(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return "<cache>".to_string();
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    format!(
        "{scheme}://{}",
        authority.rsplit('@').next().unwrap_or_default()
    )
}

#[must_use]
pub(crate) fn redact_cache_url_in(text: &str, raw_url: &str) -> String {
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

        let after_start = &text[url_start..];
        let token_len = after_start
            .bytes()
            .position(|b| {
                !b.is_ascii_graphic()
                    || matches!(
                        b,
                        b'\''
                            | b'"'
                            | b'<'
                            | b'>'
                            | b'`'
                            | b'('
                            | b')'
                            | b'{'
                            | b'}'
                            | b'|'
                            | b'^'
                            | b'\\'
                    )
            })
            .unwrap_or(after_start.len());
        let found = &after_start[..token_len];
        if found == raw_url || found.contains(['@', '?', '#']) {
            out.push_str(&redacted_cache(found));
        } else {
            out.push_str(found);
        }
        pos = url_start + token_len;
    }

    if out.contains(raw_url) {
        out.replace(raw_url, &safe_url)
    } else {
        out
    }
}

// Binary caches must be remote HTTP(S) stores, never a local Nix store.
fn valid_cache(url: &str) -> bool {
    let Some(("http" | "https", rest)) = url.split_once("://") else {
        return false;
    };
    if url
        .bytes()
        .any(|b| !b.is_ascii_graphic() || b"\\<>\"{}|^`".contains(&b))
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

pub(super) fn parse_order(order: &[String], source: &str) -> Result<Vec<FallbackStep>> {
    if order.first().map(String::as_str) != Some("primary") {
        return Err(PolicyError::Invalid(format!(
            "{source}.order must start with primary"
        )));
    }
    let mut steps = Vec::with_capacity(order.len());
    for (index, name) in order.iter().enumerate() {
        let step = match name.as_str() {
            "primary" => FallbackStep::Primary,
            "last_known_good" => FallbackStep::LastKnownGood,
            "secondary" => FallbackStep::Secondary,
            "build" => FallbackStep::Build,
            value => match value.strip_prefix("cache:") {
                Some(url) => match url.parse::<CacheUrl>() {
                    Ok(cache_url) => FallbackStep::Cache(cache_url),
                    Err(_) => {
                        return Err(PolicyError::Invalid(format!(
                            "{source}.order[{index}] requires a valid HTTP(S) cache URL"
                        )));
                    }
                },
                None => {
                    return Err(PolicyError::Invalid(format!(
                        "{source}.order[{index}] is unknown; expected primary, cache:<url>, build, last_known_good or secondary"
                    )));
                }
            },
        };
        if steps.contains(&step) {
            return Err(PolicyError::Invalid(format!(
                "{source}.order contains duplicate entry {step}"
            )));
        }
        steps.push(step);
    }
    Ok(steps)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_and_display_both_redact_credentials_and_query_tokens() {
        let raw = "https://alice:super-secret@cache.example.org:8443/path?token=topsecret#frag";
        let url: CacheUrl = raw.parse().expect("valid cache URL");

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
                if let Ok(url) = candidate.parse::<CacheUrl>() {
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

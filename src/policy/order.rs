use std::fmt;
use std::net::{Ipv4Addr, Ipv6Addr};

use super::{PolicyError, Result};

/// Validated remote HTTP(S) binary cache URL.
///
/// Always redacts credentials and query strings when formatted via `Display`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CacheUrl(String);

impl CacheUrl {
    pub fn parse(raw: &str) -> Option<Self> {
        valid_cache(raw).then(|| Self(raw.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn redacted(&self) -> String {
        redacted_cache(&self.0)
    }
}

impl fmt::Display for CacheUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.redacted())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FallbackStep {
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

pub fn redacted_cache(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return "<cache>".to_string();
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    format!(
        "{scheme}://{}",
        authority.rsplit('@').next().unwrap_or_default()
    )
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

pub(super) fn parse_order(order: Vec<String>, source: &str) -> Result<Vec<FallbackStep>> {
    if order.first().map(String::as_str) != Some("primary") {
        return Err(PolicyError::Invalid(format!(
            "{source}.order must start with primary"
        )));
    }
    let mut steps = Vec::new();
    for (index, name) in order.iter().enumerate() {
        let step = match name.as_str() {
            "primary" => FallbackStep::Primary,
            "last_known_good" => FallbackStep::LastKnownGood,
            "secondary" => FallbackStep::Secondary,
            "build" => FallbackStep::Build,
            value => match value.strip_prefix("cache:") {
                Some(url) => match CacheUrl::parse(url) {
                    Some(cache_url) => FallbackStep::Cache(cache_url),
                    None => {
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

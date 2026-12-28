use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use super::nfu_lock::OverrideEntry;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum TransitionKind {
    Opened,
    Kept,
    Switched,
    Removed,
}

impl TransitionKind {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Opened => "opened",
            Self::Kept => "kept",
            Self::Switched => "switched",
            Self::Removed => "removed",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct OverrideTransition {
    pub(crate) package: String,
    pub(crate) kind: TransitionKind,
    pub(crate) from: String,
    pub(crate) to: String,
    pub(crate) reason: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RemovalEvidence<'a> {
    #[cfg(test)]
    Unspecified,
    FallbackDisabled,
    Evaluated {
        verified_primary_packages: &'a BTreeSet<String>,
        planned_local_builds: &'a [String],
    },
}

#[cfg(test)]
#[must_use]
pub(crate) fn diff_transitions(
    old: &BTreeMap<String, OverrideEntry>,
    new: &BTreeMap<String, OverrideEntry>,
) -> Vec<OverrideTransition> {
    diff_transitions_with_evidence(old, new, RemovalEvidence::Unspecified)
}

#[must_use]
pub(crate) fn diff_transitions_with_evidence(
    old: &BTreeMap<String, OverrideEntry>,
    new: &BTreeMap<String, OverrideEntry>,
    evidence: RemovalEvidence<'_>,
) -> Vec<OverrideTransition> {
    let mut packages: BTreeSet<&str> = BTreeSet::new();
    packages.extend(old.keys().map(String::as_str));
    packages.extend(new.keys().map(String::as_str));

    let mut output = Vec::with_capacity(packages.len());
    for package in packages {
        match (old.get(package), new.get(package)) {
            (None, Some(entry)) => output.push(OverrideTransition {
                package: package.to_owned(),
                kind: TransitionKind::Opened,
                from: "primary".to_string(),
                to: entry.source.display_label().into_owned(),
                reason: if entry.detail.is_empty() {
                    entry.reason.display_label().to_string()
                } else {
                    entry.detail.clone()
                },
            }),
            (Some(entry), None) => {
                let reason = match evidence {
                    #[cfg(test)]
                    RemovalEvidence::Unspecified => "override removed",
                    RemovalEvidence::FallbackDisabled => "override removed (fallback disabled)",
                    RemovalEvidence::Evaluated {
                        verified_primary_packages,
                        planned_local_builds,
                    } => {
                        if verified_primary_packages.contains(package) {
                            "primary package passed the binary-cache probe"
                        } else if planned_local_builds
                            .iter()
                            .any(|planned| planned == package)
                        {
                            "primary package pending build validation"
                        } else {
                            "override removed (not in managed package list)"
                        }
                    }
                };
                output.push(OverrideTransition {
                    package: package.to_owned(),
                    kind: TransitionKind::Removed,
                    from: entry.source.display_label().into_owned(),
                    to: "primary".to_string(),
                    reason: reason.to_string(),
                });
            }
            (Some(old_entry), Some(new_entry)) => {
                let kind = if old_entry.source == new_entry.source {
                    TransitionKind::Kept
                } else {
                    TransitionKind::Switched
                };
                output.push(OverrideTransition {
                    package: package.to_owned(),
                    kind,
                    from: old_entry.source.display_label().into_owned(),
                    to: new_entry.source.display_label().into_owned(),
                    reason: if new_entry.detail.is_empty() {
                        new_entry.reason.display_label().to_string()
                    } else {
                        new_entry.detail.clone()
                    },
                });
            }
            (None, None) => {}
        }
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lockfile::{LockedSource, OverrideReason, OverrideSource};

    fn entry(source: OverrideSource, reason: OverrideReason, detail: &str) -> OverrideEntry {
        OverrideEntry {
            source,
            reason,
            detail: detail.to_string(),
            candidate_nixpkgs_rev: None,
        }
    }

    fn lkg_source(rev: &str) -> OverrideSource {
        OverrideSource::LastKnownGood {
            locked: LockedSource {
                fields: BTreeMap::from([
                    ("type".to_string(), "github".to_string()),
                    ("owner".to_string(), "nixos".to_string()),
                    ("repo".to_string(), "nixpkgs".to_string()),
                    ("rev".to_string(), rev.to_string()),
                    ("narHash".to_string(), "sha256-abc".to_string()),
                ]),
            },
            approved_commit: Some("deadbeef".to_string()),
        }
    }

    #[test]
    fn diff_transitions_covers_all_kinds_and_reason_fallback() {
        let stable = OverrideSource::Input {
            input: "nixpkgs-stable".to_string(),
        };
        let lkg = lkg_source("0123456789abcdef");

        let old = BTreeMap::from([
            (
                "kept-default".to_string(),
                entry(stable.clone(), OverrideReason::CacheMiss, "old detail"),
            ),
            (
                "kept-detail".to_string(),
                entry(stable.clone(), OverrideReason::BuildFailure, ""),
            ),
            (
                "removed".to_string(),
                entry(stable.clone(), OverrideReason::EvalFailure, "broken eval"),
            ),
            (
                "switched".to_string(),
                entry(stable.clone(), OverrideReason::CacheMiss, ""),
            ),
        ]);
        let new = BTreeMap::from([
            (
                "kept-default".to_string(),
                entry(stable.clone(), OverrideReason::CacheMiss, ""),
            ),
            (
                "kept-detail".to_string(),
                entry(
                    stable.clone(),
                    OverrideReason::BuildFailure,
                    "still failing",
                ),
            ),
            (
                "opened-default".to_string(),
                entry(stable, OverrideReason::EvalFailure, ""),
            ),
            (
                "opened-detail".to_string(),
                entry(lkg.clone(), OverrideReason::BuildFailure, "compile error"),
            ),
            (
                "switched".to_string(),
                entry(lkg, OverrideReason::BuildFailure, "stable also failed"),
            ),
        ]);

        let transitions = diff_transitions(&old, &new);
        assert_eq!(transitions.len(), 6);

        assert_eq!(transitions[0].package, "kept-default");
        assert_eq!(transitions[0].kind, TransitionKind::Kept);
        assert_eq!(transitions[0].from, "nixpkgs-stable");
        assert_eq!(transitions[0].to, "nixpkgs-stable");
        assert_eq!(transitions[0].reason, "Cache miss");

        assert_eq!(transitions[1].package, "kept-detail");
        assert_eq!(transitions[1].kind, TransitionKind::Kept);
        assert_eq!(transitions[1].from, "nixpkgs-stable");
        assert_eq!(transitions[1].to, "nixpkgs-stable");
        assert_eq!(transitions[1].reason, "still failing");

        assert_eq!(transitions[2].package, "opened-default");
        assert_eq!(transitions[2].kind, TransitionKind::Opened);
        assert_eq!(transitions[2].from, "primary");
        assert_eq!(transitions[2].to, "nixpkgs-stable");
        assert_eq!(transitions[2].reason, "Eval failure");

        assert_eq!(transitions[3].package, "opened-detail");
        assert_eq!(transitions[3].kind, TransitionKind::Opened);
        assert_eq!(transitions[3].from, "primary");
        assert_eq!(transitions[3].to, "last-known-good (0123456789ab)");
        assert_eq!(transitions[3].reason, "compile error");

        assert_eq!(transitions[4].package, "removed");
        assert_eq!(transitions[4].kind, TransitionKind::Removed);
        assert_eq!(transitions[4].from, "nixpkgs-stable");
        assert_eq!(transitions[4].to, "primary");
        assert_eq!(transitions[4].reason, "override removed");

        assert_eq!(transitions[5].package, "switched");
        assert_eq!(transitions[5].kind, TransitionKind::Switched);
        assert_eq!(transitions[5].from, "nixpkgs-stable");
        assert_eq!(transitions[5].to, "last-known-good (0123456789ab)");
        assert_eq!(transitions[5].reason, "stable also failed");
    }

    #[test]
    fn diff_transitions_empty_maps_returns_empty() {
        assert!(diff_transitions(&BTreeMap::new(), &BTreeMap::new()).is_empty());
    }

    #[test]
    fn diff_transitions_with_evidence_reports_accurate_removal_reasons() {
        let old = BTreeMap::from([(
            "editor".to_string(),
            entry(
                OverrideSource::Input {
                    input: "nixpkgs-stable".to_string(),
                },
                OverrideReason::CacheMiss,
                "",
            ),
        )]);
        let new = BTreeMap::new();

        let verified = BTreeSet::from(["editor".to_string()]);
        let t_verified = diff_transitions_with_evidence(
            &old,
            &new,
            RemovalEvidence::Evaluated {
                verified_primary_packages: &verified,
                planned_local_builds: &[],
            },
        );
        assert_eq!(t_verified.len(), 1);
        assert_eq!(t_verified[0].kind, TransitionKind::Removed);
        assert_eq!(t_verified[0].to, "primary");
        assert_eq!(
            t_verified[0].reason,
            "primary package passed the binary-cache probe"
        );

        let empty_verified = BTreeSet::new();
        let t_unmanaged = diff_transitions_with_evidence(
            &old,
            &new,
            RemovalEvidence::Evaluated {
                verified_primary_packages: &empty_verified,
                planned_local_builds: &[],
            },
        );
        assert_eq!(
            t_unmanaged[0].reason,
            "override removed (not in managed package list)"
        );

        let t_planned = diff_transitions_with_evidence(
            &old,
            &new,
            RemovalEvidence::Evaluated {
                verified_primary_packages: &empty_verified,
                planned_local_builds: &["editor".to_string()],
            },
        );
        assert_eq!(
            t_planned[0].reason,
            "primary package pending build validation"
        );

        let t_disabled =
            diff_transitions_with_evidence(&old, &new, RemovalEvidence::FallbackDisabled);
        assert_eq!(t_disabled[0].reason, "override removed (fallback disabled)");

        let t_plain = diff_transitions(&old, &new);
        assert_eq!(t_plain[0].reason, "override removed");
    }
}

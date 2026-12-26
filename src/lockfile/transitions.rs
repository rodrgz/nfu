use std::collections::{BTreeMap, BTreeSet};

use serde::Serialize;

use super::nfu_lock::OverrideEntry;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum TransitionKind {
    Opened,
    Kept,
    Switched,
    Removed,
}

impl TransitionKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Opened => "opened",
            Self::Kept => "kept",
            Self::Switched => "switched",
            Self::Removed => "removed",
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OverrideTransition {
    pub package: String,
    pub kind: TransitionKind,
    pub from: String,
    pub to: String,
    pub reason: String,
}

pub fn diff_transitions(
    old: &BTreeMap<String, OverrideEntry>,
    new: &BTreeMap<String, OverrideEntry>,
) -> Vec<OverrideTransition> {
    let mut packages = BTreeSet::new();
    packages.extend(old.keys().cloned());
    packages.extend(new.keys().cloned());

    let mut output = Vec::new();
    for package in packages {
        match (old.get(&package), new.get(&package)) {
            (None, Some(entry)) => output.push(OverrideTransition {
                package,
                kind: TransitionKind::Opened,
                from: "primary".to_string(),
                to: entry.source.display_label(),
                reason: if entry.detail.is_empty() {
                    entry.reason.display_label().to_string()
                } else {
                    entry.detail.clone()
                },
            }),
            (Some(entry), None) => output.push(OverrideTransition {
                package,
                kind: TransitionKind::Removed,
                from: entry.source.display_label(),
                to: "primary".to_string(),
                reason: "primary package passes validation again".to_string(),
            }),
            (Some(old_entry), Some(new_entry)) => {
                let kind = if old_entry.source == new_entry.source {
                    TransitionKind::Kept
                } else {
                    TransitionKind::Switched
                };
                output.push(OverrideTransition {
                    package,
                    kind,
                    from: old_entry.source.display_label(),
                    to: new_entry.source.display_label(),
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

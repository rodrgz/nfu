use std::fmt::Write as _;

use anstyle::{AnsiColor, Effects, Style};
use serde::Serialize;

use crate::lockfile::TransitionKind;
use crate::transaction::{
    BuildReport, InitReport, RollbackReport, RunReport, StatusReport, TargetReport,
};

use super::Result;

pub(super) const BOLD: Style = Style::new().effects(Effects::BOLD);
const DIM: Style = Style::new().effects(Effects::DIMMED);
pub(super) const CYAN: Style = Style::new().fg_color(Some(anstyle::Color::Ansi(AnsiColor::Cyan)));
const GREEN: Style = Style::new().fg_color(Some(anstyle::Color::Ansi(AnsiColor::Green)));
const YELLOW: Style = Style::new().fg_color(Some(anstyle::Color::Ansi(AnsiColor::Yellow)));
const RED: Style = Style::new().fg_color(Some(anstyle::Color::Ansi(AnsiColor::Red)));

pub(super) fn to_pretty_json<T: Serialize>(value: &T) -> Result<String> {
    let mut out = serde_json::to_string_pretty(value)?;
    out.push('\n');
    Ok(out)
}

pub(super) fn format_status_human(r: &StatusReport, verbose: bool) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "{BOLD}Target:{BOLD:#} {CYAN}{}{CYAN:#}", r.target);
    let _ = writeln!(
        out,
        "{BOLD}Lock pair:{BOLD:#} {}",
        r.lock_pair_status.as_str()
    );
    if let Some(error) = &r.configuration_error {
        let _ = writeln!(
            out,
            "{YELLOW}The configuration could not be read:{YELLOW:#} {error}"
        );
    }
    if !r.lock_present {
        out.push_str("Override lock missing. Restore nfu.lock from Git.\n");
    }
    match &r.last_successful_build {
        Some(ts) => {
            let date = ts.split('T').next().unwrap_or(ts);
            let _ = writeln!(out, "{BOLD}Last successful build:{BOLD:#} {date}");
        }
        None => {
            let _ = writeln!(
                out,
                "{BOLD}Last successful build:{BOLD:#} {DIM}none recorded{DIM:#}"
            );
        }
    }

    if r.active_overrides.is_empty() {
        let _ = writeln!(out, "\n{GREEN}0 active overrides{GREEN:#}");
    } else {
        out.push('\n');
        let pkg_w = r
            .active_overrides
            .keys()
            .map(|k| k.chars().count())
            .max()
            .unwrap_or(7)
            .max(7)
            + 4;
        let src_w = r
            .active_overrides
            .values()
            .map(|v| v.source.short_label().chars().count())
            .max()
            .unwrap_or(6)
            .max(6)
            + 4;
        let _ = writeln!(
            out,
            "{BOLD}{:<pkg_w$}{:<src_w$}Reason{BOLD:#}",
            "Package", "Source"
        );
        let rule_len = pkg_w + src_w + 16;
        let _ = write!(out, "{DIM}");
        for _ in 0..rule_len {
            out.push('─');
        }
        let _ = writeln!(out, "{DIM:#}");
        for (pkg, ov) in &r.active_overrides {
            let _ = writeln!(
                out,
                "{CYAN}{pkg:<pkg_w$}{CYAN:#}{YELLOW}{:<src_w$}{YELLOW:#}{}",
                ov.source.short_label(),
                ov.reason.display_label()
            );
            if verbose && !ov.detail.is_empty() {
                let _ = writeln!(out, "  {DIM}detail: {}{DIM:#}", ov.detail);
            }
        }
        let n = r.active_overrides.len();
        let label = if n == 1 { "override" } else { "overrides" };
        let _ = writeln!(out, "\n{YELLOW}{n} active {label}{YELLOW:#}");
    }

    if let Some(log) = &r.last_failure_log {
        let _ = writeln!(out, "{RED}Last failure diagnostic:{RED:#} {log}");
    }
    out
}

pub(super) fn format_run_human(r: &RunReport, verbose: bool) -> String {
    let mut out = String::new();
    let names: Vec<&str> = r.targets.keys().map(String::as_str).collect();
    let _ = writeln!(
        out,
        "{BOLD}Action:{BOLD:#} {} ({}, {}: {CYAN}{}{CYAN:#})",
        r.action,
        r.phase.as_str(),
        if names.len() == 1 {
            "target"
        } else {
            "targets"
        },
        names.join(", ")
    );

    if r.input_diffs.is_empty() {
        let note = if r.flake_lock_changed {
            "same sources, but flake.lock changed"
        } else {
            "unchanged"
        };
        let _ = writeln!(out, "{BOLD}Inputs:{BOLD:#} {DIM}{note}{DIM:#}");
    } else {
        let _ = writeln!(out, "{BOLD}Inputs:{BOLD:#}");
        for d in &r.input_diffs {
            let _ = writeln!(
                out,
                "  {CYAN}{}{CYAN:#}  {DIM}{}{DIM:#} -> {GREEN}{}{GREEN:#}",
                d.name, d.old_rev, d.new_rev
            );
        }
    }

    for (name, target) in &r.targets {
        if r.targets.len() > 1 {
            let _ = writeln!(out, "\n{BOLD}Target {CYAN}{name}{CYAN:#}");
        }
        format_target(&mut out, target, verbose);
    }
    if r.targets.len() > 1 && !r.notes.is_empty() {
        out.push('\n');
    }
    for note in &r.notes {
        let _ = writeln!(out, "{YELLOW}Note:{YELLOW:#} {note}");
    }
    if r.preview_reused {
        let _ = writeln!(out, "{GREEN}Reused the saved preview.{GREEN:#}");
    }
    out
}

fn format_target(out: &mut String, target: &TargetReport, verbose: bool) {
    if target.transitions.is_empty() {
        let _ = writeln!(
            out,
            "{BOLD}Overrides:{BOLD:#} {GREEN}none active (all managed packages use primary){GREEN:#}"
        );
    } else {
        let _ = writeln!(out, "{BOLD}Overrides:{BOLD:#}");
        let kind_width = target
            .transitions
            .iter()
            .map(|t| t.kind.as_str().len())
            .max()
            .unwrap_or(0);
        let package_width = target
            .transitions
            .iter()
            .map(|t| t.package.chars().count())
            .max()
            .unwrap_or(0);
        for t in &target.transitions {
            let badge_style = match t.kind {
                TransitionKind::Opened | TransitionKind::Switched => YELLOW,
                TransitionKind::Kept => CYAN,
                TransitionKind::Removed => GREEN,
            };
            let kind = t.kind.as_str();
            let kind_padding = kind_width - kind.len();
            let _ = write!(
                out,
                "  {badge_style}[{kind}]{badge_style:#} {padding:kind_padding$}{BOLD}{:<package_width$}{BOLD:#}  ",
                t.package,
                padding = ""
            );
            match t.kind {
                TransitionKind::Kept => {
                    let _ = write!(out, "{}", t.to);
                }
                TransitionKind::Opened | TransitionKind::Switched | TransitionKind::Removed => {
                    let _ = write!(out, "{} -> {}", t.from, t.to);
                }
            }

            if t.kind == TransitionKind::Removed {
                let _ = writeln!(out, "  {}", t.reason);
                continue;
            }

            let active = target.active_overrides.get(&t.package);
            match active {
                Some(entry) => {
                    let _ = writeln!(
                        out,
                        "  primary: {}",
                        entry.reason.display_label().to_ascii_lowercase()
                    );
                }
                None => {
                    let _ = writeln!(out, "  primary: reason unavailable");
                }
            }
            if verbose
                && active.is_none_or(|entry| !entry.detail.is_empty())
                && !t.reason.is_empty()
            {
                let _ = writeln!(out, "    {DIM}detail: {}{DIM:#}", t.reason);
            }
        }
    }

    for note in &target.notes {
        let _ = writeln!(out, "{YELLOW}Note:{YELLOW:#} {note}");
    }
    if !target.planned_local_builds.is_empty() {
        let _ = writeln!(
            out,
            "{YELLOW}Pending build validation:{YELLOW:#} {}",
            target.planned_local_builds.join(", ")
        );
    }
}

pub(super) fn format_build_human(r: &BuildReport) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "{GREEN}Validated {}.{GREEN:#}", r.target);
    for path in &r.out_paths {
        let _ = writeln!(out, "{path}");
    }
    for link in &r.out_links {
        let _ = writeln!(out, "{BOLD}Link:{BOLD:#} {link}");
    }
    out
}

pub(super) fn format_init_human(r: &InitReport) -> String {
    let mut out = String::new();
    let lock = if r.created_lock { "created" } else { "kept" };
    if let Some(targets) = &r.configured_targets {
        let _ = writeln!(
            out,
            "{BOLD}flake.nix already has a valid `nfu` output{BOLD:#} (targets: {CYAN}{}{CYAN:#})",
            targets.join(", ")
        );
        let _ = writeln!(out, "  nfu.lock: {lock}");
    } else {
        let _ = writeln!(out, "{BOLD}Initialized nfu:{BOLD:#}");
        let _ = writeln!(out, "  nfu.lock: {lock}");
        let _ = writeln!(
            out,
            "  target: {CYAN}{}{CYAN:#} [{} -> {}]",
            r.detected_target,
            r.detected_type.as_str(),
            r.detected_attr
        );
        let _ = writeln!(
            out,
            "  inputs: primary = {}, secondary = {}",
            r.primary_input,
            r.secondary_input.as_deref().unwrap_or("disabled")
        );
    }
    if let Some(warning) = &r.discovery_warning {
        let _ = writeln!(out, "Warning: {warning}");
    }
    out.push('\n');
    out.push_str(&r.snippet);
    out.push('\n');
    out
}

pub(super) fn format_rollback_human(r: &RollbackReport) -> String {
    format!("{}\n", r.message)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use crate::lockfile::{
        LockedSource, OverrideEntry, OverrideReason, OverrideSource, OverrideTransition,
    };
    use crate::transaction::{RunAction, RunPhase};

    use super::*;

    #[test]
    fn run_report_summarizes_transitions_and_shows_details_only_when_verbose() {
        let long_detail = "nixpkgs requires local build (python3.14-pykeepass-4.2.0, qutebrowser-3.7.0); nixos-unstable 08188e72276848880a783b2a36619fe3766f3173 1/10 (cdaea047fcab) cache:https://cache.nixos.org requires local build (qutebrowser-3.7.0)";
        let release = |rev: &str| OverrideSource::Release {
            locked: LockedSource {
                fields: BTreeMap::from([
                    ("type".into(), "github".into()),
                    ("owner".into(), "NixOS".into()),
                    ("repo".into(), "nixpkgs".into()),
                    ("rev".into(), rev.into()),
                    ("narHash".into(), "sha256-example".into()),
                ]),
                options: BTreeMap::new(),
            },
        };
        let entry = |source, reason, detail: &str| OverrideEntry {
            source,
            reason,
            detail: detail.to_owned(),
        };
        let report = RunReport {
            action: RunAction::Update,
            phase: RunPhase::Prepared,
            input_diffs: Vec::new(),
            flake_lock_changed: false,
            nfu_lock_changed: false,
            preview_reused: false,
            notes: Vec::new(),
            targets: BTreeMap::new(),
        };
        let target = TargetReport {
            transitions: vec![
                OverrideTransition {
                    package: "hello".to_string(),
                    kind: TransitionKind::Opened,
                    from: "primary".to_string(),
                    to: "nixpkgs-stable".to_string(),
                    reason: "Eval failure".to_string(),
                },
                OverrideTransition {
                    package: "qutebrowser".to_string(),
                    kind: TransitionKind::Kept,
                    from: "release (23bf3288d87f)".to_string(),
                    to: "release (23bf3288d87f)".to_string(),
                    reason: long_detail.to_string(),
                },
                OverrideTransition {
                    package: "git".to_string(),
                    kind: TransitionKind::Switched,
                    from: "release (111111111111)".to_string(),
                    to: "release (222222222222)".to_string(),
                    reason: "nixpkgs failed to build; previous release also failed".to_string(),
                },
                OverrideTransition {
                    package: "ripgrep".to_string(),
                    kind: TransitionKind::Removed,
                    from: "nixpkgs-stable".to_string(),
                    to: "primary".to_string(),
                    reason: "override removed (fallback disabled)".to_string(),
                },
                OverrideTransition {
                    package: "missing".to_string(),
                    kind: TransitionKind::Kept,
                    from: "nixpkgs-stable".to_string(),
                    to: "nixpkgs-stable".to_string(),
                    reason: "first; second".to_string(),
                },
            ],
            active_overrides: BTreeMap::from([
                (
                    "hello".to_string(),
                    entry(
                        OverrideSource::Input {
                            input: "nixpkgs-stable".to_string(),
                        },
                        OverrideReason::EvalFailure,
                        "",
                    ),
                ),
                (
                    "qutebrowser".to_string(),
                    entry(
                        release("23bf3288d87f"),
                        OverrideReason::CacheMiss,
                        long_detail,
                    ),
                ),
                (
                    "git".to_string(),
                    entry(
                        release("222222222222"),
                        OverrideReason::EvalFailure,
                        "nixpkgs failed to build; previous release also failed",
                    ),
                ),
            ]),
            planned_local_builds: Vec::new(),
            notes: Vec::new(),
        };
        let mut report = report;
        report.targets.insert("host".to_owned(), target);

        let human = anstream::adapter::strip_str(&format_run_human(&report, false)).to_string();
        assert_eq!(
            human,
            concat!(
                "Action: update (prepared, target: host)\n",
                "Inputs: unchanged\n",
                "Overrides:\n",
                "  [opened]   hello        primary -> nixpkgs-stable  primary: eval failure\n",
                "  [kept]     qutebrowser  release (23bf3288d87f)  primary: cache miss\n",
                "  [switched] git          release (111111111111) -> release (222222222222)  primary: eval failure\n",
                "  [removed]  ripgrep      nixpkgs-stable -> primary  override removed (fallback disabled)\n",
                "  [kept]     missing      nixpkgs-stable  primary: reason unavailable\n",
            )
        );

        let verbose = anstream::adapter::strip_str(&format_run_human(&report, true)).to_string();
        assert!(verbose.contains(&format!("    detail: {long_detail}\n")));
        assert!(
            verbose.contains("    detail: nixpkgs failed to build; previous release also failed\n")
        );
        assert!(verbose.contains("    detail: first; second\n"));
        assert!(!verbose.contains("    detail: override removed"));
        assert!(!verbose.contains("    detail: Eval failure"));

        let json: serde_json::Value =
            serde_json::from_str(&to_pretty_json(&report).unwrap()).unwrap();
        assert_eq!(json["targets"]["host"]["transitions"][1]["kind"], "kept");
        assert_eq!(
            json["targets"]["host"]["transitions"][1]["from"],
            "release (23bf3288d87f)"
        );
        assert_eq!(
            json["targets"]["host"]["transitions"][1]["to"],
            "release (23bf3288d87f)"
        );
        assert_eq!(
            json["targets"]["host"]["transitions"][1]["reason"],
            long_detail
        );
    }

    #[test]
    fn status_report_serializes_expected_json_contract() {
        let mut overrides = BTreeMap::new();
        overrides.insert(
            "hello".to_string(),
            OverrideEntry {
                source: OverrideSource::Input {
                    input: "nixpkgs-stable".to_string(),
                },
                reason: OverrideReason::CacheMiss,
                detail: String::new(),
            },
        );
        let report = StatusReport {
            lock_present: true,
            lock_pair_status: crate::transaction::LockPairStatus::Validated,
            target: "host".to_string(),
            last_successful_build: Some("2026-12-26T00:00:00Z".to_string()),
            active_count: overrides.len(),
            active_overrides: overrides,
            last_failure_log: None,
            configuration_error: None,
        };
        let value: serde_json::Value =
            serde_json::from_str(&to_pretty_json(&report).unwrap()).unwrap();
        let keys: Vec<&str> = value
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            keys,
            [
                "activeCount",
                "configurationError",
                "lastFailureLog",
                "lastSuccessfulBuild",
                "lockPairStatus",
                "lockPresent",
                "overrides",
                "target",
            ]
        );
        assert_eq!(value["activeCount"], 1);
        assert_eq!(value["overrides"]["hello"]["input"], "nixpkgs-stable");
    }
}

use std::fmt::Write as _;

use anstyle::{AnsiColor, Effects, Style};
use serde::Serialize;

use crate::lockfile::TransitionKind;
use crate::transaction::{BuildReport, InitReport, RollbackReport, RunReport, StatusReport};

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
    if !r.lock_present {
        out.push_str(
            "Override lock missing. Check lock_file in nfu.toml or restore the file from Git.\n",
        );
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

pub(super) fn format_run_human(r: &RunReport) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "{BOLD}Action:{BOLD:#} {} ({}, target: {CYAN}{}{CYAN:#})",
        r.action,
        r.phase.as_str(),
        r.target
    );

    if r.input_diffs.is_empty() {
        let _ = writeln!(out, "{BOLD}Inputs:{BOLD:#} {DIM}unchanged{DIM:#}");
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

    if r.transitions.is_empty() {
        let _ = writeln!(
            out,
            "{BOLD}Overrides:{BOLD:#} {GREEN}none active (all managed packages use primary){GREEN:#}"
        );
    } else {
        let _ = writeln!(out, "{BOLD}Overrides:{BOLD:#}");
        for t in &r.transitions {
            let badge_style = match t.kind {
                TransitionKind::Opened | TransitionKind::Switched => YELLOW,
                TransitionKind::Kept => CYAN,
                TransitionKind::Removed => GREEN,
            };
            let _ = writeln!(
                out,
                "  {badge_style}[{}]{badge_style:#} {BOLD}{}{BOLD:#} ({} -> {}): {}",
                t.kind.as_str(),
                t.package,
                t.from,
                t.to,
                t.reason
            );
        }
    }

    for note in &r.notes {
        let _ = writeln!(out, "{YELLOW}Note:{YELLOW:#} {note}");
    }
    if !r.planned_local_builds.is_empty() {
        let _ = writeln!(
            out,
            "{YELLOW}Pending build validation:{YELLOW:#} {}",
            r.planned_local_builds.join(", ")
        );
    }
    if r.preview_reused {
        let _ = writeln!(out, "{GREEN}Reused the saved preview.{GREEN:#}");
    }
    out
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
    let _ = writeln!(out, "{BOLD}Initialized nfu configuration:{BOLD:#}");
    let _ = writeln!(
        out,
        "  nfu.toml: {} (target: {CYAN}{}{CYAN:#} [{} -> {}])",
        if r.created_toml { "created" } else { "kept" },
        r.detected_target,
        r.detected_type.as_str(),
        r.detected_attr
    );
    let _ = writeln!(
        out,
        "  nfu.lock: {}",
        if r.created_lock { "created" } else { "kept" }
    );
    let _ = writeln!(
        out,
        "  inputs: primary = {}, secondary = {}",
        r.primary_input,
        r.secondary_input.as_deref().unwrap_or("disabled")
    );
    if let Some(warning) = &r.discovery_warning {
        let _ = writeln!(out, "Warning: {warning}");
    }
    if r.baseline_validated {
        let _ = writeln!(out, "  baseline validated: {GREEN}yes{GREEN:#}");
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

    use crate::lockfile::{OverrideEntry, OverrideReason, OverrideSource};

    use super::*;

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
                candidate_nixpkgs_rev: None,
            },
        );
        let report = StatusReport {
            lock_present: true,
            lock_pair_status: crate::transaction::LockPairStatus::Validated,
            target: "lambda".to_string(),
            last_successful_build: Some("2026-12-26T00:00:00Z".to_string()),
            active_count: overrides.len(),
            active_overrides: overrides,
            last_failure_log: None,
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

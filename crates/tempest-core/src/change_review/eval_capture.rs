//! Opt-in, dev-only evaluation capture of accepted reviewer pairs.
//!
//! Disabled by default (`ReviewRequest::eval_capture == None`). Live reviews
//! (`tempest review`, MCP tools, app UI, PR Auto-Review) never enable it and
//! remain byte-identical.
//!
//! When explicitly opted into during offline dev-split evaluation, records each
//! accepted pair's original reviewer slot indices (`slotA`, `slotB`), the
//! winning `leadReviewer` chosen by `decide`, each side's individual grounding
//! and private scenario text, and the mapping from `preSortId` to the final
//! post-settlement `findingId`.
//!
//! Security and isolation invariants:
//! - Private scenario text is written ONLY under `<eval_dir>/captures/` with
//!   mode `0600` inside a `0700` directory via [`write_atomic_private_under`]
//!   (no symlink traversal, owner UID verified).
//! - Never written into `ReviewReport`, `summary.json`, report notes,
//!   telemetry, or logs.
//! - Fails closed on any invalid scope (non-`dev` split, re-review / non-full
//!   run, invalid `caseId` or `repeat`, relative or symlinked `eval_dir`, or
//!   any overlap with Tempest's data directory or the reviewed worktree).

use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::decide::Assessed;
use super::{Severity, Tier};
use crate::config::{Paths, write_atomic_private_under};

/// Schema version for isolated evaluation pair-capture files.
pub const PAIR_CAPTURE_SCHEMA_VERSION: u32 = 1;
/// Subdirectory inside the isolated evaluation directory where captures live.
pub const CAPTURES_SUBDIR: &str = "captures";
/// Only split permitted for opt-in evaluation pair capture.
pub const ALLOWED_CAPTURE_SPLIT: &str = "dev";
const MAX_CASE_ID_LEN: usize = 128;

/// Opt-in, dev-only configuration for capturing accepted reviewer pairs into
/// an isolated evaluation directory.
#[derive(Clone, PartialEq, Eq)]
pub struct EvalCaptureConfig {
    /// Absolute path to the isolated evaluation root directory. Capture files
    /// are written under `<eval_dir>/captures/<case_id>.<repeat>.json`.
    pub eval_dir: PathBuf,
    /// Case split name; must be `"dev"`.
    pub split: String,
    /// Safe single-component case identifier (ASCII alphanumeric, `-`, `_`).
    pub case_id: String,
    /// 1-based repeat index (`>= 1`).
    pub repeat: usize,
}

impl std::fmt::Debug for EvalCaptureConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EvalCaptureConfig")
            .field("split", &self.split)
            .field("case_id", &self.case_id)
            .field("repeat", &self.repeat)
            .finish_non_exhaustive()
    }
}

impl EvalCaptureConfig {
    /// Validate that this capture request is strictly within an allowed
    /// dev-only evaluation scope. Fails closed on any violation and returns
    /// the validated capture file name (`<case_id>.<repeat>.json`).
    pub fn validate(&self, paths: &Paths, worktree: &Path, full: bool) -> Result<String, String> {
        if !full {
            return Err(
                "evaluation pair capture requires a full review (not a re-review)".to_owned()
            );
        }
        if self.split != ALLOWED_CAPTURE_SPLIT {
            return Err(format!(
                "evaluation pair capture refused: split '{}' is outside allowed dev-only scope ('{ALLOWED_CAPTURE_SPLIT}')",
                self.split
            ));
        }
        if self.repeat == 0 {
            return Err("evaluation pair capture refused: repeat must be >= 1".to_owned());
        }
        if !is_safe_case_id(&self.case_id) {
            return Err(
                "evaluation pair capture refused: case_id must be non-empty ASCII alphanumeric, '-' or '_'"
                    .to_owned(),
            );
        }
        if !self.eval_dir.is_absolute() {
            return Err(
                "evaluation pair capture refused: eval_dir must be an absolute path".to_owned()
            );
        }
        if self.eval_dir.components().any(|c| matches!(c, Component::ParentDir)) {
            return Err(
                "evaluation pair capture refused: eval_dir must not contain '..' components"
                    .to_owned(),
            );
        }
        if let Ok(meta) = std::fs::symlink_metadata(&self.eval_dir)
            && (meta.file_type().is_symlink() || !meta.is_dir())
        {
            return Err(
                "evaluation pair capture refused: eval_dir must be a non-symlink directory"
                    .to_owned(),
            );
        }
        let captures_dir = self.eval_dir.join(CAPTURES_SUBDIR);
        if let Ok(meta) = std::fs::symlink_metadata(&captures_dir)
            && (meta.file_type().is_symlink() || !meta.is_dir())
        {
            return Err(
                "evaluation pair capture refused: captures subdirectory must be a non-symlink directory"
                    .to_owned(),
            );
        }

        let norm_eval = resolve_for_containment(&self.eval_dir)?;
        let norm_captures = norm_eval.join(CAPTURES_SUBDIR);
        let norm_config = resolve_for_containment(paths.root())?;
        let norm_worktree = resolve_for_containment(worktree)?;

        if norm_eval == norm_config
            || overlaps(&norm_captures, &norm_config)
            || norm_eval.starts_with(&norm_config)
        {
            return Err(
                "evaluation pair capture refused: eval_dir/captures must stay outside Tempest's data directory"
                    .to_owned(),
            );
        }
        if norm_eval == norm_worktree
            || overlaps(&norm_captures, &norm_worktree)
            || norm_eval.starts_with(&norm_worktree)
        {
            return Err(
                "evaluation pair capture refused: eval_dir/captures must stay outside the reviewed worktree"
                    .to_owned(),
            );
        }

        Ok(format!("{}.{}.json", self.case_id, self.repeat))
    }
}

fn is_safe_case_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_CASE_ID_LEN
        && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn overlaps(a: &Path, b: &Path) -> bool {
    a == b || a.starts_with(b) || b.starts_with(a)
}

/// Canonicalize the nearest existing ancestor of `path` and re-append any
/// non-existent tail components so containment checks normalize macOS
/// `/var` -> `/private/var` symlinks without following a symlink at the leaf.
fn resolve_for_containment(path: &Path) -> Result<PathBuf, String> {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|error| format!("cannot resolve working directory: {error}"))?
            .join(path)
    };
    let mut existing = abs.as_path();
    let mut tail = Vec::new();
    while !existing.exists() {
        let Some(name) = existing.file_name() else {
            break;
        };
        tail.push(name.to_os_string());
        let Some(parent) = existing.parent() else {
            break;
        };
        existing = parent;
    }
    let mut base = std::fs::canonicalize(existing).unwrap_or_else(|_| existing.to_path_buf());
    for part in tail.into_iter().rev() {
        base.push(part);
    }
    Ok(base)
}

/// One side of an accepted reviewer pair, preserving its original reviewer
/// slot, individual grounding, and private scenario text.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CapturedPairSide {
    pub reviewer: usize,
    pub agent: String,
    pub slot: usize,
    pub grounded: bool,
    pub shown: bool,
    pub severity: Severity,
    pub focused: bool,
    pub file: String,
    pub line: usize,
    pub title: String,
    pub failure_scenario: String,
}

impl std::fmt::Debug for CapturedPairSide {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CapturedPairSide")
            .field("reviewer", &self.reviewer)
            .field("agent", &self.agent)
            .field("slot", &self.slot)
            .field("grounded", &self.grounded)
            .field("shown", &self.shown)
            .field("severity", &self.severity)
            .field("focused", &self.focused)
            .finish_non_exhaustive()
    }
}

/// One accepted pair mapped from `decide`'s pre-sort finding ID across
/// settlement renumbering to its final `ReviewReport` finding ID.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CapturedPair {
    pub slot_a: usize,
    pub slot_b: usize,
    pub lead_reviewer: usize,
    pub lead_agent: String,
    pub pre_sort_id: String,
    pub finding_id: String,
    pub final_tier: Tier,
    pub side_a: CapturedPairSide,
    pub side_b: CapturedPairSide,
}

/// Isolated evaluation artifact recording accepted pairs for one dev-split
/// review run.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EvalPairCapture {
    pub schema_version: u32,
    pub case_id: String,
    pub repeat: usize,
    pub split: String,
    pub report_id: String,
    pub base: String,
    pub head: String,
    pub reviewers: [String; 2],
    pub pairing_mode: String,
    pub reviewer_finding_counts: [usize; 2],
    pub accepted_pairs: Vec<CapturedPair>,
}

pub(super) fn side_from_assessed(
    assessed: &Assessed,
    slot: usize,
    reviewer_names: &[String],
) -> CapturedPairSide {
    CapturedPairSide {
        reviewer: assessed.reviewer,
        agent: reviewer_names.get(assessed.reviewer).cloned().unwrap_or_default(),
        slot,
        grounded: assessed.grounded,
        shown: assessed.withheld.is_none(),
        severity: assessed.severity,
        focused: assessed.raw.focused,
        file: assessed.file.clone().unwrap_or_else(|| assessed.raw.file.trim().to_owned()),
        line: assessed.raw.line,
        title: assessed.raw.title.trim().to_owned(),
        failure_scenario: assessed.raw.failure_scenario.trim().to_owned(),
    }
}

/// Validate scope and atomically write an `EvalPairCapture` with mode `0600`
/// inside `<eval_dir>/captures/` (`0700`, `O_NOFOLLOW`). Error messages never
/// include private scenario text.
pub(super) fn write_pair_capture(
    cfg: &EvalCaptureConfig,
    paths: &Paths,
    worktree: &Path,
    full: bool,
    capture: &EvalPairCapture,
) -> Result<PathBuf, String> {
    let file_name = cfg.validate(paths, worktree, full)?;
    let bytes = serde_json::to_vec_pretty(capture)
        .map_err(|_| "failed to serialize evaluation pair capture".to_owned())?;
    write_atomic_private_under(&cfg.eval_dir, &[CAPTURES_SUBDIR], &file_name, &bytes)
        .map_err(|error| format!("failed to write evaluation pair capture: {}", error.kind()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_fails_closed_on_invalid_scope_and_paths() {
        let dir = tempfile::tempdir().unwrap();
        let eval_dir = dir.path().join("eval-out");
        let data_dir = eval_dir.join("data");
        let worktree = eval_dir.join("work").join("case.1").join("repo");
        std::fs::create_dir_all(&data_dir).unwrap();
        std::fs::create_dir_all(&worktree).unwrap();
        let paths = Paths::new(data_dir.clone());

        let valid = EvalCaptureConfig {
            eval_dir: eval_dir.clone(),
            split: "dev".to_owned(),
            case_id: "case-001".to_owned(),
            repeat: 1,
        };
        assert_eq!(valid.validate(&paths, &worktree, true).unwrap(), "case-001.1.json");

        // Re-review (full = false) refused.
        assert!(valid.validate(&paths, &worktree, false).is_err());

        // Held-out, legacy, empty, or arbitrary splits refused.
        for bad_split in ["heldout", "legacy", "", "prod", "DEV"] {
            let cfg = EvalCaptureConfig { split: bad_split.to_owned(), ..valid.clone() };
            assert!(cfg.validate(&paths, &worktree, true).is_err(), "split {bad_split:?}");
        }

        // Invalid case IDs and repeat 0 refused.
        for bad_id in ["", "../escape", "a/b", "a\\b", ".", "..", "case 1"] {
            let cfg = EvalCaptureConfig { case_id: bad_id.to_owned(), ..valid.clone() };
            assert!(cfg.validate(&paths, &worktree, true).is_err(), "case_id {bad_id:?}");
        }
        let zero_repeat = EvalCaptureConfig { repeat: 0, ..valid.clone() };
        assert!(zero_repeat.validate(&paths, &worktree, true).is_err());

        // Relative path or '..' component refused.
        let rel = EvalCaptureConfig { eval_dir: PathBuf::from("relative/out"), ..valid.clone() };
        assert!(rel.validate(&paths, &worktree, true).is_err());
        let parent =
            EvalCaptureConfig { eval_dir: eval_dir.join("sub").join(".."), ..valid.clone() };
        assert!(parent.validate(&paths, &worktree, true).is_err());

        // Overlapping Tempest data directory or worktree refused.
        let in_data = EvalCaptureConfig { eval_dir: data_dir.clone(), ..valid.clone() };
        assert!(in_data.validate(&paths, &worktree, true).is_err());
        let under_data = EvalCaptureConfig { eval_dir: data_dir.join("nested"), ..valid.clone() };
        assert!(under_data.validate(&paths, &worktree, true).is_err());
        let in_worktree = EvalCaptureConfig { eval_dir: worktree.clone(), ..valid.clone() };
        assert!(in_worktree.validate(&paths, &worktree, true).is_err());
        let under_worktree =
            EvalCaptureConfig { eval_dir: worktree.join("nested"), ..valid.clone() };
        assert!(under_worktree.validate(&paths, &worktree, true).is_err());

        // Symlinked eval_dir or captures subdirectory refused.
        #[cfg(unix)]
        {
            let target = dir.path().join("real-target");
            std::fs::create_dir_all(&target).unwrap();
            let sym_eval = dir.path().join("sym-eval");
            std::os::unix::fs::symlink(&target, &sym_eval).unwrap();
            let cfg = EvalCaptureConfig { eval_dir: sym_eval, ..valid.clone() };
            assert!(cfg.validate(&paths, &worktree, true).is_err());

            let eval_with_sym_cap = dir.path().join("eval-sym-cap");
            std::fs::create_dir_all(&eval_with_sym_cap).unwrap();
            std::os::unix::fs::symlink(&target, eval_with_sym_cap.join(CAPTURES_SUBDIR)).unwrap();
            let cfg = EvalCaptureConfig { eval_dir: eval_with_sym_cap, ..valid.clone() };
            assert!(cfg.validate(&paths, &worktree, true).is_err());
        }
    }

    #[test]
    fn debug_redacts_private_scenario_text() {
        let side = CapturedPairSide {
            reviewer: 1,
            agent: "Codex".to_owned(),
            slot: 0,
            grounded: true,
            shown: true,
            severity: Severity::Major,
            focused: false,
            file: "src/secret.rs".to_owned(),
            line: 12,
            title: "SENSITIVE_TITLE".to_owned(),
            failure_scenario: "SENSITIVE_SCENARIO_TEXT".to_owned(),
        };
        let dbg = format!("{side:?}");
        assert!(!dbg.contains("SENSITIVE_TITLE"), "{dbg}");
        assert!(!dbg.contains("SENSITIVE_SCENARIO_TEXT"), "{dbg}");
        assert!(!dbg.contains("src/secret.rs"), "{dbg}");
    }
}

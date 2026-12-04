//! Multi-agent fan-out: run one prompt across two to five agents in sibling
//! worktrees from the exact same base commit, remember the run, and decide
//! safely what "Keep this one" may offer to delete.
//!
//! Pure domain logic and persistence — no UI dependency.

use std::collections::{BTreeMap, HashSet};
use std::fs::OpenOptions;
use std::path::Path;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::config::{Paths, write_atomic};
use crate::types::AgentKind;
use crate::vcs::BaseSpec;
use crate::worktree::is_valid_worktree_name;

/// Minimum contestants allowed in one fan-out run.
pub const MIN_CONTESTANTS: usize = 2;

/// Maximum contestants allowed in one fan-out run.
pub const MAX_CONTESTANTS: usize = 5;

/// Default global cap on concurrently running agents when starting a fan-out run.
pub const DEFAULT_MAX_CONCURRENT_AGENTS: usize = 8;

/// Maximum runs retained in `fan-out-runs.json`.
pub const MAX_STORED_RUNS: usize = 50;

/// Maximum length of an auto-derived run name prefix.
const MAX_RUN_NAME_LEN: usize = 32;

/// Maximum length of a contestant slug component in a worktree name.
const MAX_CONTESTANT_SLUG_LEN: usize = 24;

/// Effective global concurrent-agent cap from `AppConfig::max_concurrent_agents`.
pub fn effective_agent_cap(configured: Option<usize>) -> usize {
    configured.unwrap_or(DEFAULT_MAX_CONCURRENT_AGENTS).max(MIN_CONTESTANTS)
}

/// One contestant requested for a fan-out run.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContestantSpec {
    pub agent: AgentKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
}

impl ContestantSpec {
    pub fn new(agent: AgentKind, model: Option<String>, effort: Option<String>) -> Self {
        let clean = |s: Option<String>| s.map(|v| v.trim().to_owned()).filter(|v| !v.is_empty());
        Self { agent, model: clean(model), effort: clean(effort) }
    }

    /// The default two contestants offered by the dialog.
    pub fn defaults() -> Vec<Self> {
        vec![Self::new(AgentKind::Claude, None, None), Self::new(AgentKind::Codex, None, None)]
    }

    /// Parse `agent[:model[:effort]]` as accepted by `tempest run fan-out --agent`.
    pub fn parse(raw: &str) -> Result<Self, String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err("Agent specification cannot be empty".to_owned());
        }
        let mut parts = trimmed.splitn(3, ':');
        let kind_str = parts.next().unwrap_or_default().trim();
        let agent = AgentKind::parse(kind_str).ok_or_else(|| {
            format!(
                "Unsupported agent '{kind_str}'. Expected one of: claude, codex, pi, antigravity"
            )
        })?;
        let model = parts.next().map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned);
        let effort = parts.next().map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned);
        let spec = Self { agent, model, effort };
        spec.validate()?;
        Ok(spec)
    }

    /// Validate that optional model and effort cannot be misinterpreted as CLI flags
    /// or contain control characters.
    pub fn validate(&self) -> Result<(), String> {
        if let Some(model) = &self.model
            && (model.starts_with('-') || model.chars().any(char::is_control))
        {
            return Err(format!("Invalid model name: '{model}'"));
        }
        if let Some(effort) = &self.effort
            && (effort.starts_with('-') || effort.chars().any(char::is_control))
        {
            return Err(format!("Invalid effort level: '{effort}'"));
        }
        Ok(())
    }

    /// Short human-readable label for a tab or comparison card.
    pub fn display_label(&self) -> String {
        let base = self.agent.default_label();
        match (&self.model, &self.effort) {
            (Some(model), Some(effort)) => format!("{base} ({model} · {effort})"),
            (Some(model), None) => format!("{base} ({model})"),
            (None, Some(effort)) => format!("{base} ({effort})"),
            (None, None) => base.to_owned(),
        }
    }

    /// Safe worktree-name suffix for this contestant (e.g. `claude`, `claude-opus`, `codex-gpt-5`).
    pub fn slug(&self) -> String {
        let mut raw = self.agent.as_str().to_owned();
        if let Some(model) = &self.model {
            let model_slug = sanitize_slug(model, 16);
            if !model_slug.is_empty() {
                raw.push('-');
                raw.push_str(&model_slug);
            }
        }
        sanitize_slug(&raw, MAX_CONTESTANT_SLUG_LEN)
    }
}

/// Errors raised while validating or planning a fan-out run.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum FanOutError {
    #[error("Prompt cannot be empty")]
    EmptyPrompt,
    #[error("At least {MIN_CONTESTANTS} contestants are required (got {0})")]
    TooFewContestants(usize),
    #[error("At most {MAX_CONTESTANTS} contestants are allowed per run (got {0})")]
    TooManyContestants(usize),
    #[error("{0}")]
    InvalidContestant(String),
    #[error("Run name contains invalid characters: '{0}'")]
    InvalidRunName(String),
    #[error(
        "Starting {requested} agents would exceed the global limit of {cap} concurrent agents ({running} already running)"
    )]
    GlobalCapExceeded { running: usize, requested: usize, cap: usize },
}

/// One planned contestant worktree, branch, and tab label.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlannedContestant {
    pub spec: ContestantSpec,
    pub worktree_name: String,
    pub branch_name: String,
    pub tab_label: String,
}

/// A validated, collision-free plan for starting a fan-out run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunPlan {
    pub run_name: String,
    pub prompt: String,
    pub base: BaseSpec,
    pub contestants: Vec<PlannedContestant>,
}

/// Convert free-form text into a safe lowercase slug usable in worktree and branch names.
pub fn sanitize_slug(text: &str, max_len: usize) -> String {
    let mut out = String::new();
    let mut prev_dash = true;
    for ch in text.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash {
            out.push('-');
            prev_dash = true;
        }
        if out.len() >= max_len {
            break;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    while out.starts_with('-') {
        out.remove(0);
    }
    out
}

/// Derive a short, valid worktree-safe run name from a user-supplied name or prompt.
pub fn derive_run_name(explicit: Option<&str>, prompt: &str) -> Result<String, FanOutError> {
    if let Some(name) = explicit.map(str::trim).filter(|s| !s.is_empty()) {
        if !is_valid_worktree_name(name) {
            return Err(FanOutError::InvalidRunName(name.to_owned()));
        }
        return Ok(name.to_owned());
    }
    let from_prompt = sanitize_slug(prompt, MAX_RUN_NAME_LEN);
    if from_prompt.is_empty() { Ok("fan-out".to_owned()) } else { Ok(from_prompt) }
}

/// Validate inputs, enforce caps, and compute unique worktree and branch names
/// for every contestant before touching disk or launching any agent.
#[allow(clippy::too_many_arguments)]
pub fn plan_run(
    prompt: &str,
    explicit_name: Option<&str>,
    base: BaseSpec,
    contestants: Vec<ContestantSpec>,
    existing_worktrees: &[String],
    existing_branches: &[String],
    running_agents: usize,
    max_concurrent_agents: Option<usize>,
) -> Result<RunPlan, FanOutError> {
    let prompt = prompt.trim();
    if prompt.is_empty() {
        return Err(FanOutError::EmptyPrompt);
    }
    if contestants.len() < MIN_CONTESTANTS {
        return Err(FanOutError::TooFewContestants(contestants.len()));
    }
    if contestants.len() > MAX_CONTESTANTS {
        return Err(FanOutError::TooManyContestants(contestants.len()));
    }
    for spec in &contestants {
        spec.validate().map_err(FanOutError::InvalidContestant)?;
    }
    let cap = effective_agent_cap(max_concurrent_agents);
    if running_agents.saturating_add(contestants.len()) > cap {
        return Err(FanOutError::GlobalCapExceeded {
            running: running_agents,
            requested: contestants.len(),
            cap,
        });
    }

    let run_name = derive_run_name(explicit_name, prompt)?;

    // Track used names case-insensitively too, since macOS filesystems (APFS)
    // and git refs are often case-insensitive.
    let mut taken: HashSet<String> = existing_worktrees
        .iter()
        .chain(existing_branches.iter())
        .map(|name| name.to_ascii_lowercase())
        .collect();

    // Pre-compute raw contestant slugs to see which ones repeat within this run.
    let raw_slugs: Vec<String> = contestants.iter().map(ContestantSpec::slug).collect();
    let mut slug_counts: BTreeMap<String, usize> = BTreeMap::new();
    for slug in &raw_slugs {
        *slug_counts.entry(slug.clone()).or_insert(0) += 1;
    }
    let mut slug_seen: BTreeMap<String, usize> = BTreeMap::new();

    let mut planned = Vec::with_capacity(contestants.len());
    for (spec, slug) in contestants.into_iter().zip(raw_slugs) {
        let ordinal = {
            let count = slug_seen.entry(slug.clone()).or_insert(0);
            *count += 1;
            *count
        };
        let needs_ordinal = slug_counts.get(&slug).copied().unwrap_or(0) > 1;
        let base_candidate = if needs_ordinal {
            format!("{run_name}-{slug}-{ordinal}")
        } else {
            format!("{run_name}-{slug}")
        };

        let mut candidate = base_candidate.clone();
        let mut suffix = 2usize;
        while taken.contains(&candidate.to_ascii_lowercase()) || !is_valid_worktree_name(&candidate)
        {
            candidate = format!("{base_candidate}-{suffix}");
            suffix += 1;
        }
        taken.insert(candidate.to_ascii_lowercase());

        let tab_label = if needs_ordinal {
            format!("{} #{ordinal}", spec.display_label())
        } else {
            spec.display_label()
        };

        planned.push(PlannedContestant {
            spec,
            branch_name: candidate.clone(),
            worktree_name: candidate,
            tab_label,
        });
    }

    Ok(RunPlan { run_name, prompt: prompt.to_owned(), base, contestants: planned })
}

// --- Persistent run record ---

/// One contestant's recorded identity inside a [`FanOutRun`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FanOutContestant {
    pub id: String,
    pub agent: AgentKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    pub worktree_id: String,
    pub worktree_name: String,
    pub worktree_path: String,
    pub branch_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prepare_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch_error: Option<String>,
}

impl FanOutContestant {
    pub fn display_label(&self) -> String {
        ContestantSpec::new(self.agent, self.model.clone(), self.effort.clone()).display_label()
    }
}

/// One multi-agent fan-out run remembered by Tempest.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FanOutRun {
    pub id: String,
    pub name: String,
    pub repo_id: String,
    pub repo_path: String,
    pub repo_name: String,
    pub prompt: String,
    pub base_label: String,
    pub base_commit: String,
    pub created_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kept_worktree_path: Option<String>,
    #[serde(default)]
    pub contestants: Vec<FanOutContestant>,
}

impl FanOutRun {
    /// Short form of the base commit hash for display.
    pub fn short_base_commit(&self) -> &str {
        let len = self.base_commit.len().min(8);
        &self.base_commit[..len]
    }
}

/// Persistent collection of fan-out runs (`fan-out-runs.json`).
/// Tolerant of missing or corrupt files and of worktrees that have since been deleted.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FanOutStore {
    #[serde(default)]
    pub runs: Vec<FanOutRun>,
}

impl FanOutStore {
    /// Load runs from `fan-out-runs.json`. Missing or unparseable files yield an empty store.
    pub fn load(paths: &Paths) -> Self {
        let Ok(text) = std::fs::read_to_string(paths.fan_out_runs_file()) else {
            return Self::default();
        };
        serde_json::from_str(&text).unwrap_or_default()
    }

    /// Save atomically to `fan-out-runs.json`.
    pub fn save(&self, paths: &Paths) -> std::io::Result<()> {
        let bytes = serde_json::to_vec_pretty(self).map_err(std::io::Error::other)?;
        write_atomic(&paths.fan_out_runs_file(), &bytes)
    }

    /// Insert a new run at the front (newest first), trimming to [`MAX_STORED_RUNS`].
    pub fn add_run(&mut self, run: FanOutRun) {
        self.runs.retain(|existing| existing.id != run.id);
        self.runs.insert(0, run);
        self.runs.truncate(MAX_STORED_RUNS);
    }

    /// Record which contestant's worktree was chosen via "Keep this one".
    pub fn mark_kept(&mut self, run_id: &str, worktree_path: &str) -> bool {
        if let Some(run) = self.runs.iter_mut().find(|r| r.id == run_id) {
            run.kept_worktree_path = Some(worktree_path.to_owned());
            return true;
        }
        false
    }

    /// Remove a run record by id (does not touch worktrees on disk).
    pub fn remove_run(&mut self, run_id: &str) -> bool {
        let before = self.runs.len();
        self.runs.retain(|r| r.id != run_id);
        self.runs.len() != before
    }

    /// Find the newest run that owns `worktree_path`, if any.
    pub fn run_for_worktree(&self, worktree_path: &str) -> Option<&FanOutRun> {
        self.runs
            .iter()
            .find(|run| run.contestants.iter().any(|c| c.worktree_path == worktree_path))
    }

    /// Find a run by its id.
    pub fn find(&self, run_id: &str) -> Option<&FanOutRun> {
        self.runs.iter().find(|r| r.id == run_id)
    }

    /// Acquire a short cross-process advisory lock, reload, apply `mutate`, and save.
    /// Safe when both the CLI and the app read/write `fan-out-runs.json`.
    pub fn update_locked<F>(paths: &Paths, mutate: F) -> std::io::Result<Self>
    where
        F: FnOnce(&mut Self),
    {
        if let Some(parent) = paths.fan_out_runs_file().parent() {
            std::fs::create_dir_all(parent)?;
        }
        let lock_path = paths.root().join(".fan-out-runs.lock");
        let mut opts = OpenOptions::new();
        opts.create(true).truncate(false).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let lock_file = opts.open(&lock_path)?;
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut locked = false;
        while Instant::now() < deadline {
            if lock_file.try_lock().is_ok() {
                locked = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        if !locked {
            return Err(std::io::Error::new(
                std::io::ErrorKind::WouldBlock,
                "Could not lock fan-out-runs.json",
            ));
        }
        let mut store = Self::load(paths);
        mutate(&mut store);
        store.save(paths)?;
        drop(lock_file);
        Ok(store)
    }

    /// Append a run safely across processes.
    pub fn append_run(paths: &Paths, run: FanOutRun) -> std::io::Result<Self> {
        Self::update_locked(paths, |store| store.add_run(run))
    }
}

// --- "Keep this one" cleanup policy ---

/// Live state of one sibling contestant's worktree evaluated for cleanup.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContestantCleanupInput {
    pub worktree_path: String,
    pub worktree_name: String,
    /// Whether the worktree still exists in Tempest / on disk.
    pub exists: bool,
    /// The repository's main/default checkout must never be deleted.
    pub is_default: bool,
    /// Names of any worktrees nested inside this directory.
    pub holds_nested: Vec<String>,
    /// True if any agent in this worktree is working or awaiting input.
    pub agent_busy: bool,
    /// `Some(true)` = uncommitted changes present; `Some(false)` = clean;
    /// `None` = could not be determined (fail closed: warn and require confirmation).
    pub has_uncommitted: Option<bool>,
}

/// Decision for one sibling contestant's worktree when keeping another.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CleanupDisposition {
    /// May be offered to the user through the standard archive/delete confirmation
    /// dialog (never deleted silently).
    Eligible {
        /// True when the worktree has uncommitted work (or its status could not be
        /// read), so the confirmation must explicitly warn about discarding changes.
        needs_dirty_confirmation: bool,
        /// True when uncommitted-change detection failed (fail-closed warning).
        uncommitted_unknown: bool,
    },
    /// Already removed; nothing to delete.
    AlreadyGone,
    /// Must NOT be offered for deletion right now (e.g., busy agent).
    Blocked { reason: String },
}

/// One entry in a [`KeepCleanupPlan`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeepCleanupItem {
    pub worktree_path: String,
    pub worktree_name: String,
    pub disposition: CleanupDisposition,
}

/// Complete cleanup evaluation when keeping one contestant of a fan-out run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeepCleanupPlan {
    pub kept_worktree_path: String,
    pub items: Vec<KeepCleanupItem>,
}

impl KeepCleanupPlan {
    /// Worktrees that may be offered for user-confirmed deletion.
    pub fn eligible(&self) -> Vec<&KeepCleanupItem> {
        self.items
            .iter()
            .filter(|item| matches!(item.disposition, CleanupDisposition::Eligible { .. }))
            .collect()
    }

    /// Worktrees that are blocked from deletion (with reasons).
    pub fn blocked(&self) -> Vec<(&KeepCleanupItem, &str)> {
        self.items
            .iter()
            .filter_map(|item| match &item.disposition {
                CleanupDisposition::Blocked { reason } => Some((item, reason.as_str())),
                _ => None,
            })
            .collect()
    }
}

/// Decide what "Keep this one" may offer to delete among sibling contestants.
///
/// Rules:
/// - Never includes `kept_worktree_path`.
/// - Already-deleted worktrees are marked [`CleanupDisposition::AlreadyGone`].
/// - Default worktree, worktrees holding nested worktrees, and worktrees with a
///   busy agent are always [`CleanupDisposition::Blocked`] (never offered).
/// - Worktrees with uncommitted changes (or unknown clean state) require explicit
///   dirty confirmation (`needs_dirty_confirmation = true`).
/// - Clean worktrees are eligible, and callers still route them through the
///   existing Archive/Delete confirmation dialog (never silently).
pub fn plan_keep_cleanup(
    kept_worktree_path: &str,
    contestants: &[ContestantCleanupInput],
) -> KeepCleanupPlan {
    let mut items = Vec::new();
    let mut seen = HashSet::new();
    for entry in contestants {
        if entry.worktree_path == kept_worktree_path || !seen.insert(entry.worktree_path.as_str()) {
            continue;
        }
        let disposition = if !entry.exists {
            CleanupDisposition::AlreadyGone
        } else if entry.is_default {
            CleanupDisposition::Blocked { reason: "Cannot delete the default worktree.".to_owned() }
        } else if !entry.holds_nested.is_empty() {
            CleanupDisposition::Blocked {
                reason: format!(
                    "Holds nested worktrees ({}). Delete those first.",
                    entry.holds_nested.join(", ")
                ),
            }
        } else if entry.agent_busy {
            CleanupDisposition::Blocked {
                reason: "Agent is still busy. Wait for it to finish or stop it first.".to_owned(),
            }
        } else {
            match entry.has_uncommitted {
                Some(false) => CleanupDisposition::Eligible {
                    needs_dirty_confirmation: false,
                    uncommitted_unknown: false,
                },
                Some(true) => CleanupDisposition::Eligible {
                    needs_dirty_confirmation: true,
                    uncommitted_unknown: false,
                },
                None => CleanupDisposition::Eligible {
                    needs_dirty_confirmation: true,
                    uncommitted_unknown: true,
                },
            }
        };
        items.push(KeepCleanupItem {
            worktree_path: entry.worktree_path.clone(),
            worktree_name: entry.worktree_name.clone(),
            disposition,
        });
    }
    KeepCleanupPlan { kept_worktree_path: kept_worktree_path.to_owned(), items }
}

/// Files modified by at least two contestants, mapping `relative_path -> contestant indices`.
/// Useful for offering a side-by-side comparison of two contestants' edits to the same file.
pub fn shared_changed_files(per_contestant: &[Vec<String>]) -> Vec<(String, Vec<usize>)> {
    let mut by_file: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for (index, files) in per_contestant.iter().enumerate() {
        for file in files {
            let list = by_file.entry(file.clone()).or_default();
            if list.last().copied() != Some(index) {
                list.push(index);
            }
        }
    }
    by_file.into_iter().filter(|(_, indices)| indices.len() >= 2).collect()
}

/// Read a repository-relative file safely inside `worktree_path`, preventing
/// path traversal outside the worktree root.
pub fn read_worktree_file_for_diff(worktree_path: &Path, relative: &str) -> Result<String, String> {
    const MAX_DIFF_BYTES: u64 = 2 * 1024 * 1024;
    let rel = Path::new(relative);
    if rel.is_absolute() || rel.components().any(|c| !matches!(c, std::path::Component::Normal(_)))
    {
        return Err(format!("Invalid relative path: {relative}"));
    }
    let root = worktree_path.canonicalize().map_err(|e| format!("Worktree unavailable: {e}"))?;
    let target = root.join(rel);
    if !target.exists() {
        return Ok(String::new());
    }
    let canonical = target.canonicalize().map_err(|e| format!("Could not open {relative}: {e}"))?;
    if !canonical.starts_with(&root) {
        return Err(format!("Path escapes worktree: {relative}"));
    }
    let meta = std::fs::metadata(&canonical).map_err(|e| e.to_string())?;
    if !meta.is_file() {
        return Err(format!("Not a regular file: {relative}"));
    }
    if meta.len() > MAX_DIFF_BYTES {
        return Err(format!("{relative} is too large to diff ({} bytes)", meta.len()));
    }
    let bytes = std::fs::read(&canonical).map_err(|e| e.to_string())?;
    if bytes.contains(&0) {
        return Err(format!("{relative} appears to be a binary file"));
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::PathResolver;
    use crate::worktree::WorktreeManager;

    fn run_git(dir: &Path, args: &[&str]) {
        let out = std::process::Command::new("git").args(args).current_dir(dir).output().unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    }

    #[test]
    fn contestant_spec_parsing_covers_agent_model_and_effort() {
        assert_eq!(
            ContestantSpec::parse("claude").unwrap(),
            ContestantSpec::new(AgentKind::Claude, None, None)
        );
        assert_eq!(
            ContestantSpec::parse("claude:opus").unwrap(),
            ContestantSpec::new(AgentKind::Claude, Some("opus".into()), None)
        );
        assert_eq!(
            ContestantSpec::parse("codex:gpt-5.3-codex:high").unwrap(),
            ContestantSpec::new(
                AgentKind::Codex,
                Some("gpt-5.3-codex".into()),
                Some("high".into())
            )
        );
        assert_eq!(
            ContestantSpec::parse("pi::medium").unwrap(),
            ContestantSpec::new(AgentKind::Pi, None, Some("medium".into()))
        );
        assert_eq!(
            ContestantSpec::parse("antigravity:gemini-3-pro:low").unwrap(),
            ContestantSpec::new(
                AgentKind::Antigravity,
                Some("gemini-3-pro".into()),
                Some("low".into())
            )
        );

        assert!(ContestantSpec::parse("").is_err());
        assert!(ContestantSpec::parse("unknown").is_err());
        assert!(ContestantSpec::parse("claude:--bad-flag").is_err());
        assert!(ContestantSpec::parse("codex:gpt-5:-effort").is_err());
        assert!(ContestantSpec::parse("claude:bad\nmodel").is_err());
    }

    #[test]
    fn base_spec_cli_parsing_handles_trunk_head_and_refs() {
        assert_eq!(BaseSpec::parse_cli("trunk").unwrap(), BaseSpec::Trunk);
        assert_eq!(BaseSpec::parse_cli("TRUNK").unwrap(), BaseSpec::Trunk);
        assert_eq!(BaseSpec::parse_cli("head").unwrap(), BaseSpec::CurrentHead);
        assert_eq!(BaseSpec::parse_cli("HEAD").unwrap(), BaseSpec::CurrentHead);
        assert_eq!(
            BaseSpec::parse_cli("feature/auth").unwrap(),
            BaseSpec::Ref("feature/auth".into())
        );
        assert!(BaseSpec::parse_cli("").is_err());
        assert!(BaseSpec::parse_cli("--all").is_err());
    }

    #[test]
    fn plan_run_enforces_contestant_count_and_global_cap() {
        let two = ContestantSpec::defaults();
        assert_eq!(
            plan_run("  ", None, BaseSpec::Trunk, two.clone(), &[], &[], 0, None),
            Err(FanOutError::EmptyPrompt)
        );
        assert_eq!(
            plan_run(
                "Fix bug",
                None,
                BaseSpec::Trunk,
                vec![ContestantSpec::new(AgentKind::Claude, None, None)],
                &[],
                &[],
                0,
                None,
            ),
            Err(FanOutError::TooFewContestants(1))
        );
        let six: Vec<ContestantSpec> =
            (0..6).map(|_| ContestantSpec::new(AgentKind::Claude, None, None)).collect();
        assert_eq!(
            plan_run("Fix bug", None, BaseSpec::Trunk, six, &[], &[], 0, None),
            Err(FanOutError::TooManyContestants(6))
        );

        // Global cap: default 8; 7 running + 2 requested -> refused.
        assert_eq!(
            plan_run("Fix bug", None, BaseSpec::Trunk, two.clone(), &[], &[], 7, None),
            Err(FanOutError::GlobalCapExceeded { running: 7, requested: 2, cap: 8 })
        );
        // Custom cap 4: 2 running + 2 requested -> allowed; 3 running + 2 -> refused.
        assert!(
            plan_run("Fix bug", None, BaseSpec::Trunk, two.clone(), &[], &[], 2, Some(4)).is_ok()
        );
        assert_eq!(
            plan_run("Fix bug", None, BaseSpec::Trunk, two, &[], &[], 3, Some(4)),
            Err(FanOutError::GlobalCapExceeded { running: 3, requested: 2, cap: 4 })
        );
    }

    #[test]
    fn plan_run_derives_unique_valid_names_and_avoids_collisions() {
        let contestants = vec![
            ContestantSpec::new(AgentKind::Claude, Some("opus".into()), Some("high".into())),
            ContestantSpec::new(AgentKind::Claude, Some("sonnet".into()), None),
            ContestantSpec::new(AgentKind::Codex, None, None),
            ContestantSpec::new(AgentKind::Codex, None, None),
        ];
        let existing_wt = vec!["auth-fix-claude-opus".to_owned()];
        let existing_br = vec!["auth-fix-codex-1".to_owned()];

        let plan = plan_run(
            "Fix OAuth token refresh",
            Some("auth-fix"),
            BaseSpec::Trunk,
            contestants,
            &existing_wt,
            &existing_br,
            0,
            None,
        )
        .unwrap();

        assert_eq!(plan.run_name, "auth-fix");
        let names: Vec<&str> = plan.contestants.iter().map(|c| c.worktree_name.as_str()).collect();
        assert_eq!(
            names,
            [
                "auth-fix-claude-opus-2",
                "auth-fix-claude-sonnet",
                "auth-fix-codex-1-2",
                "auth-fix-codex-2",
            ]
        );
        for contestant in &plan.contestants {
            assert!(is_valid_worktree_name(&contestant.worktree_name));
            assert_eq!(contestant.worktree_name, contestant.branch_name);
        }
        // Prompt-derived name when explicit name is omitted.
        let derived = plan_run(
            "Refactor the HTTP retry backoff!!",
            None,
            BaseSpec::CurrentHead,
            ContestantSpec::defaults(),
            &[],
            &[],
            0,
            None,
        )
        .unwrap();
        assert_eq!(derived.run_name, "refactor-the-http-retry-backoff");
        assert_eq!(derived.contestants[0].worktree_name, "refactor-the-http-retry-backoff-claude");
        assert_eq!(derived.contestants[1].worktree_name, "refactor-the-http-retry-backoff-codex");

        // Invalid explicit name rejected.
        assert!(matches!(
            plan_run(
                "Prompt",
                Some("../bad"),
                BaseSpec::Trunk,
                ContestantSpec::defaults(),
                &[],
                &[],
                0,
                None,
            ),
            Err(FanOutError::InvalidRunName(_))
        ));
    }

    #[test]
    fn store_persists_and_tolerates_corrupt_files_and_deleted_worktrees() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path());

        // Missing file loads empty.
        assert!(FanOutStore::load(&paths).runs.is_empty());

        // Corrupt file loads empty without panicking.
        std::fs::write(paths.fan_out_runs_file(), "not json{{{").unwrap();
        assert!(FanOutStore::load(&paths).runs.is_empty());

        let run = FanOutRun {
            id: "run-1".into(),
            name: "my-run".into(),
            repo_id: "repo-1".into(),
            repo_path: "/nonexistent/repo".into(),
            repo_name: "repo".into(),
            prompt: "Add tests".into(),
            base_label: "main".into(),
            base_commit: "0123456789abcdef0123456789abcdef01234567".into(),
            created_at_ms: 1_700_000_000_000,
            kept_worktree_path: None,
            contestants: vec![FanOutContestant {
                id: "c1".into(),
                agent: AgentKind::Claude,
                model: Some("opus".into()),
                effort: Some("high".into()),
                worktree_id: "wt1".into(),
                worktree_name: "my-run-claude".into(),
                worktree_path: "/definitely/deleted/worktree".into(),
                branch_name: "my-run-claude".into(),
                agent_id: Some("agent-1".into()),
                prepare_error: None,
                launch_error: None,
            }],
        };

        let store = FanOutStore::append_run(&paths, run.clone()).unwrap();
        assert_eq!(store.runs.len(), 1);
        let reloaded = FanOutStore::load(&paths);
        assert_eq!(reloaded.runs, vec![run]);
        assert_eq!(
            reloaded.run_for_worktree("/definitely/deleted/worktree").map(|r| r.id.as_str()),
            Some("run-1")
        );

        let updated = FanOutStore::update_locked(&paths, |s| {
            assert!(s.mark_kept("run-1", "/definitely/deleted/worktree"));
        })
        .unwrap();
        assert_eq!(
            updated.find("run-1").unwrap().kept_worktree_path.as_deref(),
            Some("/definitely/deleted/worktree")
        );
    }

    #[test]
    fn keep_cleanup_enforces_safety_rules() {
        let contestants = vec![
            ContestantCleanupInput {
                worktree_path: "/wt/winner".into(),
                worktree_name: "winner".into(),
                exists: true,
                is_default: false,
                holds_nested: vec![],
                agent_busy: false,
                has_uncommitted: Some(false),
            },
            ContestantCleanupInput {
                worktree_path: "/wt/clean".into(),
                worktree_name: "clean".into(),
                exists: true,
                is_default: false,
                holds_nested: vec![],
                agent_busy: false,
                has_uncommitted: Some(false),
            },
            ContestantCleanupInput {
                worktree_path: "/wt/dirty".into(),
                worktree_name: "dirty".into(),
                exists: true,
                is_default: false,
                holds_nested: vec![],
                agent_busy: false,
                has_uncommitted: Some(true),
            },
            ContestantCleanupInput {
                worktree_path: "/wt/unknown-dirty".into(),
                worktree_name: "unknown-dirty".into(),
                exists: true,
                is_default: false,
                holds_nested: vec![],
                agent_busy: false,
                has_uncommitted: None,
            },
            ContestantCleanupInput {
                worktree_path: "/wt/busy".into(),
                worktree_name: "busy".into(),
                exists: true,
                is_default: false,
                holds_nested: vec![],
                agent_busy: true,
                has_uncommitted: Some(false),
            },
            ContestantCleanupInput {
                worktree_path: "/wt/gone".into(),
                worktree_name: "gone".into(),
                exists: false,
                is_default: false,
                holds_nested: vec![],
                agent_busy: false,
                has_uncommitted: Some(false),
            },
            ContestantCleanupInput {
                worktree_path: "/wt/default".into(),
                worktree_name: "default".into(),
                exists: true,
                is_default: true,
                holds_nested: vec![],
                agent_busy: false,
                has_uncommitted: Some(false),
            },
            ContestantCleanupInput {
                worktree_path: "/wt/nested".into(),
                worktree_name: "nested".into(),
                exists: true,
                is_default: false,
                holds_nested: vec!["child".into()],
                agent_busy: false,
                has_uncommitted: Some(false),
            },
        ];

        let plan = plan_keep_cleanup("/wt/winner", &contestants);
        // Kept worktree is never included.
        assert!(plan.items.iter().all(|i| i.worktree_path != "/wt/winner"));

        let by_name =
            |name: &str| &plan.items.iter().find(|i| i.worktree_name == name).unwrap().disposition;
        assert_eq!(
            by_name("clean"),
            &CleanupDisposition::Eligible {
                needs_dirty_confirmation: false,
                uncommitted_unknown: false,
            }
        );
        assert_eq!(
            by_name("dirty"),
            &CleanupDisposition::Eligible {
                needs_dirty_confirmation: true,
                uncommitted_unknown: false,
            }
        );
        assert_eq!(
            by_name("unknown-dirty"),
            &CleanupDisposition::Eligible {
                needs_dirty_confirmation: true,
                uncommitted_unknown: true,
            }
        );
        assert!(
            matches!(by_name("busy"), CleanupDisposition::Blocked { reason } if reason.contains("busy"))
        );
        assert_eq!(by_name("gone"), &CleanupDisposition::AlreadyGone);
        assert!(matches!(by_name("default"), CleanupDisposition::Blocked { .. }));
        assert!(
            matches!(by_name("nested"), CleanupDisposition::Blocked { reason } if reason.contains("child"))
        );
        assert_eq!(plan.eligible().len(), 3);
        assert_eq!(plan.blocked().len(), 3);
    }

    #[test]
    fn shared_changed_files_finds_overlaps() {
        let shared = shared_changed_files(&[
            vec!["a.rs".into(), "b.rs".into()],
            vec!["b.rs".into(), "c.rs".into()],
            vec!["a.rs".into(), "b.rs".into()],
        ]);
        assert_eq!(shared, vec![("a.rs".into(), vec![0, 2]), ("b.rs".into(), vec![0, 1, 2])]);
    }

    #[test]
    fn base_resolution_and_worktree_creation_share_exact_commit_and_report_stats() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let data = root.join("data");
        let worktrees_dir = root.join("worktrees");
        let repo = root.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        run_git(&repo, &["init", "-q", "-b", "main"]);
        run_git(&repo, &["config", "user.name", "Test"]);
        run_git(&repo, &["config", "user.email", "t@example.com"]);
        run_git(&repo, &["config", "commit.gpgsign", "false"]);
        std::fs::write(repo.join("base.txt"), "line1\nline2\n").unwrap();
        run_git(&repo, &["add", "-A"]);
        run_git(&repo, &["commit", "-q", "-m", "initial"]);
        let main_sha = String::from_utf8(
            std::process::Command::new("git")
                .args(["rev-parse", "HEAD"])
                .current_dir(&repo)
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap()
        .trim()
        .to_owned();

        // Create a feature branch with an extra commit so Trunk != Ref("feat").
        run_git(&repo, &["checkout", "-q", "-b", "feat"]);
        std::fs::write(repo.join("feat.txt"), "feature\n").unwrap();
        run_git(&repo, &["add", "-A"]);
        run_git(&repo, &["commit", "-q", "-m", "feat commit"]);
        let feat_sha = String::from_utf8(
            std::process::Command::new("git")
                .args(["rev-parse", "HEAD"])
                .current_dir(&repo)
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap()
        .trim()
        .to_owned();
        assert_ne!(main_sha, feat_sha);

        let paths = Paths::new(&data);
        std::fs::create_dir_all(&data).unwrap();
        std::fs::write(
            paths.config_file(),
            serde_json::json!({ "worktreeRoot": worktrees_dir }).to_string(),
        )
        .unwrap();

        let mut manager = WorktreeManager::load(paths, PathResolver::default(), &|_| false);
        let added = manager.add_repo(repo.to_str().unwrap()).unwrap();

        let trunk = manager.resolve_base(&added.id, &BaseSpec::Trunk, None).unwrap();
        assert_eq!(trunk.label, "main");
        assert_eq!(trunk.commit, main_sha);

        let current = manager.resolve_base(&added.id, &BaseSpec::CurrentHead, Some(&repo)).unwrap();
        assert_eq!(current.label, "feat");
        assert_eq!(current.commit, feat_sha);

        let by_ref = manager.resolve_base(&added.id, &BaseSpec::Ref("feat".into()), None).unwrap();
        assert_eq!(by_ref.commit, feat_sha);

        // Create two worktrees from main_sha even though default checkout is on feat.
        let wt1 = manager
            .create_worktree_at(&added.id, "try-claude", "try-claude", &trunk.commit)
            .unwrap();
        let wt2 =
            manager.create_worktree_at(&added.id, "try-codex", "try-codex", &trunk.commit).unwrap();
        let head_of = |dir: &str| {
            String::from_utf8(
                std::process::Command::new("git")
                    .args(["rev-parse", "HEAD"])
                    .current_dir(dir)
                    .output()
                    .unwrap()
                    .stdout,
            )
            .unwrap()
            .trim()
            .to_owned()
        };
        assert_eq!(head_of(&wt1.worktree.path), main_sha);
        assert_eq!(head_of(&wt2.worktree.path), main_sha);
        assert_eq!(manager.branch_name(&wt1.worktree.path).as_deref(), Some("try-claude"));
        assert_eq!(manager.branch_name(&wt2.worktree.path).as_deref(), Some("try-codex"));

        // Modify a tracked file and add an untracked file in wt1.
        std::fs::write(Path::new(&wt1.worktree.path).join("base.txt"), "line1\nchanged\nadded\n")
            .unwrap();
        std::fs::write(Path::new(&wt1.worktree.path).join("new.txt"), "hello\nworld\n").unwrap();

        let targets = manager.sidebar_targets();
        let t1 = targets.iter().find(|t| t.worktree_path == wt1.worktree.path).unwrap();
        let t2 = targets.iter().find(|t| t.worktree_path == wt2.worktree.path).unwrap();

        assert!(t1.has_uncommitted_changes().unwrap());
        assert!(!t2.has_uncommitted_changes().unwrap());

        let stats = t1.diff_stats_from(&trunk.commit).unwrap();
        assert_eq!(stats.files_changed, 2);
        assert_eq!(stats.additions, 4); // 2 in base.txt + 2 in new.txt
        assert_eq!(stats.deletions, 1);

        let files = t1.changed_files_from(&trunk.commit).unwrap();
        assert_eq!(files, vec!["base.txt".to_owned(), "new.txt".to_owned()]);
    }
}

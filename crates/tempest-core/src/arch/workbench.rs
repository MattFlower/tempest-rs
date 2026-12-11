//! The jobs behind the app's Architecture view, one call each, run headless
//! on a background thread. They do what the `tempest arch` commands do, with
//! the same defaults: the shared parse cache, `~/tempest/arch-runs` for run
//! reports, and Tempest's worktree folder for Gardener worktrees.
use std::path::{Path, PathBuf};

use super::check::{self, CheckReport};
use super::config::{ARCHITECTURE, ArchitectureConfig, RatchetFile};
use super::gardener::{self, GardenOptions, GardenRunReport, GardenStage, Gardening};
use super::init::{self, InitOptions, InitReport};
use super::scan::ArchCandidate;
use crate::config::{AppConfig, PathResolver, Paths, RepoSettingsStore, home_dir};
use crate::pr::understanding::{AgentContext, ProcessRunner, ReviewAgentKind};

/// Where run reports and evidence go, as `tempest arch garden` puts them.
pub fn runs_dir() -> PathBuf {
    home_dir().join("tempest/arch-runs")
}

fn cache(paths: &Paths) -> PathBuf {
    paths.root().join("cache")
}

/// Whether `root` has a committed policy to check against.
pub fn configured(root: &Path) -> bool {
    root.join(ARCHITECTURE).is_file()
}

/// A configured repository's state: the check, the remaining recorded debt,
/// and its Gardener worktrees.
#[derive(Debug)]
pub struct Health {
    pub report: CheckReport,
    pub legacy_edges: usize,
    pub legacy_cycles: usize,
    pub max_open_worktrees: usize,
    /// The history window hotspot churn is counted over.
    pub hotspot_window_days: usize,
    pub gardening: Gardening,
}

pub fn health(root: &Path, paths: &Paths) -> Result<Health, String> {
    // The Gardener's cap and churn window are trunk's; a policy not yet on
    // trunk has only the local one.
    let config = gardener::trunk_policy(root).or_else(|_| ArchitectureConfig::load(root))?;
    let ratchet = RatchetFile::load(root)?;
    // Require a tight ratchet so `stale_ratchet` says whether tightening would
    // remove anything. The caller reads the violations for health.
    let report = check::check_workspace(root, Some(&cache(paths)), true)?;
    Ok(Health {
        report,
        legacy_edges: ratchet.allowed_legacy_edges.len(),
        legacy_cycles: ratchet.allowed_legacy_sccs.len(),
        max_open_worktrees: config.gardener.max_open_worktrees,
        hotspot_window_days: config.gardener.hotspot_window_days,
        gardening: gardener::gardening(root)?,
    })
}

/// A proposal, with the state of the policy files it was made against.
pub struct Proposed {
    pub report: InitReport,
    /// [`init::policy_state`] before proposing, for [`confirm`].
    pub state: String,
}

/// Propose a policy without writing anything. `refine` asks an installed
/// Claude or Codex to improve names, directions and remediation; failure
/// keeps the deterministic proposal, as `tempest arch init` does.
pub fn propose(root: &Path, paths: &Paths, refine: bool) -> Result<Proposed, String> {
    let state = init::policy_state(root)?;
    let options = InitOptions { dry_run: true, diagram: true, ..Default::default() };
    let config = AppConfig::load(paths);
    let resolver = PathResolver::default();
    let context = AgentContext {
        config: &config,
        resolver: &resolver,
        secrets: None,
        runner: &ProcessRunner,
    };
    let agent = refine
        .then(|| {
            ReviewAgentKind::available_agents(&config, &resolver)
                .into_iter()
                .find(|a| matches!(a, ReviewAgentKind::Claude | ReviewAgentKind::Codex))
        })
        .flatten();
    let report =
        init::initialize(root, Some(&cache(paths)), &options, agent.map(|a| (&context, a)))?;
    Ok(Proposed { report, state })
}

/// What an edited policy would freeze, and its diagram.
pub fn measure(
    root: &Path,
    paths: &Paths,
    architecture_toml: &str,
) -> Result<(RatchetFile, String), String> {
    init::measure(root, Some(&cache(paths)), architecture_toml)
}

/// Write the confirmed policy and freeze today's debt, unless the policy
/// files changed after the proposal (`state`, from [`propose`]) was made.
pub fn confirm(
    root: &Path,
    paths: &Paths,
    architecture_toml: &str,
    state: &str,
) -> Result<RatchetFile, String> {
    init::adopt(root, Some(&cache(paths)), architecture_toml, Some(state))
}

pub fn tighten(root: &Path, paths: &Paths) -> Result<RatchetFile, String> {
    check::tighten_ratchet(root, Some(&cache(paths)))
}

/// The ranked queue, scanned from trunk as the Gardener will scan it (even
/// when `root` is a feature worktree), so dismissing or running a candidate
/// acts on the code the row describes. None while trunk has no policy (one
/// written here is not committed and merged yet), so there is no queue.
pub fn candidates(root: &Path, paths: &Paths) -> Result<Option<Vec<ArchCandidate>>, String> {
    if !gardener::policy_at_trunk(root)? {
        return Ok(None);
    }
    gardener::queue(root, Some(&cache(paths))).map(Some)
}

pub fn dismiss_candidate(root: &Path, candidate: &ArchCandidate) -> Result<(), String> {
    gardener::dismiss_candidate(root, candidate)
}

fn primary(root: &Path) -> Result<PathBuf, String> {
    let list = super::git(root, &["worktree", "list", "--porcelain", "-z"])?;
    list.split('\0')
        .next()
        .and_then(|line| line.strip_prefix("worktree "))
        .map(PathBuf::from)
        .ok_or_else(|| "Could not locate primary checkout".into())
}

/// Run the Gardener over the top `max` candidates, or over `only` (its id
/// and content hash).
pub fn garden(
    root: &Path,
    paths: &Paths,
    only: Option<(&str, &str)>,
    max: usize,
    progress: &dyn Fn(GardenStage),
) -> Result<Vec<GardenRunReport>, String> {
    let config = AppConfig::load(paths);
    let resolver = PathResolver::default();
    let service = crate::secrets::env_var_service().map_err(|e| e.to_string())?;
    let keychain = crate::secrets::MacKeychain::new(service);
    let ctx = AgentContext {
        config: &config,
        resolver: &resolver,
        runner: &ProcessRunner,
        secrets: Some(&keychain),
    };
    let primary = primary(root)?;
    let primary = primary.to_string_lossy();
    let options = GardenOptions {
        runs_dir: runs_dir(),
        worktrees_dir: Path::new(&config.worktree_root).join(crate::worktree::repo_slug(&primary)),
        max_candidates: max,
        dry_run: false,
        html_out: None,
        prepare_cmd: Some(RepoSettingsStore::load(paths).get(&primary).prepare_script),
    };
    gardener::garden_with(root, &options, paths, &ctx, only, progress)
}

pub fn survivor(tree: &Path, paths: &Paths) -> Result<gardener::SurvivorDetails, String> {
    gardener::survivor_details(tree, &runs_dir(), Some(&cache(paths)))
}

/// Apply (commit and fast-forward the primary checkout) or dismiss a survivor.
pub fn finish(tree: &Path, paths: &Paths, apply: bool) -> Result<gardener::SurvivorResult, String> {
    gardener::finish_survivor(tree, None, paths, apply)
}

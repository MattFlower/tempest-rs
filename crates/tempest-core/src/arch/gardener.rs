//! Run one bounded structural change in a Git worktree and retain only reviewed survivors.
use super::{
    config::*,
    gates::{Baseline, Gate},
    review_page,
    scan::{self, ArchCandidate},
    triage::{self, Answer, Decision, TriagePlan},
};
use crate::{
    change_review::{self, Finding, Harm, ReviewRequest, Tier},
    config::{Paths, write_atomic},
    pr::understanding::{AgentContext, GuideRunMode, ReviewAgentKind, guide_agent_invocation},
    worktree_titles,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

pub use super::gates::evaluate_deterministic_gates;

/// Where a garden run is, for a caller that shows progress. Stages arrive in
/// order for each candidate; `Finished` carries the run's final status.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub enum GardenStage {
    Scanning,
    Triage { subject: String },
    Worktree { subject: String },
    Building { subject: String },
    Gates { subject: String },
    Review { subject: String },
    Finished { subject: String, status: String },
}

pub struct GardenOptions {
    pub runs_dir: PathBuf,
    pub worktrees_dir: PathBuf,
    pub max_candidates: usize,
    pub dry_run: bool,
    pub html_out: Option<PathBuf>,
    pub prepare_cmd: Option<String>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GardenRunReport {
    pub run_id: String,
    pub base: String,
    pub candidate: ArchCandidate,
    pub status: String,
    pub triage: Option<Answer>,
    pub steps: Vec<Vec<Gate>>,
    pub reviews: Vec<String>,
    #[serde(default)]
    pub narrow_fix_attempted: bool,
    pub asks: Vec<Finding>,
    pub worktree: Option<PathBuf>,
    pub review_page: Option<PathBuf>,
    pub detail: String,
}
fn write_report(dir: &Path, r: &GardenRunReport) -> Result<(), String> {
    write_atomic(&dir.join("run.json"), &serde_json::to_vec_pretty(r).map_err(|e| e.to_string())?)
        .map_err(|e| e.to_string())
}
fn builder(ctx: &AgentContext<'_>, tree: &Path, prompt: &str) -> Result<(), String> {
    let mut inv = guide_agent_invocation(
        ReviewAgentKind::Codex,
        ctx.config,
        ctx.resolver,
        ctx.secrets,
        prompt,
        GuideRunMode::SingleTurn,
    )?;
    inv.command.truncate(1);
    inv.command.extend(
        [
            "exec",
            "--ignore-user-config",
            "--ignore-rules",
            "-c",
            "approval_policy=\"never\"",
            "-c",
            "mcp_servers={}",
            "--sandbox",
            "workspace-write",
            "--ephemeral",
            "-c",
            "model_reasoning_effort=\"high\"",
            "-c",
            "sandbox_workspace_write.writable_roots=[]",
            "-c",
            "sandbox_workspace_write.exclude_tmpdir_env_var=true",
            "-c",
            "sandbox_workspace_write.exclude_slash_tmp=true",
            "-c",
            "sandbox_workspace_write.network_access=false",
            "-",
        ]
        .map(str::to_owned),
    );
    ctx.runner.run(&inv, tree, Duration::from_secs(1200)).map(|_| ())
}
fn review(
    ctx: &AgentContext<'_>,
    paths: &Paths,
    tree: &Path,
    r: &mut GardenRunReport,
    request: &str,
) -> Result<Vec<Finding>, String> {
    let binary = |name: &str, configured: Option<&str>| -> Result<PathBuf, String> {
        ctx.resolver
            .resolve(name, configured)
            .map_err(|e| e.to_string())?
            .canonicalize()
            .map_err(|e| e.to_string())
    };
    if binary("claude", ctx.config.claude_path.as_deref())?
        == binary("codex", ctx.config.codex_path.as_deref())?
    {
        return Err("Gate 5 requires distinct Claude and Codex reviewer executables".into());
    }
    let reviewed_tree = super::git(tree, &["write-tree"])?;
    let report = change_review::run_review(
        ctx,
        paths,
        tree,
        &ReviewRequest {
            base: Some(&r.base),
            request: Some(request),
            reviewers: vec![ReviewAgentKind::Claude, ReviewAgentKind::Codex],
            invoked_by: Some("gardener"),
            full: true,
            ..Default::default()
        },
    )?;
    super::git(tree, &["add", "-A", "--", "."])?;
    if reviewed_tree != super::git(tree, &["write-tree"])?
        || super::git(tree, &["rev-parse", "HEAD"])?.trim() != r.base
    {
        return Err("Source changed during read-only review".into());
    }
    r.reviews.push(report.id);
    let vendors: BTreeSet<_> =
        report.reviewers.iter().filter(|a| a.error.is_none()).map(|a| a.agent.as_str()).collect();
    if vendors != BTreeSet::from(["Claude", "Codex"]) {
        return Err("Gate 5 requires successful independent reviews by Claude and Codex".into());
    }
    Ok(report.findings)
}
fn checked(
    tree: &Path,
    base: &Baseline,
    r: &mut GardenRunReport,
    cache: &Path,
) -> Result<(), String> {
    let gates = evaluate_deterministic_gates(tree, base, &r.candidate, Some(cache))?;
    let failure =
        gates.iter().find(|g| !g.passed).map(|g| format!("Gate {}: {}", g.number, g.detail));
    r.steps.push(gates);
    failure.map_or(Ok(()), Err)
}
struct Run<'a> {
    options: &'a GardenOptions,
    paths: &'a Paths,
    ctx: &'a AgentContext<'a>,
    tree: &'a Path,
    dir: &'a Path,
    cache: &'a Path,
    progress: &'a dyn Fn(GardenStage),
}
impl Run<'_> {
    fn stage(&self, r: &GardenRunReport, make: fn(String) -> GardenStage) {
        (self.progress)(make(r.candidate.subject.clone()));
    }
    fn execute(&self, r: &mut GardenRunReport, plan: &TriagePlan) -> Result<(), String> {
        let tree = self.tree;
        let base = Baseline::capture(tree, Some(self.cache))?;
        if base.head != r.base {
            return Err("Worktree HEAD differs from the pinned base".into());
        }
        let hashes: Vec<_> = r
            .candidate
            .files
            .iter()
            .map(|f| {
                base.graph
                    .files
                    .get(f)
                    .map(|s| (f, &s.hash))
                    .ok_or("Candidate absent at pinned HEAD")
            })
            .collect::<Result<_, _>>()?;
        if super::digest(&serde_json::to_vec(&hashes).map_err(|e| e.to_string())?)
            != r.candidate.files_hash
        {
            return Err("Candidate contents differ from pinned HEAD".into());
        }
        if let Some(cmd) = self.options.prepare_cmd.as_ref().filter(|s| !s.trim().is_empty()) {
            prepare(tree, cmd, self.ctx.resolver.search_path(), Duration::from_secs(1800))?;
        }
        let packet = serde_json::json!({"candidate":r.candidate,"plan":plan,"policy":base.config});
        let prompt = format!(
            "Make the prescribed behavior-preserving structural change in this isolated worktree. Use the reference_checklist and the module remediation verbatim as your constraints. Use tempest arch move for mechanical imports and tempest arch check to inspect the result. Preserve error handling, edge cases, privacy and wire contracts. Do not add compatibility shims, weaken or skip assertions, edit architecture policy/ratchet, commit, or change unrelated code.\n{packet}"
        );
        self.stage(r, |subject| GardenStage::Building { subject });
        builder(self.ctx, tree, &prompt)?;
        self.stage(r, |subject| GardenStage::Gates { subject });
        if let Err(error) = checked(tree, &base, r, self.cache) {
            self.stage(r, |subject| GardenStage::Building { subject });
            builder(
                self.ctx,
                tree,
                &format!("Correct only this deterministic gate failure. {error}\n{prompt}"),
            )?;
            self.stage(r, |subject| GardenStage::Gates { subject });
            checked(tree, &base, r, self.cache)?;
        }
        let request = format!(
            "Pure behavior-preserving structural refactoring: {}. Must preserve all existing runtime behavior, edge cases, error handling, and privacy/redaction guarantees, and must not introduce gratuitous wrapper layers or touch unrelated code.",
            r.candidate.evidence
        );
        self.stage(r, |subject| GardenStage::Review { subject });
        let mut findings = review(self.ctx, self.paths, tree, r, &request)?;
        let fixes: Vec<_> = findings.iter().filter(|f| f.tier == Tier::Fix).collect();
        if !fixes.is_empty() {
            r.narrow_fix_attempted = true;
            self.stage(r, |subject| GardenStage::Building { subject });
            let asked: Vec<_> = findings.iter().filter(|f| f.tier == Tier::Ask).collect();
            builder(
                self.ctx,
                tree,
                &format!(
                    "Fix every finding under Fix, and only what the finding describes. Do not widen the change to code around it. Change nothing for Ask first. Keep the structural target and do not edit the ratchet or tests.\n{}",
                    serde_json::json!({"Fix":fixes,"Ask first":asked})
                ),
            )?;
            self.stage(r, |subject| GardenStage::Gates { subject });
            checked(tree, &base, r, self.cache)?;
            self.stage(r, |subject| GardenStage::Review { subject });
            findings = review(self.ctx, self.paths, tree, r, &request)?;
        }
        r.asks = findings.iter().filter(|f| f.tier == Tier::Ask).cloned().collect();
        let accepted = !findings.iter().any(|f| {
            f.tier == Tier::Fix
                || (f.tier == Tier::Ask
                    && f.check.as_ref().is_some_and(|v| v.harm == Harm::Serious))
        });
        let gate = Gate::result(
            5,
            if accepted {
                Ok("Cross-vendor review accepted".into())
            } else {
                Err("Fix or serious Ask first remains".into())
            },
        );
        r.steps.last_mut().unwrap().push(gate);
        if !accepted {
            return Err("Gate 5: unresolved Fix or serious Ask first".into());
        }
        let final_tree = super::graph::Graph::build(tree, Some(self.cache))?;
        let tightened = super::check::tighten_ratchet(tree, Some(self.cache))?;
        super::git(tree, &["add", "--", RATCHET])?;
        let delta = ratchet_delta(&base.ratchet, &tightened);
        let changes = review_page::classify(tree, &r.base, &base.graph, &final_tree)?;
        let html = review_page::build_review_page_html(
            &plan.title,
            &r.candidate,
            &delta,
            r.steps.last().unwrap(),
            &r.asks,
            &changes,
            tree,
        );
        let page = self.dir.join("review.html");
        write_atomic(&page, html.as_bytes()).map_err(|e| e.to_string())?;
        if let Some(out) = &self.options.html_out {
            write_atomic(out, html.as_bytes()).map_err(|e| e.to_string())?;
        }
        let receipt = Survivor {
            branch: super::git(tree, &["symbolic-ref", "--short", "HEAD"])?.trim().into(),
            tree: super::git(tree, &["write-tree"])?.trim().into(),
            base: r.base.clone(),
            candidate: r.candidate.clone(),
            title: plan.title.clone(),
            commit: None,
            report: Some(self.dir.join("run.json")),
        };
        receipt.save(tree)?;
        worktree_titles::set(
            self.paths,
            &tree.to_string_lossy(),
            Some(&plan.title),
            worktree_titles::TitleSource::Agent,
        )
        .map_err(|e| e.to_string())?;
        r.review_page = Some(page);
        r.worktree = Some(tree.into());
        r.status = "survived".into();
        r.detail = delta;
        Ok(())
    }
}

fn prepare(tree: &Path, cmd: &str, search_path: &str, timeout: Duration) -> Result<(), String> {
    let env = shell_env(search_path);
    let result = crate::process::run_with_timeout(
        &["sh".into(), "-c".into(), cmd.into()],
        Some(&env),
        Some(tree),
        None,
        timeout,
    )
    .ok_or("Could not start worktree prepare")?;
    if result.timed_out {
        return Err("Worktree prepare timed out".into());
    }
    if result.exit_code != Some(0) {
        // Saved in the run report and shown in the app, as gate output is.
        // Redact the raw streams before prepending the summary prefix so
        // column-0 detectors (env dumps, YAML fields, CLI credential traces)
        // still see each stream's lines.
        let output = redact_verification(&join_streams(&result.stderr, &result.stdout));
        return Err(format!("Worktree prepare failed ({:?}): {}", result.exit_code, output.trim()));
    }
    Ok(())
}

const NAMESPACE: &str = "tempest-gardener/";
// The kernel releases the worktree-admin lock when its process exits, even
// after SIGKILL. Hold the common lock while inspecting or reserving a slot.
fn admin_dir(tree: &Path) -> Result<PathBuf, String> {
    Ok(PathBuf::from(super::git(tree, &["rev-parse", "--absolute-git-dir"])?.trim()))
}

fn prune_abandoned(root: &Path, paths: &Paths) -> Result<(), String> {
    let list = super::git(root, &["worktree", "list", "--porcelain", "-z"])?;
    for entry in list.split("\0\0") {
        let Some(path) = entry.split('\0').find_map(|s| s.strip_prefix("worktree ")) else {
            continue;
        };
        let Some(branch) = entry.split('\0').find_map(|s| s.strip_prefix("branch refs/heads/"))
        else {
            continue;
        };
        let Some(parts) = branch.strip_prefix(NAMESPACE) else { continue };
        let mut parts = parts.splitn(3, '-');
        let (Some(base), Some(candidate), Some(id)) = (parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        if base.len() != 12
            || candidate.len() != 16
            || !base.bytes().chain(candidate.bytes()).all(|b| b.is_ascii_hexdigit())
            || uuid::Uuid::parse_str(id).is_err()
        {
            continue;
        }
        let tree = Path::new(path);
        if tree.file_name() != Some(std::ffi::OsStr::new(&format!("arch-{id}"))) {
            continue;
        }
        let Some(head) = entry.split('\0').find_map(|s| s.strip_prefix("HEAD ")) else { continue };
        if entry.split('\0').any(|s| s.starts_with("locked")) {
            continue;
        }
        let _lease = if tree.exists() {
            let dir = admin_dir(tree)?;
            let lease = fs::File::open(&dir).map_err(|e| e.to_string())?;
            match lease.try_lock() {
                Ok(()) => (),
                Err(fs::TryLockError::WouldBlock) => continue,
                Err(e) => return Err(e.to_string()),
            }
            if dir.join("tempest-gardener-survivor.json").try_exists().map_err(|e| e.to_string())? {
                continue;
            }
            Some(lease)
        } else {
            None
        };
        super::git(root, &["worktree", "remove", "--force", path])?;
        if head.starts_with(base) {
            super::git(root, &["update-ref", "-d", &format!("refs/heads/{branch}"), head])?;
        }
        worktree_titles::remove(paths, path).map_err(|e| e.to_string())?;
    }
    Ok(())
}
fn open_slots(root: &Path, prefix: &str, cap: usize) -> Result<bool, String> {
    let list = super::git(root, &["worktree", "list", "--porcelain", "-z"])?;
    let branches: Vec<_> = list
        .split('\0')
        .filter_map(|s| s.strip_prefix("branch refs/heads/"))
        .filter(|b| b.starts_with(NAMESPACE))
        .collect();
    Ok(branches.len() < cap && !branches.iter().any(|b| b.starts_with(prefix)))
}
fn primary(tree: &Path) -> Result<PathBuf, String> {
    let list = super::git(tree, &["worktree", "list", "--porcelain", "-z"])?;
    list.split('\0')
        .next()
        .and_then(|line| line.strip_prefix("worktree "))
        .map(PathBuf::from)
        .ok_or("Could not locate primary checkout".into())
}
fn trunk(root: &Path) -> Result<String, String> {
    for reference in ["refs/remotes/origin/HEAD", "refs/heads/main", "refs/heads/master", "HEAD"] {
        if let Ok(sha) =
            super::git(root, &["rev-parse", "--verify", &format!("{reference}^{{commit}}")])
        {
            return Ok(sha.trim().into());
        }
    }
    Err("Repository has no trunk commit".into())
}

/// Why the Gardener cannot start when trunk has no policy: a policy written
/// here is not committed and merged yet.
pub const NO_POLICY_AT_TRUNK: &str = "Trunk has no .tempest/architecture.toml yet. \
     Commit .tempest/ and merge it to trunk so the Gardener can work from it. \
     If it is already merged, run git fetch.";

/// Whether a checkout has a policy, looked for as the policy is read.
fn has_policy(tree: &Path) -> bool {
    tree.join(super::config::ARCHITECTURE).is_file()
}
struct Snapshot<'a> {
    repo: &'a Path,
    temp: tempfile::TempDir,
}
impl<'a> Snapshot<'a> {
    fn new(repo: &'a Path, rev: &str) -> Result<Self, String> {
        let temp = tempfile::tempdir().map_err(|e| e.to_string())?;
        super::git(
            repo,
            &[
                "worktree",
                "add",
                "--quiet",
                "--detach",
                temp.path().to_str().ok_or("Invalid snapshot path")?,
                rev,
            ],
        )?;
        Ok(Self { repo, temp })
    }
}
impl Drop for Snapshot<'_> {
    fn drop(&mut self) {
        let _ = super::git(
            self.repo,
            &["worktree", "remove", "--force", self.temp.path().to_str().unwrap()],
        );
    }
}

/// How a survivor changed the recorded debt, as its review page says it.
pub fn ratchet_delta(before: &RatchetFile, after: &RatchetFile) -> String {
    format!(
        "Legacy edges {} → {}. Recorded cycles {} → {}.",
        before.allowed_legacy_edges.len(),
        after.allowed_legacy_edges.len(),
        before.allowed_legacy_sccs.len(),
        after.allowed_legacy_sccs.len()
    )
}

/// Dry runs rank a clean trunk snapshot without invoking agents or reserving a gardening slot.
pub fn garden(
    root: &Path,
    options: &GardenOptions,
    paths: &Paths,
    ctx: &AgentContext<'_>,
) -> Result<Vec<GardenRunReport>, String> {
    garden_with(root, options, paths, ctx, None, &|_| {})
}

/// [`garden`], limited to the candidate `only` names (its id and content
/// hash, when given), reporting each stage to `progress` as it starts. A
/// candidate whose files changed at trunk since it was chosen is not run.
pub fn garden_with(
    root: &Path,
    options: &GardenOptions,
    paths: &Paths,
    ctx: &AgentContext<'_>,
    only: Option<(&str, &str)>,
    progress: &dyn Fn(GardenStage),
) -> Result<Vec<GardenRunReport>, String> {
    progress(GardenStage::Scanning);
    let root = root.canonicalize().map_err(|e| e.to_string())?;
    let base = trunk(&root)?;
    let root = primary(&root)?;
    let snapshot = Snapshot::new(&root, &base)?;
    let source = snapshot.temp.path();
    if !has_policy(source) {
        return Err(NO_POLICY_AT_TRUNK.into());
    }
    let common = PathBuf::from(
        super::git(&root, &["rev-parse", "--path-format=absolute", "--git-common-dir"])?.trim(),
    );
    if !options.dry_run {
        let _lock = super::lock_workspace(&common)?;
        prune_abandoned(&root, paths)?;
    }
    let config = ArchitectureConfig::load(source)?;
    let cache = paths.root().join("cache");
    let mut reports = Vec::new();
    let mut changed = false;
    for candidate in
        scan::scan_with_cooldowns(source, Some(&cache), None, false, &CooldownFile::load(&root)?)?
    {
        if reports.len() >= options.max_candidates {
            break;
        }
        if let Some((id, files_hash)) = only {
            if id != candidate.candidate_id {
                continue;
            }
            if files_hash != candidate.files_hash {
                changed = true;
                continue;
            }
        }
        let prefix = format!("{NAMESPACE}{}-{}-", &base[..12], &candidate.candidate_id[..16]);
        if !options.dry_run && !open_slots(&root, &prefix, config.gardener.max_open_worktrees)? {
            continue;
        }

        let run_id = uuid::Uuid::new_v4().to_string();
        let branch = format!("{prefix}{run_id}");
        let dir = options.runs_dir.join(&run_id);
        let mut r = GardenRunReport {
            run_id,
            base: base.clone(),
            candidate,
            status: "preview".into(),
            triage: None,
            steps: vec![],
            reviews: vec![],
            narrow_fix_attempted: false,
            asks: vec![],
            worktree: None,
            review_page: None,
            detail: String::new(),
        };
        if options.dry_run {
            reports.push(r);
            continue;
        }
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let tree = options.worktrees_dir.join(format!("arch-{}", r.run_id));
        let mut process = || -> Result<(), String> {
            // Count and reserve under the common Git directory lock, shared by
            // all linked worktrees. Recheck after the slow read-only triage.
            let available = || open_slots(&root, &prefix, config.gardener.max_open_worktrees);
            if !available()? {
                r.status = "capacity".into();
                return Ok(());
            }
            progress(GardenStage::Triage { subject: r.candidate.subject.clone() });
            let (answer, decision) = match triage::triage(source, &root, &r.candidate, &config, ctx)
            {
                Ok(result) => result,
                Err(error) => {
                    r.status = "triage_invalid".into();
                    r.detail = redact_verification(&error);
                    triage::remember(
                        &root,
                        &r.candidate,
                        &base,
                        CooldownStatus::Failed,
                        &Default::default(),
                    )?;
                    return Ok(());
                }
            };
            r.triage = Some(answer.redacted());
            let plan = match decision {
                Decision::Proceed(plan) => plan,
                _ => {
                    r.detail = match &decision {
                        Decision::SkipIntentional => redact_verification(
                            &r.triage.as_ref().unwrap().written_intent.citation.verbatim_quote,
                        ),
                        Decision::Drop => {
                            let answer = r.triage.as_ref().unwrap();
                            if answer.coincidental {
                                "Coincidental co-change".into()
                            } else if !answer.contract_symbol_or_reason.trim().is_empty() {
                                redact_verification(&answer.contract_symbol_or_reason)
                            } else {
                                "No behavior-preserving move proposed".into()
                            }
                        }
                        Decision::DeferredContractOrSize => {
                            let answer = r.triage.as_ref().unwrap();
                            if answer.public_or_wire_contract_touched {
                                redact_verification(&answer.contract_symbol_or_reason)
                            } else {
                                format!(
                                    "Plan exceeds the {}-file limit",
                                    config.gardener.max_non_mechanical_files
                                )
                            }
                        }
                        Decision::Proceed(_) => unreachable!(),
                    };
                    r.status = format!("{decision:?}");
                    return Ok(());
                }
            };
            let _lease = {
                let _lock = super::lock_workspace(&common)?;
                if !available()? {
                    r.status = "capacity".into();
                    return Ok(());
                }
                let known = CooldownFile::load(&root)?;
                if known.get(&r.candidate.candidate_id, &base).is_some()
                    || known.get(&r.candidate.candidate_id, &r.candidate.files_hash).is_some()
                {
                    r.status = "cooldown".into();
                    return Ok(());
                }
                progress(GardenStage::Worktree { subject: r.candidate.subject.clone() });
                fs::create_dir_all(&options.worktrees_dir).map_err(|e| e.to_string())?;
                super::git(
                    &root,
                    &[
                        "worktree",
                        "add",
                        "--quiet",
                        "-b",
                        &branch,
                        tree.to_str().ok_or("Non-UTF-8 worktree path")?,
                        &base,
                    ],
                )?;
                super::lock_workspace(&admin_dir(&tree)?)?
            };
            let run = Run { options, paths, ctx, tree: &tree, dir: &dir, cache: &cache, progress };
            let outcome = run.execute(&mut r, &plan);
            let evidence = super::git(&tree, &["add", "-A", "--", "."])
                .and_then(|_| {
                    super::git(
                        &tree,
                        &[
                            "diff",
                            "--binary",
                            "--no-renames",
                            "--no-ext-diff",
                            "--no-textconv",
                            &base,
                            "--",
                        ],
                    )
                })
                .and_then(|patch| {
                    write_atomic(&dir.join("change.diff"), patch.as_bytes())
                        .map_err(|e| e.to_string())
                });
            if let Err(reason) = outcome.and(evidence) {
                r.status = "discarded".into();
                r.detail = redact_verification(&reason);
                let _lock = super::lock_workspace(&common)?;
                let result = triage::remember(
                    &root,
                    &r.candidate,
                    &base,
                    CooldownStatus::Failed,
                    &triage::Citation::default(),
                );
                let reference = format!("refs/heads/{branch}");
                // Delete only the branch reserved for this run. The CAS also
                // handles an errant builder commit without deleting a racing update.
                let owned_tip = super::git(&tree, &["symbolic-ref", "-q", "HEAD"])
                    .ok()
                    .filter(|r| r.trim() == reference)
                    .map(|_| super::git(&root, &["rev-parse", "--verify", &reference]))
                    .transpose()?;
                super::git(&root, &["worktree", "remove", "--force", tree.to_str().unwrap()])?;
                if let Some(tip) = owned_tip {
                    super::git(&root, &["update-ref", "-d", &reference, tip.trim()])?;
                }
                if r.worktree.take().is_some() {
                    worktree_titles::remove(paths, &tree.to_string_lossy())
                        .map_err(|e| e.to_string())?;
                    r.review_page = None;
                }
                result?;
            }
            Ok(())
        };
        if let Err(error) = process() {
            r.detail = redact_verification(format!("{} {error}", r.detail).trim());
            r.status = "error".into();
            triage::remember(
                &root,
                &r.candidate,
                &base,
                CooldownStatus::Failed,
                &Default::default(),
            )?;
        }
        write_report(&dir, &r)?;
        progress(GardenStage::Finished {
            subject: r.candidate.subject.clone(),
            status: r.status.clone(),
        });
        reports.push(r);
    }
    if changed && reports.is_empty() {
        return Err("Its files changed at trunk since the queue was scanned. \
                    Re-scan to see the candidate as it is now."
            .into());
    }
    Ok(reports)
}

/// Stored in the linked worktree's Git administrative directory. It never
/// enters a patch, and identifies the exact tree accepted by all five gates.
#[derive(Serialize, Deserialize)]
struct Survivor {
    branch: String,
    tree: String,
    base: String,
    candidate: ArchCandidate,
    title: String,
    commit: Option<String>,
    /// The run's `run.json`, wherever `--runs-dir` put it. Older receipts
    /// lack it, and their report is looked for in the default directory.
    #[serde(default)]
    report: Option<PathBuf>,
}
impl Survivor {
    fn file(tree: &Path) -> Result<PathBuf, String> {
        Ok(PathBuf::from(super::git(tree, &["rev-parse", "--absolute-git-dir"])?.trim())
            .join("tempest-gardener-survivor.json"))
    }
    /// Whether `tree` still holds exactly what the gates and reviewers passed:
    /// the same branch, base and tree, with nothing unstaged or untracked.
    fn unchanged(&self, tree: &Path) -> Result<bool, String> {
        let branch = super::git(tree, &["symbolic-ref", "--short", "HEAD"])?;
        Ok(self.branch.starts_with(NAMESPACE)
            && branch.trim() == self.branch
            && super::git(tree, &["rev-parse", "HEAD"])?.trim() == self.base
            && super::git(tree, &["write-tree"])?.trim() == self.tree
            && super::git(tree, &["diff", "--name-only"])?.is_empty()
            && super::git(tree, &["ls-files", "--others", "--exclude-standard"])?.is_empty())
    }
    fn save(&self, tree: &Path) -> Result<(), String> {
        write_atomic(&Self::file(tree)?, &serde_json::to_vec(self).map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())
    }
}

#[derive(Serialize)]
pub struct SurvivorResult {
    pub worktree: PathBuf,
    pub status: &'static str,
    pub commit: Option<String>,
}

pub fn finish_survivor(
    tree: &Path,
    destination: Option<&Path>,
    paths: &Paths,
    apply: bool,
) -> Result<SurvivorResult, String> {
    let tree = tree.canonicalize().map_err(|e| e.to_string())?;
    let root = primary(&tree)?;
    if tree == root
        || Path::new(super::git(&tree, &["rev-parse", "--show-toplevel"])?.trim()) != tree
    {
        return Err("Expected the root of a linked Gardener worktree".into());
    }
    let common = super::git(&root, &["rev-parse", "--path-format=absolute", "--git-common-dir"])?;
    let _lock = super::lock_workspace(Path::new(common.trim()))?;
    let mut receipt: Survivor = serde_json::from_slice(
        &fs::read(Survivor::file(&tree)?)
            .map_err(|_| "Worktree has no Gardener survivor receipt")?,
    )
    .map_err(|e| e.to_string())?;
    if !receipt.unchanged(&tree)? {
        return Err("The survivor has changed since review".into());
    }
    let dest = destination.unwrap_or(&root);
    if primary(dest)? != root {
        return Err("Destination belongs to a different repository".into());
    }
    if apply {
        let head = super::git(dest, &["rev-parse", "HEAD"])?;
        if head.trim() != receipt.base && receipt.commit.as_deref() != Some(head.trim()) {
            return Err("The destination has advanced since review".into());
        }
        let dest_ref = super::git(dest, &["symbolic-ref", "--short", "HEAD"])?;
        if dest_ref.trim().starts_with(NAMESPACE) {
            return Err("Choose a destination outside the Gardener worktrees".into());
        }
        if receipt.commit.is_none() {
            let commit = super::git(
                &tree,
                &["commit-tree", &receipt.tree, "-p", &receipt.base, "-m", &receipt.title],
            )?;
            receipt.commit = Some(commit.trim().into());
            receipt.save(&tree)?;
        }
        super::git(
            dest,
            &["merge", "--ff-only", "--no-overwrite-ignore", receipt.commit.as_deref().unwrap()],
        )?;
    } else {
        triage::remember(
            &root,
            &receipt.candidate,
            &receipt.candidate.files_hash,
            CooldownStatus::Dismissed,
            &Default::default(),
        )?;
    }
    super::git(
        &root,
        &["worktree", "remove", "--force", tree.to_str().ok_or("Invalid worktree path")?],
    )?;
    super::git(
        &root,
        &["update-ref", "-d", &format!("refs/heads/{}", receipt.branch), &receipt.base],
    )?;
    worktree_titles::remove(paths, &tree.to_string_lossy()).map_err(|e| e.to_string())?;
    Ok(SurvivorResult {
        worktree: tree,
        status: if apply { "applied" } else { "dismissed" },
        commit: receipt.commit,
    })
}

/// Whether `path` names a Gardener worktree (`arch-<run id>`), surviving or
/// still being worked on. Reads nothing from disk.
pub fn is_gardener_worktree(path: &str) -> bool {
    Path::new(path.trim_end_matches('/'))
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.strip_prefix("arch-"))
        .is_some_and(|id| uuid::Uuid::parse_str(id).is_ok())
}

/// A Gardener worktree that passed all five gates and waits for its owner.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SurvivorSummary {
    pub worktree: PathBuf,
    pub title: String,
    pub signal: scan::Signal,
    pub subject: String,
}

/// The repository's Gardener worktrees: how many are open (survivors and runs
/// in progress, counted against `max_open_worktrees`) and which survived.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Gardening {
    pub open: usize,
    pub survivors: Vec<SurvivorSummary>,
}

pub fn gardening(root: &Path) -> Result<Gardening, String> {
    let list = super::git(root, &["worktree", "list", "--porcelain", "-z"])?;
    let mut result = Gardening::default();
    for entry in list.split("\0\0") {
        let Some(path) = entry.split('\0').find_map(|s| s.strip_prefix("worktree ")) else {
            continue;
        };
        if !entry
            .split('\0')
            .filter_map(|s| s.strip_prefix("branch refs/heads/"))
            .any(|b| b.starts_with(NAMESPACE))
        {
            continue;
        }
        result.open += 1;
        let tree = Path::new(path);
        let Some(receipt) = Survivor::file(tree)
            .ok()
            .and_then(|file| fs::read(file).ok())
            .and_then(|bytes| serde_json::from_slice::<Survivor>(&bytes).ok())
        else {
            continue;
        };
        result.survivors.push(SurvivorSummary {
            worktree: tree.into(),
            title: receipt.title,
            signal: receipt.candidate.signal_kind,
            subject: receipt.candidate.subject,
        });
    }
    Ok(result)
}

/// Everything the two-minute review of a survivor shows.
#[derive(Clone, Debug)]
pub struct SurvivorDetails {
    pub worktree: PathBuf,
    pub title: String,
    pub base: String,
    pub candidate: ArchCandidate,
    /// The run's saved report, when its run directory is still there.
    pub report: Option<GardenRunReport>,
    /// The worktree no longer holds the tree the gates and reviewers passed,
    /// so `changes` shows edits they never saw and Apply would be refused.
    pub edited: bool,
    pub ratchet_delta: String,
    pub changes: review_page::ReviewDiff,
}

impl SurvivorDetails {
    /// The gates of the attempt that survived.
    pub fn gates(&self) -> &[Gate] {
        self.report.as_ref().and_then(|r| r.steps.last()).map(Vec::as_slice).unwrap_or_default()
    }
    /// Limited and unrated Ask first notes that travel with the result.
    pub fn asks(&self) -> &[Finding] {
        self.report.as_ref().map(|r| r.asks.as_slice()).unwrap_or_default()
    }
}

/// Read a survivor's receipt and saved run, and classify its change again
/// against a clean checkout of the reviewed base: semantic edits apart from
/// hash-verified moves and path-only import updates.
pub fn survivor_details(
    tree: &Path,
    runs_dir: &Path,
    cache: Option<&Path>,
) -> Result<SurvivorDetails, String> {
    let tree = tree.canonicalize().map_err(|e| e.to_string())?;
    let receipt: Survivor = serde_json::from_slice(
        &fs::read(Survivor::file(&tree)?)
            .map_err(|_| "Worktree has no Gardener survivor receipt")?,
    )
    .map_err(|e| e.to_string())?;
    let report = receipt
        .report
        .clone()
        .or_else(|| {
            tree.file_name()
                .and_then(|n| n.to_str())
                .and_then(|n| n.strip_prefix("arch-"))
                .filter(|id| uuid::Uuid::parse_str(id).is_ok())
                .map(|id| runs_dir.join(id).join("run.json"))
        })
        .and_then(|file| fs::read(file).ok())
        .and_then(|bytes| serde_json::from_slice::<GardenRunReport>(&bytes).ok())
        // Only this run's own report speaks for it.
        .filter(|r| {
            tree.file_name().and_then(|n| n.to_str()) == Some(&format!("arch-{}", r.run_id))
                && r.base == receipt.base
                && r.candidate.candidate_id == receipt.candidate.candidate_id
        });
    let edited = !receipt.unchanged(&tree)?;
    let before = super::git(&tree, &["show", &format!("{}:{RATCHET}", receipt.base)])
        .ok()
        .and_then(|text| serde_json::from_str::<RatchetFile>(&text).ok())
        .unwrap_or_default();
    let after = RatchetFile::load(&tree)?;
    // The base's sources as blobs, without adding a worktree to the repository.
    let snapshot = super::check::base_tree(&tree, &receipt.base)?;
    let old = super::graph::Graph::build(snapshot.path(), cache)?;
    let new = super::graph::Graph::build(&tree, cache)?;
    let changes = review_page::classify(&tree, &receipt.base, &old, &new)?;
    Ok(SurvivorDetails {
        worktree: tree,
        title: receipt.title,
        base: receipt.base,
        candidate: receipt.candidate,
        report,
        edited,
        ratchet_delta: ratchet_delta(&before, &after),
        changes,
    })
}

/// The policy at trunk, which the Gardener works from (its cap and churn
/// window included), even when `root` is a feature worktree with its own.
pub fn trunk_policy(root: &Path) -> Result<ArchitectureConfig, String> {
    let root = root.canonicalize().map_err(|e| e.to_string())?;
    let base = trunk(&root)?;
    let text = super::git(&root, &["show", &format!("{base}:{}", super::config::ARCHITECTURE)])?;
    ArchitectureConfig::parse(&text)
}

/// The ranked queue as the Gardener will see it: scanned from a clean
/// checkout of trunk with the primary checkout's cooldowns, so a candidate's
/// identity and content hash are the ones a run and a dismissal use.
pub fn queue(root: &Path, cache: Option<&Path>) -> Result<Vec<ArchCandidate>, String> {
    queue_at_trunk(root, cache)?.ok_or_else(|| NO_POLICY_AT_TRUNK.into())
}

/// [`queue`], or None when trunk has no policy to scan with.
pub fn queue_at_trunk(
    root: &Path,
    cache: Option<&Path>,
) -> Result<Option<Vec<ArchCandidate>>, String> {
    let root = root.canonicalize().map_err(|e| e.to_string())?;
    let base = trunk(&root)?;
    let root = primary(&root)?;
    let snapshot = Snapshot::new(&root, &base)?;
    if !has_policy(snapshot.temp.path()) {
        return Ok(None);
    }
    scan::scan_with_cooldowns(snapshot.temp.path(), cache, None, false, &CooldownFile::load(&root)?)
        .map(Some)
}

/// Keep a candidate out of the queue: record it as dismissed in the primary
/// checkout's cooldown, keyed by its content, as `tempest arch dismiss` does.
pub fn dismiss_candidate(root: &Path, candidate: &ArchCandidate) -> Result<(), String> {
    let root = primary(&root.canonicalize().map_err(|e| e.to_string())?)?;
    triage::remember(
        &root,
        candidate,
        &candidate.files_hash,
        CooldownStatus::Dismissed,
        &Default::default(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn gardener_worktrees_are_named_after_their_run() {
        assert!(is_gardener_worktree("/w/repo/arch-6f1e0c1a-8d2b-4c39-9a57-2f0d7b0f3e11"));
        assert!(is_gardener_worktree("/w/repo/arch-6f1e0c1a-8d2b-4c39-9a57-2f0d7b0f3e11/"));
        assert!(!is_gardener_worktree("/w/repo/arch-refactor"));
        assert!(!is_gardener_worktree("/w/repo/feature"));
    }

    #[test]
    fn a_failed_prepare_does_not_repeat_credentials() {
        let t = tempfile::tempdir().unwrap();
        let cmd = concat!(
            "echo 'DATABASE_PASSWORD=correct horse' >&2; ",
            "echo api_token=private-one >&2; ",
            "echo 'https://example.com/file?X-Amz-Signature=abcdef123456' >&2; ",
            "echo 'https://user:secret-pass@host/repo.git' >&2; ",
            "echo '+ PASSWORD=demo-pass-99' >&2; ",
            "echo 'curl -u alice:s3cret-curl https://api.example/v1'; ",
            "echo 'Bearer private-two'; ",
            "echo '{\"url\":\"https:\\/\\/build:json-pw@forge.test\\/file?sig=json-sig\"}'; ",
            "printf 'auth failed for demo-\\033[31mpass-99\\033[0m\\n'; ",
            "echo kept; exit 1"
        );
        let err = prepare(t.path(), cmd, "", Duration::from_secs(10)).unwrap_err();
        for leaked in [
            "correct",
            "horse",
            "private-one",
            "abcdef123456",
            "secret-pass",
            "demo-pass-99",
            "s3cret-curl",
            "private-two",
            "json-pw",
            "json-sig",
        ] {
            assert!(!err.contains(leaked), "leaked {leaked:?} in: {err}");
        }
        assert!(err.contains("https://example.com/file?…"), "{err}");
        assert!(err.contains("https://…@host/repo.git"), "{err}");
        assert!(err.contains("https://…@forge.test/file?…"), "{err}");
        assert!(err.contains("api_token=…"), "{err}");
        assert!(err.contains("Bearer …"), "{err}");
        assert!(err.contains("kept"), "{err}");

        // An unterminated progress message on one stream keeps the other
        // stream's column-0 credential fields intact for redaction.
        let split_progress = prepare(
            t.path(),
            "printf 'loading ' >&2; printf 'password: plum-cabin\\n'; exit 1",
            "",
            Duration::from_secs(10),
        )
        .unwrap_err();
        assert!(!split_progress.contains("plum-cabin"), "{split_progress}");
        assert!(split_progress.contains("password: …"), "{split_progress}");

        let reverse_progress = prepare(
            t.path(),
            "printf 'Loading...'; printf 'Authorization: Basic YWxpY2U6c2VjcmV0\\n' >&2; exit 1",
            "",
            Duration::from_secs(10),
        )
        .unwrap_err();
        assert!(!reverse_progress.contains("YWxpY2U6c2VjcmV0"), "{reverse_progress}");
        assert!(reverse_progress.contains("Authorization: Basic …"), "{reverse_progress}");
    }
    #[test]
    fn prepare_has_null_stdin_captures_output_and_times_out() {
        let t = tempfile::tempdir().unwrap();
        let err = prepare(
            t.path(),
            "read line || { echo captured; echo diagnostic >&2; exit 7; }",
            "",
            Duration::from_secs(2),
        )
        .unwrap_err();
        assert!(err.contains("captured") && err.contains("diagnostic") && err.contains("7"));
        assert!(
            prepare(t.path(), "sleep 10", "", Duration::from_millis(30))
                .unwrap_err()
                .contains("timed out")
        );
    }
}

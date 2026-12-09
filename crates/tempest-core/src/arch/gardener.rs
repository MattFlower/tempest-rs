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
}
impl Run<'_> {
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
            prepare(tree, cmd, Duration::from_secs(1800))?;
        }
        let packet = serde_json::json!({"candidate":r.candidate,"plan":plan,"policy":base.config});
        let prompt = format!(
            "Make the prescribed behavior-preserving structural change in this isolated worktree. Use the reference_checklist and the module remediation verbatim as your constraints. Use tempest arch move for mechanical imports and tempest arch check to inspect the result. Preserve error handling, edge cases, privacy and wire contracts. Do not add compatibility shims, weaken or skip assertions, edit architecture policy/ratchet, commit, or change unrelated code.\n{packet}"
        );
        builder(self.ctx, tree, &prompt)?;
        if let Err(error) = checked(tree, &base, r, self.cache) {
            builder(
                self.ctx,
                tree,
                &format!("Correct only this deterministic gate failure. {error}\n{prompt}"),
            )?;
            checked(tree, &base, r, self.cache)?;
        }
        let request = format!(
            "Pure behavior-preserving structural refactoring: {}. Must preserve all existing runtime behavior, edge cases, error handling, and privacy/redaction guarantees, and must not introduce gratuitous wrapper layers or touch unrelated code.",
            r.candidate.evidence
        );
        let mut findings = review(self.ctx, self.paths, tree, r, &request)?;
        let fixes: Vec<_> = findings.iter().filter(|f| f.tier == Tier::Fix).collect();
        if !fixes.is_empty() {
            r.narrow_fix_attempted = true;
            let asked: Vec<_> = findings.iter().filter(|f| f.tier == Tier::Ask).collect();
            builder(
                self.ctx,
                tree,
                &format!(
                    "Fix every finding under Fix, and only what the finding describes. Do not widen the change to code around it. Change nothing for Ask first. Keep the structural target and do not edit the ratchet or tests.\n{}",
                    serde_json::json!({"Fix":fixes,"Ask first":asked})
                ),
            )?;
            checked(tree, &base, r, self.cache)?;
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
        let delta = format!(
            "Legacy edges {} → {}. Recorded cycles {} → {}.",
            base.ratchet.allowed_legacy_edges.len(),
            tightened.allowed_legacy_edges.len(),
            base.ratchet.allowed_legacy_sccs.len(),
            tightened.allowed_legacy_sccs.len()
        );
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

fn prepare(tree: &Path, cmd: &str, timeout: Duration) -> Result<(), String> {
    let result = crate::process::run_with_timeout(
        &["sh".into(), "-c".into(), cmd.into()],
        None,
        Some(tree),
        None,
        timeout,
    )
    .ok_or("Could not start worktree prepare")?;
    if result.timed_out {
        return Err("Worktree prepare timed out".into());
    }
    if result.exit_code != Some(0) {
        return Err(format!(
            "Worktree prepare failed ({:?}): {} {}",
            result.exit_code,
            result.stderr.trim(),
            result.stdout.trim()
        ));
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

/// Dry runs rank a clean trunk snapshot without invoking agents or reserving a gardening slot.
pub fn garden(
    root: &Path,
    options: &GardenOptions,
    paths: &Paths,
    ctx: &AgentContext<'_>,
) -> Result<Vec<GardenRunReport>, String> {
    let root = root.canonicalize().map_err(|e| e.to_string())?;
    let base = trunk(&root)?;
    let root = primary(&root)?;
    let snapshot = Snapshot::new(&root, &base)?;
    let source = snapshot.temp.path();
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
    for candidate in
        scan::scan_with_cooldowns(source, Some(&cache), None, false, &CooldownFile::load(&root)?)?
    {
        if reports.len() >= options.max_candidates {
            break;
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
            let (answer, decision) = match triage::triage(source, &root, &r.candidate, &config, ctx)
            {
                Ok(result) => result,
                Err(error) => {
                    r.status = "triage_invalid".into();
                    r.detail = error;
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
            r.triage = Some(answer);
            let plan = match decision {
                Decision::Proceed(plan) => plan,
                _ => {
                    r.detail = match &decision {
                        Decision::SkipIntentional => r
                            .triage
                            .as_ref()
                            .unwrap()
                            .written_intent
                            .citation
                            .verbatim_quote
                            .clone(),
                        Decision::Drop => "Coincidental or no proposed move".into(),
                        Decision::DeferredContractOrSize => {
                            let answer = r.triage.as_ref().unwrap();
                            if answer.public_or_wire_contract_touched {
                                answer.contract_symbol_or_reason.clone()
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
            let run = Run { options, paths, ctx, tree: &tree, dir: &dir, cache: &cache };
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
                r.detail = reason;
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
            r.detail = format!("{} {error}", r.detail).trim().into();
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
        reports.push(r);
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
}
impl Survivor {
    fn file(tree: &Path) -> Result<PathBuf, String> {
        Ok(PathBuf::from(super::git(tree, &["rev-parse", "--absolute-git-dir"])?.trim())
            .join("tempest-gardener-survivor.json"))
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
    let branch = super::git(&tree, &["symbolic-ref", "--short", "HEAD"])?;
    if !receipt.branch.starts_with(NAMESPACE)
        || branch.trim() != receipt.branch
        || super::git(&tree, &["rev-parse", "HEAD"])?.trim() != receipt.base
        || super::git(&tree, &["write-tree"])?.trim() != receipt.tree
        || !super::git(&tree, &["diff", "--name-only"])?.is_empty()
        || !super::git(&tree, &["ls-files", "--others", "--exclude-standard"])?.is_empty()
    {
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

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn prepare_has_null_stdin_captures_output_and_times_out() {
        let t = tempfile::tempdir().unwrap();
        let err = prepare(
            t.path(),
            "read line || { echo captured; echo diagnostic >&2; exit 7; }",
            Duration::from_secs(2),
        )
        .unwrap_err();
        assert!(err.contains("captured") && err.contains("diagnostic") && err.contains("7"));
        assert!(
            prepare(t.path(), "sleep 10", Duration::from_millis(30))
                .unwrap_err()
                .contains("timed out")
        );
    }
}

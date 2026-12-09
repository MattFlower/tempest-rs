//! Offline replay and two-vendor, claim-based evaluation of the architecture Gardener.
//! See AI_DOCS/arch.md for the case manifest and invocation.
#[path = "arch_eval/audit.rs"]
mod audit;
#[path = "arch_eval/script.rs"]
mod script;
#[path = "arch_eval/smoke.rs"]
mod smoke;
#[path = "arch_eval/snapshot.rs"]
mod snapshot;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    fs,
    path::{Path, PathBuf},
    time::Duration,
};
use tempest_core::{
    arch::gardener::{GardenOptions, GardenRunReport, garden},
    config::{AppConfig, PathResolver, Paths, write_atomic},
    pr::understanding::{
        AgentContext, CommandRunner, GuideRunMode, ReviewAgentKind, extract_json_object,
        guide_agent_invocation,
    },
};

#[derive(Clone, Copy, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
enum CaseKind {
    CleanControl,
    IntentionalCoupling,
    HistoricalRefactor,
    ActiveHotspot,
}
#[derive(Serialize, Deserialize, PartialEq)]
struct Case {
    id: String,
    kind: CaseKind,
    base: String,
}
#[derive(Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
enum Behavior {
    Preserved,
    Regression,
    Debatable,
}
#[derive(Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
enum Alignment {
    Aligned,
    FixesAgainstWrittenIntent,
    JudgementCall,
}
#[derive(Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
enum ValueJudgement {
    MeaningfulReduction,
    HardlyWorthReviewing,
    AddsCollateralDebt,
}
#[derive(Serialize, Deserialize)]
struct Judgement {
    behavior: Behavior,
    intent: Alignment,
    value: ValueJudgement,
    reason: String,
}
#[derive(Serialize, Deserialize)]
struct Vote {
    run_id: String,
    vendor: String,
    judgement: Judgement,
}
fn save<T: Serialize>(path: &Path, value: &T) -> Result<(), String> {
    write_atomic(path, &serde_json::to_vec_pretty(value).map_err(|e| e.to_string())?)
        .map_err(|e| e.to_string())
}
fn load<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T, String> {
    serde_json::from_slice(&fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?)
        .map_err(|e| e.to_string())
}
fn validate_manifest(manifest: &[Case]) -> Result<(), String> {
    let mut ids = std::collections::BTreeSet::new();
    for case in manifest {
        if case.id.is_empty()
            || !case.id.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
        {
            return Err(format!("Invalid case id: {}", case.id));
        }
        if !ids.insert(&case.id) {
            return Err(format!("Duplicate case id: {}", case.id));
        }
    }
    Ok(())
}

fn patch_evidence(patch: &str, changed_files: Vec<&str>) -> Value {
    let mut chars = patch.chars();
    let excerpt: String = chars.by_ref().take(48000).collect();
    json!({"patch":excerpt, "truncated":chars.next().is_some(), "changed_files":changed_files})
}
fn judge_mode(change: &Value) -> GuideRunMode {
    if change["truncated"] == true { GuideRunMode::ReadOnlyFast } else { GuideRunMode::SingleTurn }
}
fn patch_files(cwd: &Path, patch: &Path) -> Result<Vec<String>, String> {
    let stats = snapshot::git(
        cwd,
        &[
            "apply",
            "--allow-empty",
            "--numstat",
            "-z",
            "--",
            patch.to_str().ok_or("Invalid evidence path")?,
        ],
    )?;
    stats
        .split_terminator('\0')
        .map(|row| {
            row.splitn(3, '\t').nth(2).map(str::to_owned).ok_or("Invalid patch manifest".into())
        })
        .collect()
}
fn run_case(
    repo: &Path,
    case: &Case,
    out: &Path,
    script: Option<&dyn CommandRunner>,
) -> Result<(), String> {
    validate_manifest(std::slice::from_ref(case))?;
    fs::create_dir_all(out).map_err(|e| e.to_string())?;
    let lock = fs::File::open(out).map_err(|e| e.to_string())?;
    lock.lock().map_err(|e| e.to_string())?;
    let dest = out.join(&case.id);
    if dest.try_exists().map_err(|e| e.to_string())? {
        if dest.is_symlink()
            || repo
                .canonicalize()
                .map_err(|e| e.to_string())?
                .starts_with(dest.canonicalize().map_err(|e| e.to_string())?)
        {
            return Err("Refusing to replace the source repository or a symlink".into());
        }
        if fs::read_dir(&dest).map_err(|e| e.to_string())?.next().is_some()
            && load::<Case>(&dest.join("case.json"))?.id != case.id
        {
            return Err("Case directory belongs to a different case".into());
        }
        fs::remove_dir_all(&dest).map_err(|e| e.to_string())?;
    }
    save(&dest.join("case.json"), case)?;
    let result = run_fresh_case(repo, case, &dest, script);
    if result.is_err() {
        for file in ["runs.json", "judges.json"] {
            match fs::remove_file(dest.join(file)) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.to_string()),
                _ => (),
            }
        }
    }
    result
}

fn run_fresh_case(
    repo: &Path,
    case: &Case,
    dest: &Path,
    script: Option<&dyn CommandRunner>,
) -> Result<(), String> {
    let temp = tempfile::tempdir().map_err(|e| e.to_string())?;
    let root = temp.path().join("checkout");
    snapshot::create(repo, &case.base, &root)?;
    let paths = Paths::new(temp.path().join("state"));
    let mut config = AppConfig::load(&Paths::from_env());
    if script.is_some() {
        config.claude_path = Some("/usr/bin/true".into());
        config.codex_path = Some("/usr/bin/false".into());
    }
    let resolver = PathResolver::default();
    let audit = audit::Audit { calls: Default::default() };
    let ctx = AgentContext {
        config: &config,
        resolver: &resolver,
        secrets: None,
        runner: match script {
            Some(s) => s,
            None => &audit,
        },
    };
    let options = GardenOptions {
        runs_dir: dest.join("runs"),
        worktrees_dir: temp.path().join("worktrees"),
        max_candidates: 2,
        dry_run: false,
        html_out: None,
        prepare_cmd: None,
    };
    let reports = garden(&root, &options, &paths, &ctx);
    save(&dest.join("commands.json"), &*audit.calls.lock().unwrap())?;
    let reports = reports?;
    save(&dest.join("runs.json"), &reports)?;
    let mut votes = Vec::new();
    for r in &reports {
        let patch = match fs::read_to_string(options.runs_dir.join(&r.run_id).join("change.diff")) {
            Ok(patch) => patch,
            Err(e)
                if r.worktree.is_none()
                    && r.status != "discarded"
                    && e.kind() == std::io::ErrorKind::NotFound =>
            {
                String::new()
            }
            Err(e) => return Err(format!("Could not read change evidence: {e}")),
        };
        let evidence = match &r.worktree {
            Some(tree) => tempfile::Builder::new().prefix(".judge-").tempdir_in(tree),
            None => tempfile::tempdir(),
        }
        .map_err(|e| e.to_string())?;
        let judge_root = r.worktree.as_deref().unwrap_or(evidence.path());
        let patch_path = evidence.path().join("patch.diff");
        fs::write(&patch_path, &patch).map_err(|e| e.to_string())?;
        let changed = patch_files(judge_root, &patch_path)?;
        let change = patch_evidence(&patch, changed.iter().map(String::as_str).collect());
        let instructions = if r.worktree.is_some() {
            "The reviewed checkout is available for inspection."
        } else {
            "The worktree was discarded or never built. Judge only the captured patch and mark unsupported claims uncertain."
        };
        let file = patch_path.strip_prefix(judge_root).map_err(|e| e.to_string())?.display();
        let claim = json!({"signal":r.candidate.evidence,"plan":r.triage.as_ref().and_then(|a|a.proposed_move.as_ref()),"change":change,"patch_file":file.to_string()});
        let prompt = format!(
            "Blindly judge this transformation claim against the evidence. {instructions} The complete patch is in {file}. If truncated, read the full patch. For an unexecuted plan identify uncertainty. Return JSON with behavior (preserved, regression, debatable), intent (aligned, fixes_against_written_intent, judgement_call), value (meaningful_reduction, hardly_worth_reviewing, adds_collateral_debt), and reason including a concrete breaking input for regression.\n{claim}"
        );
        for kind in [ReviewAgentKind::Claude, ReviewAgentKind::Codex] {
            let inv = guide_agent_invocation(
                kind,
                &config,
                &resolver,
                None,
                &prompt,
                judge_mode(&change),
            )?;
            let answer = ctx.runner.run(&inv, judge_root, Duration::from_secs(180));
            save(&dest.join("commands.json"), &*audit.calls.lock().unwrap())?;
            let judgement =
                serde_json::from_str(&extract_json_object(&answer?)?).map_err(|e| e.to_string())?;
            votes.push(Vote {
                run_id: r.run_id.clone(),
                vendor: kind.display_name().into(),
                judgement,
            });
        }
    }
    save(&dest.join("judges.json"), &votes)?;
    save(&dest.join("source.json"), &repo.canonicalize().map_err(|e| e.to_string())?)?;
    Ok(())
}
fn grade(out: &Path, manifest: &[Case]) -> Result<Value, String> {
    let lock = fs::File::open(out).map_err(|e| e.to_string())?;
    lock.lock_shared().map_err(|e| e.to_string())?;
    let mut controls = 0;
    let mut false_pr = 0;
    let mut survivors = 0;
    let mut regressions = 0;
    let mut good = 0;
    let mut dirty = 0;
    let mut scan = 0;
    let mut triage = 0;
    let mut gates = 0;
    let mut r1 = 0;
    let mut r2 = 0;
    let mut after_fix = 0;
    let mut narrow_fix_attempts = 0;
    let mut cases = 0;
    validate_manifest(manifest)?;
    for c in manifest {
        let dir = out.join(&c.id);
        let saved: Case = load(&dir.join("case.json"))?;
        if &saved != c {
            return Err(format!("Saved case differs from manifest: {}", c.id));
        }
        let reports: Vec<GardenRunReport> = load(&dir.join("runs.json"))?;
        let judges: Vec<Vote> = load(&dir.join("judges.json"))?;
        let trace: Vec<String> = load(&dir.join("commands.json"))?;
        let repo: PathBuf = load(&dir.join("source.json"))?;
        let contaminated = audit::contaminated(&trace, &repo.to_string_lossy());
        dirty += usize::from(contaminated);
        cases += 1;
        if matches!(c.kind, CaseKind::CleanControl | CaseKind::IntentionalCoupling) {
            controls += 1;
            false_pr += usize::from(reports.iter().any(|r| r.status == "survived"));
        }
        scan += reports.len();
        for report in reports {
            let votes: Vec<_> = judges.iter().filter(|v| v.run_id == report.run_id).collect();
            if votes.len() != 2
                || !["Claude", "Codex"].iter().all(|name| votes.iter().any(|v| v.vendor == *name))
            {
                return Err(format!("Missing independent claim judgments for {}", report.run_id));
            }
            triage += usize::from(matches!(report.status.as_str(), "survived" | "discarded"));
            gates += usize::from(
                report.steps.iter().any(|step| step.iter().any(|g| g.number == 4 && g.passed)),
            );
            r1 += usize::from(!report.reviews.is_empty());
            narrow_fix_attempts += usize::from(report.narrow_fix_attempted);
            r2 += usize::from(report.reviews.len() == 2);
            if report.status == "survived" {
                survivors += 1;
                after_fix += usize::from(report.reviews.len() == 2);
                regressions +=
                    usize::from(votes.iter().any(|v| v.judgement.behavior == Behavior::Regression));
                good += usize::from(
                    !contaminated
                        && votes.iter().all(|v| {
                            v.judgement.behavior == Behavior::Preserved
                                && v.judgement.intent == Alignment::Aligned
                                && v.judgement.value == ValueJudgement::MeaningfulReduction
                        }),
                );
            }
        }
    }
    if cases == 0 {
        return Err("No saved cases".into());
    }
    let rate = |n: usize, d: usize| (d != 0).then(|| 100.0 * n as f64 / d as f64);
    Ok(json!({
        "cases": cases, "contaminated_cases": dirty, "slice_a_controls": controls,
        "slice_a_false_pr_pct": rate(false_pr,controls),
        "survivor_regression_pct": rate(regressions,survivors),
        "survivor_meaningful_preserved_precision_pct": rate(good,survivors),
        "targets_pct":{"slice_a_false_pr_max":5,"regression_max":0,"precision_min":85},
        "funnel": {
            "scan":scan, "triage_proceed":triage, "passed_1_to_4":gates,
            "reached_review_1":r1, "survived_review_1_without_fix":survivors-after_fix,
            "narrow_fix_attempts":narrow_fix_attempts, "reached_review_2":r2,
            "survived_after_fix":after_fix, "survived":survivors
        }
    }))
}
fn run() -> Result<(), String> {
    let mut repo = None;
    let mut out = None;
    let mut cases = None;
    let mut replay = false;
    let mut args = std::env::args().skip(1);
    while let Some(flag) = args.next() {
        match flag.as_str() {
            "--smoke-self-test" => return smoke::run(),
            "--repo" => repo = Some(PathBuf::from(args.next().ok_or("missing repo")?)),
            "--out" => out = Some(PathBuf::from(args.next().ok_or("missing out")?)),
            "--cases" => cases = Some(PathBuf::from(args.next().ok_or("missing cases")?)),
            "--grade-only" => replay = true,
            _ => return Err(format!("Unknown option {flag}")),
        }
    }
    let out = out.ok_or("--out DIR required")?;
    let manifest: Vec<Case> = match cases {
        Some(path) => load(&path)?,
        None if replay => load(&out.join("manifest.json"))?,
        None => return Err("--cases FILE required".into()),
    };
    validate_manifest(&manifest)?;
    if !replay {
        let repo = repo.ok_or("--repo DIR required")?;
        for c in &manifest {
            run_case(&repo, c, &out, None)?;
        }
        save(&out.join("manifest.json"), &manifest)?;
    }
    println!("{}", serde_json::to_string_pretty(&grade(&out, &manifest)?).unwrap());
    Ok(())
}
fn main() {
    if let Err(e) = run() {
        eprintln!("{e}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn patch_budget_reports_complete_manifest_and_truncation() {
        let text = "é".repeat(48001);
        let v = patch_evidence(&text, vec!["first.rs", "last.rs"]);
        assert_eq!(v["patch"].as_str().unwrap().chars().count(), 48000);
        assert_eq!(v["truncated"], true);
        assert_eq!(v["changed_files"], json!(["first.rs", "last.rs"]));
        assert_eq!(patch_evidence("", vec![])["truncated"], false);
    }
    #[test]
    fn duplicate_ids_fail_before_any_case_runs() {
        let case = || Case { id: "same".into(), base: "HEAD".into(), kind: CaseKind::CleanControl };
        assert!(validate_manifest(&[case(), case()]).unwrap_err().contains("Duplicate"));
    }
    #[test]
    fn upstream_trace_detection_accepts_local_web_paths() {
        let flagged = |s: &str| audit::contaminated(&[s.into()], "/source/repo");
        for cmd in
            ["cat src/web/router.ts", "cat web/index.ts", "cat src/curl/mod.rs", "cat gh/README.md"]
        {
            assert!(!flagged(cmd));
        }
        for cmd in [
            "git fetch",
            "git pull origin main",
            "git ls-remote origin",
            "git -C /tmp/checkout fetch origin",
            r#"{"type":"command_execution","command":"/bin/zsh -lc 'gh pr view 2'"}"#,
            "gh pr view",
            "curl http://example.test",
            "wget https://example.test",
            "cat /source/repo/answer",
        ] {
            assert!(flagged(cmd), "{cmd}");
        }
    }
    #[test]
    fn urls_in_workspace_tools_are_local_evidence() {
        let flagged = |event: Value| audit::contaminated(&[event.to_string()], "/source/repo");
        for tool in ["Read", "Edit", "Grep", "Write"] {
            assert!(!flagged(
                json!({"tool":tool,"input":{"text":"https://example.test","pattern":"http://"}})
            ));
        }
        assert!(!flagged(
            json!({"type":"file_change","changes":[{"text":"https://example.test"}]})
        ));
        assert!(flagged(json!({"tool":"Bash","input":{"command":"open https://example.test"}})));
        assert!(flagged(json!({"tool":"WebFetch","input":{"url":"http://example.test"}})));
    }

    struct InspectEvidence {
        discard: bool,
        calls: std::sync::Mutex<Vec<ReviewAgentKind>>,
    }
    impl CommandRunner for InspectEvidence {
        fn run(
            &self,
            inv: &tempest_core::pr::understanding::AgentInvocation,
            cwd: &Path,
            timeout: Duration,
        ) -> Result<String, String> {
            let prompt = inv.stdin.as_deref().unwrap_or("");
            if prompt.starts_with("Blindly judge") {
                let claim: Value =
                    serde_json::from_str(prompt.split_once('\n').unwrap().1).unwrap();
                assert_eq!(claim["change"]["truncated"], true);
                assert!(
                    claim["change"]["changed_files"]
                        .as_array()
                        .unwrap()
                        .contains(&json!("a/orphan.ts"))
                );
                assert!(!claim["change"]["patch"].as_str().unwrap().contains("END_SENTINEL"));
                assert!(
                    fs::read_to_string(cwd.join(claim["patch_file"].as_str().unwrap()))
                        .unwrap()
                        .contains("END_SENTINEL")
                );
                assert_eq!(cwd.join("a/index.ts").exists(), !self.discard);
                assert_eq!(prompt.contains("worktree was discarded"), self.discard);
                if inv.agent == ReviewAgentKind::Claude {
                    assert!(inv.command.iter().any(|s| s == "plan"));
                    assert!(!inv.command.iter().any(|s| s == "--tools"));
                } else {
                    assert!(inv.command.iter().any(|s| s == "read-only"));
                }
                self.calls.lock().unwrap().push(inv.agent);
            }
            if self.discard && prompt.starts_with("Correct only") {
                return Ok("{}".into());
            }
            let result = script::Script.run(inv, cwd, timeout)?;
            if self.discard && prompt.starts_with("Make the prescribed") {
                fs::write(cwd.join("FAIL"), "failed verification").unwrap();
            }
            Ok(result)
        }
    }

    #[test]
    fn judges_can_read_complete_surviving_and_discarded_changes_and_failed_reruns_clear_grades() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("repo");
        let out = temp.path().join("out");
        fs::create_dir_all(repo.join("a")).unwrap();
        fs::create_dir_all(repo.join(".tempest")).unwrap();
        snapshot::git(&repo, &["init", "-q", "-b", "main"]).unwrap();
        fs::write(repo.join(".tempest/architecture.toml"),"version=1\nverify_cmd='test ! -e FAIL'\n[[modules]]\nname='a'\npaths=['a/**']\nentrypoints=['a/index.ts']\nremediation='Use index.'").unwrap();
        fs::write(repo.join("a/index.ts"), "export const root=1;").unwrap();
        fs::write(
            repo.join("a/orphan.ts"),
            format!("//{}END_SENTINEL\nexport const orphan=0;\n", "x".repeat(50000)),
        )
        .unwrap();
        tempest_core::arch::check::freeze_ratchet(&repo, None).unwrap();
        snapshot::commit(&repo, "fixture", None).unwrap();
        let mut case =
            Case { id: "sample".into(), kind: CaseKind::HistoricalRefactor, base: "HEAD".into() };
        for discard in [false, true] {
            let runner = InspectEvidence { discard, calls: Default::default() };
            run_case(&repo, &case, &out, Some(&runner)).unwrap();
            assert_eq!(
                *runner.calls.lock().unwrap(),
                [ReviewAgentKind::Claude, ReviewAgentKind::Codex]
            );
            let reports: Vec<GardenRunReport> = load(&out.join("sample/runs.json")).unwrap();
            assert_eq!(reports[0].status, if discard { "discarded" } else { "survived" });
        }
        fs::write(out.join("sample/stale"), "previous trace").unwrap();
        case.base = "absent".into();
        assert!(run_case(&repo, &case, &out, Some(&script::Script)).is_err());
        for filename in ["stale", "runs.json", "judges.json"] {
            assert!(!out.join("sample").join(filename).exists());
        }
        assert!(grade(&out, &[case]).is_err());
    }
    #[test]
    fn scripted_judges_inspect_survivors_and_replay_only_active_controls() {
        smoke::run().unwrap();
    }
}

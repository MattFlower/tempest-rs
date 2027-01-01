//! Real Git worktrees and Change Review, with scripted agents at the process boundary.
use serde_json::{Value, json};
use std::{
    fs,
    path::Path,
    sync::{Mutex, OnceLock},
    time::Duration,
};
use tempest_core::{
    arch::{check::freeze_ratchet, config::CooldownFile, gardener::*},
    config::{AppConfig, PathResolver, Paths},
    pr::understanding::{AgentContext, AgentInvocation, CommandRunner, ReviewAgentKind},
};
#[path = "../examples/arch_eval/script.rs"]
mod script;
struct Runner {
    mode: &'static str,
    calls: Mutex<Vec<String>>,
}
impl CommandRunner for Runner {
    fn run(&self, inv: &AgentInvocation, cwd: &Path, t: Duration) -> Result<String, String> {
        let prompt = inv.stdin.as_deref().unwrap();
        let narrow = prompt.starts_with("Fix every finding");
        let correction = prompt.starts_with("Correct only");
        self.calls.lock().unwrap().push(prompt.lines().next().unwrap_or("").into());
        if self.mode == "one vendor"
            && inv.agent == ReviewAgentKind::Claude
            && prompt.starts_with("You are an adversarial")
        {
            return Err("Claude unavailable".into());
        }
        if matches!(self.mode, "retry" | "exhausted") && prompt.starts_with("Make the prescribed") {
            return Ok(String::new());
        }
        if correction {
            if self.mode == "credentials" {
                assert!(
                    prompt.contains("Gate 4:")
                        && prompt.contains("Bearer …")
                        && prompt.contains("https://example.com/file?…")
                        && !prompt.contains("sample-secret-value")
                        && !prompt.contains("abcdef123456"),
                    "{prompt}"
                );
                return Ok(String::new());
            }
            assert!(prompt.contains("Gate 2:"));
            if self.mode == "retry" {
                fs::write(cwd.join("a/index.ts"), script::GOOD).unwrap();
            }
            return Ok(String::new());
        }
        if narrow {
            match self.mode {
                "restored" => {
                    fs::write(cwd.join("a/index.ts"), script::GOOD.replace("b/index", "b/private"))
                        .unwrap()
                }
                "assertion" => {
                    fs::write(cwd.join("a/read.test.ts"), "test('zero',()=>expect(0).toBe(1));")
                        .unwrap()
                }
                "size" => {
                    for i in 0..9 {
                        fs::write(cwd.join(format!("a/new{i}.ts")), "export {};").unwrap();
                    }
                }
                "complexity" => fs::write(
                    cwd.join("a/index.ts"),
                    script::GOOD.replace("return v;", "if(v){return v;}return 0;"),
                )
                .unwrap(),
                "verify" => fs::write(cwd.join("FAIL"), "").unwrap(),
                "round two fix" => (),
                _ => return script::Script.run(inv, cwd, t),
            }
            return Ok(String::new());
        }
        if matches!(self.mode, "serious" | "limited") {
            if prompt.starts_with("You are deciding which") {
                return Ok(json!({"findings":[{"key":"F1","holds":"yes","cause":"change","intent":"stated","source":"request","quote":"preserve all existing runtime behavior"}]}).to_string());
            }
            if prompt.starts_with("You are helping order") {
                return Ok(json!({"findings":[{"key":"F1","harm":self.mode,"because":"A counterexample exists"}]}).to_string());
            }
        }
        if prompt.starts_with("Triage this") {
            if self.mode == "filtered" {
                assert!(
                    fs::read_to_string(cwd.join("a/index.ts"))
                        .unwrap()
                        .contains("WORKTREE_ONLY_SECRET")
                );
                assert!(!prompt.contains("WORKTREE_ONLY_SECRET") && prompt.contains("CLEAN_BLOB"));
            }
            let mut answer: Value =
                serde_json::from_str(&script::Script.run(inv, cwd, t)?).unwrap();
            match self.mode {
                "false quote" => {
                    answer["written_intent"] = json!({"found":true,"file":"a/index.ts","line":1,"verbatim_quote":"A fabricated reason."})
                }
                "contract" => answer["public_or_wire_contract_touched"] = true.into(),
                "big plan" => {
                    answer["proposed_move"]["non_mechanical_files"] =
                        json!((0..9).map(|i| format!("a/{i}.ts")).collect::<Vec<_>>())
                }
                "invalid first"
                    if self
                        .calls
                        .lock()
                        .unwrap()
                        .iter()
                        .filter(|s| s.starts_with("Triage this"))
                        .count()
                        == 1 =>
                {
                    answer["proposed_move"]["title"] = "bad".into()
                }
                "drop" => answer["coincidental"] = true.into(),
                _ => (),
            }
            return Ok(answer.to_string());
        }
        script::Script.run(inv, cwd, t)
    }
}
fn git(r: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .current_dir(r)
        .args([
            "-c",
            "user.name=Test",
            "-c",
            "user.email=t@example.com",
            "-c",
            "commit.gpgSign=false",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8(out.stdout).unwrap()
}
fn copy_dir_all(src: &Path, dst: &Path) {
    fs::create_dir_all(dst).unwrap();
    for entry in fs::read_dir(src).unwrap() {
        let entry = entry.unwrap();
        let kind = match entry.file_type() {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            kind => kind.unwrap(),
        };
        let target = dst.join(entry.file_name());
        if kind.is_symlink() {
            if let Ok(link) = fs::read_link(entry.path()) {
                #[cfg(unix)]
                let _ = std::os::unix::fs::symlink(link, &target);
            }
        } else if kind.is_dir() {
            copy_dir_all(&entry.path(), &target);
        } else {
            match fs::copy(entry.path(), target) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                copied => {
                    copied.unwrap();
                }
            }
        }
    }
}

fn fixture(root: &Path) {
    static TEMPLATE: OnceLock<tempfile::TempDir> = OnceLock::new();
    let src = TEMPLATE
        .get_or_init(|| {
            let dir = tempfile::tempdir().unwrap();
            let r = dir.path();
            for sub in [".tempest", "a", "b"] {
                fs::create_dir_all(r.join(sub)).unwrap();
            }
            git(r, &["init", "-q", "-b", "main"]);
            for (k, v) in [("gc.auto", "0"), ("maintenance.auto", "false"), ("core.fsmonitor", "false")] {
                git(r, &["config", k, v]);
            }
            fs::write(r.join(".tempest/architecture.toml"),"version=1\nverify_cmd='test ! -e FAIL'\n[[modules]]\nname='a'\npaths=['a/**']\nentrypoints=['a/index.ts']\nallow_deps=['b']\n[[modules]]\nname='b'\npaths=['b/**']\nentrypoints=['b/index.ts']\n").unwrap();
            fs::write(r.join("a/index.ts"), script::GOOD.replace("b/index", "b/private")).unwrap();
            fs::write(r.join("a/read.test.ts"), "test('zero',()=>expect(0).toBe(0));").unwrap();
            fs::write(r.join("b/index.ts"), "export {v} from './private';").unwrap();
            fs::write(r.join("b/private.ts"), "export const v=0;").unwrap();
            freeze_ratchet(r, None).unwrap();
            git(r, &["add", "."]);
            git(r, &["commit", "-qm", "baseline"]);
            dir
        })
        .path();
    copy_dir_all(src, root);
}
fn scenario(mode: &'static str, status: &str, gate: Option<u8>, narrow: usize, corrections: usize) {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    fixture(&repo);
    if mode == "credentials" {
        // The verify command prints both a Bearer token and a signed URL constructed at runtime.
        let policy = repo.join(".tempest/architecture.toml");
        let text = fs::read_to_string(&policy).unwrap().replace(
            "test ! -e FAIL",
            "echo Bearer sample-secret-$(echo value); echo https://example.com/file?X-Amz-Signature=abcdef$(echo 123456); exit 1",
        );
        fs::write(policy, text).unwrap();
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-qm", "verification fixture"]);
    }
    if mode == "filtered" {
        git(&repo, &["config", "filter.fixture.smudge", "sed s/CLEAN_BLOB/WORKTREE_ONLY_SECRET/g"]);
        git(&repo, &["config", "filter.fixture.clean", "sed s/WORKTREE_ONLY_SECRET/CLEAN_BLOB/g"]);
        fs::write(repo.join(".gitattributes"), "a/index.ts filter=fixture\n").unwrap();
        let file = repo.join("a/index.ts");
        fs::write(&file, format!("// CLEAN_BLOB\n{}", fs::read_to_string(&file).unwrap())).unwrap();
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-qm", "filtered"]);
    }
    let options = GardenOptions {
        runs_dir: tmp.path().join("runs"),
        worktrees_dir: tmp.path().join("worktrees"),
        max_candidates: 1,
        dry_run: false,
        html_out: None,
        prepare_cmd: None,
    };
    let paths = Paths::new(tmp.path().join("state"));
    let config = AppConfig {
        claude_path: Some("/usr/bin/true".into()),
        codex_path: Some(
            if mode == "same binary" { "/usr/bin/true" } else { "/usr/bin/false" }.into(),
        ),
        ..Default::default()
    };
    let runner = Runner { mode, calls: Default::default() };
    let resolver = PathResolver::default();
    let ctx = AgentContext { config: &config, resolver: &resolver, runner: &runner, secrets: None };
    let stages = Mutex::new(Vec::new());
    let mut reports =
        garden_with(&repo, &options, &paths, &ctx, None, &|s| stages.lock().unwrap().push(s))
            .unwrap();
    let r = reports.pop().unwrap();
    assert_eq!(r.status, status, "{mode}: {}", r.detail);
    let stages = stages.into_inner().unwrap();
    assert_eq!(stages.first(), Some(&GardenStage::Scanning));
    assert_eq!(
        stages.last(),
        Some(&GardenStage::Finished {
            subject: r.candidate.subject.clone(),
            status: r.status.clone()
        })
    );
    if status == "survived" {
        let subject = r.candidate.subject.clone();
        for wanted in [
            GardenStage::Triage { subject: subject.clone() },
            GardenStage::Worktree { subject: subject.clone() },
            GardenStage::Building { subject: subject.clone() },
            GardenStage::Gates { subject: subject.clone() },
            GardenStage::Review { subject },
        ] {
            assert!(stages.contains(&wanted), "{mode}: {wanted:?} missing from {stages:?}");
        }
    }
    assert!(options.runs_dir.join(&r.run_id).join("run.json").is_file());
    let history = runner.calls.lock().unwrap();
    assert_eq!(history.iter().filter(|s| s.starts_with("Fix every finding")).count(), narrow);
    assert_eq!(history.iter().filter(|s| s.starts_with("Correct only")).count(), corrections);
    drop(history);
    if let Some(gate) = gate {
        assert_eq!(
            r.steps.last().unwrap().last().map(|g| (g.number, g.passed)),
            Some((gate, false))
        );
    }
    if mode == "credentials" {
        let saved = fs::read_to_string(options.runs_dir.join(&r.run_id).join("run.json")).unwrap();
        assert!(
            saved.contains("Bearer …")
                && saved.contains("https://example.com/file?…")
                && !saved.contains("sample-secret-value")
                && !saved.contains("abcdef123456"),
            "{saved}"
        );
    }
    if status == "discarded" {
        assert_eq!(
            git(&repo, &["worktree", "list", "--porcelain"]).matches("worktree ").count(),
            1
        );
        assert!(
            CooldownFile::load(&repo).unwrap().get(&r.candidate.candidate_id, &r.base).is_some()
        );
        assert!(garden(&repo, &options, &paths, &ctx).unwrap().is_empty());
    }
    if matches!(mode, "apply" | "dismiss") {
        let tree = r.worktree.as_ref().unwrap();
        let open = gardening(&repo).unwrap();
        assert_eq!(open.open, 1);
        assert_eq!(open.survivors.len(), 1);
        assert_eq!(open.survivors[0].worktree, tree.canonicalize().unwrap());
        assert!(is_gardener_worktree(&tree.to_string_lossy()));
        // The receipt says where its report is, whatever runs directory the
        // reader assumes.
        let details = survivor_details(tree, &tmp.path().join("elsewhere"), None).unwrap();
        assert_eq!(details.title, open.survivors[0].title);
        assert_eq!(details.report.as_ref().map(|r| r.run_id.as_str()), Some(r.run_id.as_str()));
        assert!(!details.edited);
        assert!(details.gates().iter().any(|g| g.number == 5 && g.passed));
        assert_eq!(details.ratchet_delta, r.detail);
        assert!(
            details.changes.semantic.iter().any(|(p, _)| p == "a/index.ts")
                || details.changes.imports.iter().any(|(p, _)| p == "a/index.ts"),
            "{:?}",
            details.changes
        );
        // An edit after review is shown as one the gates never saw.
        let edited = tree.join("a/index.ts");
        let kept = fs::read(&edited).unwrap();
        fs::write(&edited, "export const changed = 2;\n").unwrap();
        assert!(survivor_details(tree, &options.runs_dir, None).unwrap().edited);
        fs::write(&edited, kept).unwrap();
        assert!(!survivor_details(tree, &options.runs_dir, None).unwrap().edited);
        let page = fs::read_to_string(r.review_page.as_ref().unwrap()).unwrap();
        assert!(page.contains("tempest arch apply") && page.contains("tempest arch dismiss"));
        let branch = git(tree, &["symbolic-ref", "HEAD"]);
        git(&repo, &["config", "user.name", "Owner"]);
        git(&repo, &["config", "user.email", "owner@example.com"]);
        let finish = || finish_survivor(tree, None, &paths, mode == "apply");
        fs::write(tree.join("owner-note"), "keep").unwrap();
        assert!(finish().is_err() && tree.exists());
        fs::remove_file(tree.join("owner-note")).unwrap();
        let result = finish().unwrap();
        assert!(!tree.exists());
        assert!(git(&repo, &["for-each-ref", "--format=%(refname)", branch.trim()]).is_empty());
        if mode == "apply" {
            assert_eq!(result.commit.unwrap(), git(&repo, &["rev-parse", "HEAD"]).trim());
            assert_eq!(fs::read_to_string(repo.join("a/index.ts")).unwrap(), script::GOOD);
            assert!(
                git(&repo, &["diff", "--name-only", "HEAD^", "HEAD"])
                    .contains(".tempest/ratchet.json")
            );
        } else {
            let cooldown = CooldownFile::load(&repo).unwrap();
            assert!(matches!(
                cooldown.get(&r.candidate.candidate_id, &r.candidate.files_hash).unwrap().status,
                tempest_core::arch::config::CooldownStatus::Dismissed
            ));
            assert!(garden(&repo, &options, &paths, &ctx).unwrap().is_empty());
        }
        return;
    }
    if mode == "limited" {
        let html = fs::read_to_string(r.review_page.unwrap()).unwrap();
        assert!(
            html.contains("Ask first") && html.contains("preserve all existing runtime behavior")
        );
    }
    if mode == "filtered" {
        return;
    }
    assert_eq!(
        fs::read_to_string(repo.join("a/index.ts")).unwrap(),
        script::GOOD.replace("b/index", "b/private")
    );
}
#[test]
fn narrow_fix_must_repass_gate_2_restored() {
    scenario("restored", "discarded", Some(2), 1, 0);
}
#[test]
fn narrow_fix_must_repass_gate_1_assertion_and_size() {
    scenario("assertion", "discarded", Some(1), 1, 0);
    scenario("size", "discarded", Some(1), 1, 0);
}
#[test]
fn narrow_fix_must_repass_gate_3_and_4_complexity_and_verify() {
    scenario("verify", "discarded", Some(4), 1, 0);
    scenario("complexity", "discarded", Some(3), 1, 0);
}
#[test]
fn narrow_fix_must_repass_gate_5_round_two() {
    scenario("round two fix", "discarded", Some(5), 1, 0);
}
#[test]
fn one_correction_retry_survives() {
    scenario("retry", "survived", None, 0, 1);
}
#[test]
fn exhausted_correction_and_two_successful_vendors_are_required() {
    scenario("exhausted", "discarded", Some(2), 0, 1);
    scenario("same binary", "discarded", None, 0, 0);
    scenario("one vendor", "discarded", None, 0, 0);
}
#[test]
fn triage_validates_quotes_contract_and_scope_before_building() {
    scenario("false quote", "survived", None, 1, 0);
    scenario("contract", "DeferredContractOrSize", None, 0, 0);
    scenario("big plan", "DeferredContractOrSize", None, 0, 0);
    scenario("drop", "Drop", None, 0, 0);
}
#[test]
fn serious_asks_discard_and_limited_asks_keep_the_quote() {
    scenario("serious", "discarded", Some(5), 0, 0);
    scenario("limited", "survived", None, 0, 0);
}

#[test]
fn preview_and_worktree_cap_never_invoke_an_agent() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().join("checkout");
    fixture(&root);
    let paths = Paths::new(t.path().join("state"));
    let resolver = PathResolver::default();
    // Two reviewers, whether or not this machine has their agents installed.
    let config = AppConfig {
        claude_path: Some("/usr/bin/true".into()),
        codex_path: Some("/usr/bin/false".into()),
        ..Default::default()
    };
    let runner = Runner { mode: "", calls: Default::default() };
    let ctx = AgentContext { config: &config, resolver: &resolver, runner: &runner, secrets: None };
    let mut opt = GardenOptions {
        runs_dir: t.path().join("runs"),
        worktrees_dir: t.path().join("worktrees"),
        max_candidates: 1,
        dry_run: true,
        html_out: None,
        prepare_cmd: None,
    };
    assert_eq!(garden(&root, &opt, &paths, &ctx).unwrap()[0].status, "preview");
    assert!(!opt.runs_dir.exists());
    for n in 1..=2 {
        git(
            &root,
            &[
                "worktree",
                "add",
                "-b",
                &format!("arch/{n}"),
                t.path().join(format!("arch-{n}")).to_str().unwrap(),
            ],
        );
    }
    opt.dry_run = false;
    let ordinary = garden(&root, &opt, &paths, &ctx).unwrap();
    assert_eq!(ordinary.len(), 1, "unrelated arch/ branches consumed slots");
    assert_eq!(ordinary[0].status, "survived", "{}", ordinary[0].detail);
    for n in 1..=2 {
        git(
            &root,
            &[
                "worktree",
                "add",
                "-b",
                &format!("tempest-gardener/{n}"),
                t.path().join(format!("managed-{n}")).to_str().unwrap(),
            ],
        );
    }
    // The existing candidate may have failed triage. Add fresh candidates.
    fs::write(root.join("a/fresh.ts"), "export const unused=0;").unwrap();
    git(&root, &["add", "a/fresh.ts"]);
    git(&root, &["commit", "-qm", "new candidate"]);
    let calls_before = runner.calls.lock().unwrap().len();
    assert!(garden(&root, &opt, &paths, &ctx).unwrap().is_empty());
    assert_eq!(runner.calls.lock().unwrap().len(), calls_before);
    // The ordinary run survived; the two managed branches have no receipt.
    let open = gardening(&root).unwrap();
    assert_eq!((open.open, open.survivors.len()), (3, 1));
    assert_eq!(
        open.survivors[0].worktree,
        ordinary[0].worktree.as_ref().unwrap().canonicalize().unwrap()
    );
}
#[test]
fn one_candidate_can_be_chosen_or_dismissed_from_the_queue() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().join("checkout");
    fixture(&root);
    fs::write(root.join("a/fresh.ts"), "export const unused=0;").unwrap();
    git(&root, &["add", "a/fresh.ts"]);
    git(&root, &["commit", "-qm", "second candidate"]);
    let paths = Paths::new(t.path().join("state"));
    let resolver = PathResolver::default();
    let config = AppConfig::default();
    let runner = Runner { mode: "", calls: Default::default() };
    let ctx = AgentContext { config: &config, resolver: &resolver, runner: &runner, secrets: None };
    let opt = GardenOptions {
        runs_dir: t.path().join("runs"),
        worktrees_dir: t.path().join("worktrees"),
        max_candidates: 1,
        dry_run: true,
        html_out: None,
        prepare_cmd: None,
    };
    let opt_all = GardenOptions {
        runs_dir: t.path().join("runs"),
        worktrees_dir: t.path().join("worktrees"),
        max_candidates: usize::MAX,
        dry_run: true,
        html_out: None,
        prepare_cmd: None,
    };
    let queue_after = |root: &Path| tempest_core::arch::gardener::queue(root, None).unwrap();
    // An uncommitted edit changes the working tree's hash of the file, not
    // trunk's: the queue is trunk's, as the Gardener sees it.
    fs::write(root.join("a/fresh.ts"), "export const unused=1;").unwrap();
    let queue = queue(&root, None).unwrap();
    assert!(queue.len() >= 2, "{queue:?}");
    let second = queue.iter().find(|c| c.files.iter().any(|f| f == "a/fresh.ts")).unwrap();
    let local = tempest_core::arch::scan::scan(&root, None, None, false).unwrap();
    let here = local.iter().find(|c| c.candidate_id == second.candidate_id).unwrap();
    assert_ne!(here.files_hash, second.files_hash);
    let chosen = garden_with(
        &root,
        &opt,
        &paths,
        &ctx,
        Some((&second.candidate_id, &second.files_hash)),
        &|_| {},
    )
    .unwrap();
    assert_eq!(chosen.len(), 1);
    assert_eq!(chosen[0].candidate.candidate_id, second.candidate_id);
    assert!(
        garden_with(&root, &opt, &paths, &ctx, Some(("absent", "x")), &|_| {}).unwrap().is_empty()
    );
    // Chosen with content trunk no longer has, it is not run.
    let stale =
        garden_with(&root, &opt, &paths, &ctx, Some((&second.candidate_id, "old")), &|_| {});
    assert!(stale.unwrap_err().contains("changed at trunk"));
    dismiss_candidate(&root, second).unwrap();
    let entry = CooldownFile::load(&root).unwrap();
    assert!(matches!(
        entry.get(&second.candidate_id, &second.files_hash).unwrap().status,
        tempest_core::arch::config::CooldownStatus::Dismissed
    ));
    // Dismissed from the queue, the Gardener passes it by at trunk.
    let after = garden_with(&root, &opt_all, &paths, &ctx, None, &|_| {}).unwrap();
    assert!(after.iter().all(|r| r.candidate.candidate_id != second.candidate_id));
    assert!(queue_after(&root).iter().all(|c| c.candidate_id != second.candidate_id));
    assert!(runner.calls.lock().unwrap().is_empty());
}
#[test]
fn owner_can_apply_reviewed_survivor() {
    scenario("apply", "survived", None, 1, 0);
}
#[test]
fn owner_can_dismiss_reviewed_survivor() {
    scenario("dismiss", "survived", None, 1, 0);
}

#[test]
fn dirty_ticket_never_changes_pinned_trunk_selection_or_failure_cooldowns() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("main");
    fixture(&repo);
    let primary_head = git(&repo, &["rev-parse", "HEAD"]);
    git(&repo, &["update-ref", "refs/remotes/origin/trunk", primary_head.trim()]);
    git(&repo, &["symbolic-ref", "refs/remotes/origin/HEAD", "refs/remotes/origin/trunk"]);
    fs::write(repo.join("a/main-only.ts"), "export {};").unwrap();
    git(&repo, &["add", "a/main-only.ts"]);
    git(&repo, &["commit", "-qm", "main is ahead of origin"]);
    let ticket = tmp.path().join("ticket");
    git(&repo, &["worktree", "add", "-b", "ticket", ticket.to_str().unwrap()]);
    fs::write(ticket.join("a/ticket.ts"), "export {};").unwrap();
    git(&ticket, &["add", "."]);
    git(&ticket, &["commit", "-qm", "ticket"]);
    fs::write(ticket.join("a/index.ts"), script::GOOD).unwrap();
    fs::write(ticket.join(".tempest/architecture.toml"), "invalid!").unwrap();
    let paths = Paths::new(tmp.path().join("state"));
    let resolver = PathResolver::default();
    let config = AppConfig {
        claude_path: Some("/usr/bin/true".into()),
        codex_path: Some("/usr/bin/false".into()),
        ..Default::default()
    };
    let runner = Runner { mode: "exhausted", calls: Default::default() };
    let ctx = AgentContext { config: &config, resolver: &resolver, runner: &runner, secrets: None };
    let opt = GardenOptions {
        runs_dir: tmp.path().join("runs"),
        worktrees_dir: tmp.path().join("branches"),
        max_candidates: 9,
        dry_run: false,
        html_out: None,
        prepare_cmd: None,
    };
    let reports = garden(&ticket, &opt, &paths, &ctx).unwrap();
    assert_eq!(reports.len(), 1);
    let r = &reports[0];
    assert_eq!(r.base, primary_head.trim());
    assert_eq!(r.status, "discarded", "{}", r.detail);
    assert_eq!(r.reviews.len(), 0);
    assert_eq!(r.steps.len(), 2);
    assert!(CooldownFile::load(&repo).unwrap().get(&r.candidate.candidate_id, &r.base).is_some());
    assert!(!ticket.join(".tempest/arch-cooldown.json").exists());
    assert!(garden(&ticket, &opt, &paths, &ctx).unwrap().is_empty());
}

#[test]
fn bad_triage_and_creation_failures_keep_the_queue_and_reports() {
    for mode in ["invalid first", "cannot create", "stale branch"] {
        let t = tempfile::tempdir().unwrap();
        let repo = t.path().join("repo");
        fixture(&repo);
        fs::write(repo.join("a/orphan.ts"), "export const unused=1;").unwrap();
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-qm", "two candidates"]);
        let resolver = PathResolver::default();
        let paths = Paths::new(t.path().join("state"));
        let config = AppConfig {
            claude_path: Some("/usr/bin/true".into()),
            codex_path: Some("/usr/bin/false".into()),
            ..Default::default()
        };
        let runner = Runner { mode, calls: Default::default() };
        let ctx =
            AgentContext { config: &config, resolver: &resolver, runner: &runner, secrets: None };
        let mut opt = GardenOptions {
            runs_dir: t.path().join("runs"),
            worktrees_dir: t.path().join("trees"),
            max_candidates: 2,
            dry_run: true,
            html_out: None,
            prepare_cmd: None,
        };
        let previews = garden(&repo, &opt, &paths, &ctx).unwrap();
        assert_eq!(previews.len(), 2);
        if mode == "stale branch" {
            let r = &previews[0];
            git(
                &repo,
                &[
                    "branch",
                    &format!(
                        "tempest-gardener/{}-{}-stale",
                        &r.base[..12],
                        &r.candidate.candidate_id[..16]
                    ),
                ],
            );
        }
        if mode == "cannot create" {
            fs::write(&opt.worktrees_dir, "file").unwrap();
        }
        opt.dry_run = false;
        let reports = garden(&repo, &opt, &paths, &ctx).unwrap();
        assert_eq!(reports.len(), 2);
        let first = &reports[0];
        for r in &reports {
            assert!(opt.runs_dir.join(&r.run_id).join("run.json").is_file());
        }
        match mode {
            "invalid first" => {
                assert_eq!(first.status, "triage_invalid");
                assert!(first.detail.contains("title"));
                assert!(reports[1].triage.is_some());
            }
            "cannot create" => {
                assert!(reports.iter().all(|r| r.status == "error" && !r.detail.is_empty()))
            }
            _ => {
                assert!(!matches!(first.status.as_str(), "error" | "capacity"));
                assert!(!first.steps.is_empty());
                continue;
            }
        }
        assert!(
            CooldownFile::load(&repo)
                .unwrap()
                .get(&first.candidate.candidate_id, &first.base)
                .is_some()
        );
    }
}

#[test]
fn triage_snippets_use_committed_blobs_and_retries_and_reports_redact_credentials() {
    scenario("filtered", "survived", None, 1, 0);
    scenario("credentials", "discarded", Some(4), 0, 1);
}

#[test]
fn abandoned_slots_are_reaped_while_running_and_reviewed_worktrees_are_preserved() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().join("repo");
    fixture(&root);
    let base = git(&root, &["rev-parse", "HEAD"]);
    let mut trees = vec![];
    for i in 0..3 {
        let id = uuid::Uuid::new_v4();
        let branch = format!("tempest-gardener/{}-000000000000000{i}-{id}", &base[..12]);
        let tree = t.path().join(format!("arch-{id}"));
        git(&root, &["worktree", "add", "-b", &branch, tree.to_str().unwrap()]);
        trees.push(tree);
    }
    let gitdir = |i: usize| {
        std::path::PathBuf::from(
            git(trees[i].as_path(), &["rev-parse", "--absolute-git-dir"]).trim(),
        )
    };
    let owner = fs::File::open(gitdir(1)).unwrap();
    owner.lock().unwrap();
    fs::write(gitdir(2).join("tempest-gardener-survivor.json"), "{}").unwrap();
    let paths = Paths::new(t.path().join("state"));
    let resolver = PathResolver::default();
    let config = AppConfig::default();
    let runner = Runner { mode: "", calls: Default::default() };
    let ctx = AgentContext { config: &config, resolver: &resolver, runner: &runner, secrets: None };
    let opt = GardenOptions {
        runs_dir: t.path().join("runs"),
        worktrees_dir: t.path().join("worktrees"),
        max_candidates: 0,
        dry_run: false,
        html_out: None,
        prepare_cmd: None,
    };
    garden(&root, &opt, &paths, &ctx).unwrap();
    assert!(!trees[0].exists() && trees[1].is_dir() && trees[2].is_dir());
    drop(owner);
    garden(&root, &opt, &paths, &ctx).unwrap();
    assert!(!trees[1].exists() && trees[2].is_dir());
}

#[test]
fn a_policy_not_yet_at_trunk_gives_no_queue() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    fixture(&repo);
    // The policy is in this checkout only: trunk does not have it.
    let text = fs::read_to_string(repo.join(".tempest/architecture.toml")).unwrap();
    git(&repo, &["rm", "-q", ".tempest/architecture.toml"]);
    git(&repo, &["commit", "-qm", "no policy at trunk"]);
    fs::write(repo.join(".tempest/architecture.toml"), text).unwrap();
    let paths = Paths::new(tmp.path().join("state"));
    assert_eq!(queue(&repo, None).unwrap_err(), NO_POLICY_AT_TRUNK);
    assert!(tempest_core::arch::workbench::candidates(&repo, &paths).unwrap().is_none());
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "policy"]);
    assert!(tempest_core::arch::workbench::candidates(&repo, &paths).unwrap().is_some());
}

fn run_triage_json_schema_case(mode: &'static str) {
    struct TriageRunner {
        mode: &'static str,
        seen: Mutex<Vec<Vec<String>>>,
    }
    impl CommandRunner for TriageRunner {
        fn run(&self, inv: &AgentInvocation, cwd: &Path, t: Duration) -> Result<String, String> {
            let prompt = inv.stdin.as_deref().unwrap_or("");
            if !prompt.starts_with("Triage this") {
                return script::Script.run(inv, cwd, t);
            }
            let mut seen = self.seen.lock().unwrap();
            let attempt = seen.len();
            seen.push(inv.command.clone());
            drop(seen);
            match self.mode {
                "structured" => {
                    assert!(inv.command.iter().any(|a| a == "--json-schema"));
                    let payload = json!({
                        "written_intent": {"found": false, "file": null, "line": null, "verbatim_quote": null},
                        "public_or_wire_contract_touched": false,
                        "contract_symbol_or_reason": null,
                        "coincidental": false,
                        "worth_doing_evidence": null,
                        "proposed_move": {
                            "kind": "RouteViaExistingEntrypoint",
                            "title": "Simplify internal dependencies",
                            "non_mechanical_files": ["a/index.ts"]
                        }
                    });
                    Ok(json!({
                        "type": "result",
                        "subtype": "success",
                        "is_error": false,
                        "result": "",
                        "structured_output": payload
                    })
                    .to_string())
                }
                "flag_fallback" => {
                    if inv.command.iter().any(|a| a == "--json-schema") {
                        return Err("error: unknown option '--json-schema'".into());
                    }
                    script::Script.run(inv, cwd, t)
                }
                "effort_fallback_keeps_tools" => {
                    if inv.command.iter().any(|a| a == "--json-schema") {
                        return Err("error: unknown option '--json-schema'".into());
                    }
                    if inv.command.iter().any(|a| a == "--effort") {
                        return Err("error: unknown option '--effort'".into());
                    }
                    if attempt == 2 {
                        // First successful ReadOnlyFast call returns prose without JSON.
                        return Ok("No JSON here".into());
                    }
                    // SingleTurn retry must preserve --tools "" even when --effort was stripped.
                    let tools_pos = inv.command.iter().position(|a| a == "--tools");
                    assert_eq!(
                        tools_pos.and_then(|i| inv.command.get(i + 1)).map(String::as_str),
                        Some(""),
                        "SingleTurn retry lost --tools \"\": {:?}",
                        inv.command
                    );
                    assert!(inv.command.iter().any(|a| a == "--strict-mcp-config"));
                    assert!(inv.command.iter().any(|a| a == "--no-session-persistence"));
                    script::Script.run(inv, cwd, t)
                }
                "incomplete_retry" => {
                    if attempt == 0 {
                        // Missing written_intent.found and proposed_move must not be accepted as a dismissal.
                        return Ok(json!({
                            "written_intent": {},
                            "public_or_wire_contract_touched": false,
                            "coincidental": false
                        })
                        .to_string());
                    }
                    script::Script.run(inv, cwd, t)
                }
                "missing_found_retry" => {
                    if attempt == 0 {
                        // Missing written_intent.found with a valid quote must not default to false and proceed.
                        return Ok(json!({
                            "written_intent": {"file": "ADR.md", "line": 1, "verbatim_quote": script::QUOTE},
                            "public_or_wire_contract_touched": false,
                            "contract_symbol_or_reason": "",
                            "coincidental": false,
                            "proposed_move": {
                                "kind": "RouteViaExistingEntrypoint",
                                "title": "Simplify internal dependencies",
                                "non_mechanical_files": ["a/index.ts"]
                            },
                            "worth_doing_evidence": []
                        })
                        .to_string());
                    }
                    script::Script.run(inv, cwd, t)
                }
                "prose_retry" | "structured_retry_err" => {
                    if attempt == 0 {
                        if self.mode == "structured_retry_err" {
                            // Simulates ProcessRunner converting a nonzero Claude exit with
                            // subtype error_max_structured_output_retries into Err.
                            return Err(
                                "The agent reported an error: error_max_structured_output_retries"
                                    .into(),
                            );
                        }
                        // First attempt returns prose with no JSON object.
                        return Ok(json!({
                            "type": "result",
                            "subtype": "success",
                            "is_error": false,
                            "result": "I inspected the file and found no changes needed."
                        })
                        .to_string());
                    }
                    // Retry runs in SingleTurn mode (--tools "").
                    let tools_pos = inv.command.iter().position(|a| a == "--tools");
                    assert_eq!(
                        tools_pos.and_then(|i| inv.command.get(i + 1)).map(String::as_str),
                        Some("")
                    );
                    script::Script.run(inv, cwd, t)
                }
                _ => unreachable!(),
            }
        }
    }

    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    fixture(&repo);
    let options = GardenOptions {
        runs_dir: tmp.path().join("runs"),
        worktrees_dir: tmp.path().join("worktrees"),
        max_candidates: 1,
        dry_run: false,
        html_out: None,
        prepare_cmd: None,
    };
    let paths = Paths::new(tmp.path().join("state"));
    let config = AppConfig {
        claude_path: Some("/usr/bin/true".into()),
        codex_path: Some("/usr/bin/false".into()),
        ..Default::default()
    };
    let runner = TriageRunner { mode, seen: Default::default() };
    let resolver = PathResolver::default();
    let ctx = AgentContext { config: &config, resolver: &resolver, runner: &runner, secrets: None };
    let reports = garden(&repo, &options, &paths, &ctx).unwrap();
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].status, "survived", "{mode}: {}", reports[0].detail);
    let seen = runner.seen.lock().unwrap();
    match mode {
        "structured" => assert_eq!(seen.len(), 1),
        "effort_fallback_keeps_tools" => assert_eq!(seen.len(), 6, "{mode}: {seen:?}"),
        _ => assert_eq!(seen.len(), 2, "{mode}: {seen:?}"),
    }
}

#[test]
fn triage_json_schema_structured_and_flag_fallback() {
    run_triage_json_schema_case("structured");
    run_triage_json_schema_case("flag_fallback");
}

#[test]
fn triage_json_schema_effort_fallback_and_incomplete_retry() {
    run_triage_json_schema_case("effort_fallback_keeps_tools");
    run_triage_json_schema_case("incomplete_retry");
}

#[test]
fn triage_json_schema_missing_found_prose_and_structured_retry_err() {
    run_triage_json_schema_case("missing_found_retry");
    run_triage_json_schema_case("prose_retry");
    run_triage_json_schema_case("structured_retry_err");
}

#[test]
fn triage_classifies_null_move_by_intent_contract_or_drop_reason() {
    struct NullMoveRunner {
        mode: &'static str,
    }
    impl CommandRunner for NullMoveRunner {
        fn run(&self, inv: &AgentInvocation, _: &Path, _: Duration) -> Result<String, String> {
            assert!(inv.stdin.as_deref().unwrap_or("").starts_with("Triage this"));
            let reply = match self.mode {
                "intentional_null" => json!({
                    "written_intent": {
                        "found": true,
                        "file": "ADR.md",
                        "line": "1",
                        "verbatim_quote": "Keep api_token=private-one for compatibility."
                    },
                    "public_or_wire_contract_touched": false,
                    "contract_symbol_or_reason": "",
                    "proposed_move": null,
                    "coincidental": false,
                    "worth_doing_evidence": []
                }),
                "contract_null" => json!({
                    "written_intent": {"found": false, "file": "", "line": 0, "verbatim_quote": ""},
                    "public_or_wire_contract_touched": true,
                    "contract_symbol_or_reason": "Preserve api_token=private-one in public contract",
                    "proposed_move": null,
                    "coincidental": false,
                    "worth_doing_evidence": []
                }),
                "no_move" => json!({
                    "written_intent": {"found": false, "file": "", "line": 0, "verbatim_quote": ""},
                    "public_or_wire_contract_touched": false,
                    "contract_symbol_or_reason": "",
                    "proposed_move": null,
                    "coincidental": false,
                    "worth_doing_evidence": []
                }),
                "redacted_drop" => json!({
                    "written_intent": {"found": false, "file": "", "line": 0, "verbatim_quote": ""},
                    "public_or_wire_contract_touched": false,
                    "contract_symbol_or_reason": "Cannot safely move api_to\u{001b}[31mken\u{001b}[0m=private-one",
                    "proposed_move": null,
                    "coincidental": false,
                    "worth_doing_evidence": []
                }),
                "coincidental" => json!({
                    "written_intent": {"found": false, "file": "", "line": 0, "verbatim_quote": ""},
                    "public_or_wire_contract_touched": false,
                    "contract_symbol_or_reason": "",
                    "proposed_move": null,
                    "coincidental": true,
                    "worth_doing_evidence": []
                }),
                _ => unreachable!(),
            };
            Ok(reply.to_string())
        }
    }

    for (mode, expected_status, expected_detail) in [
        ("intentional_null", "SkipIntentional", "Keep api_token=… for compatibility."),
        ("contract_null", "DeferredContractOrSize", "Preserve api_token=… in public contract"),
        ("no_move", "Drop", "No behavior-preserving move proposed"),
        ("redacted_drop", "Drop", "Cannot safely move api_token=…"),
        ("coincidental", "Drop", "Coincidental co-change"),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        fixture(&repo);
        if mode == "intentional_null" {
            fs::write(repo.join("ADR.md"), "Keep api_token=private-one for compatibility.\n")
                .unwrap();
            git(&repo, &["add", "ADR.md"]);
            git(&repo, &["commit", "-qm", "add adr"]);
        }
        let options = GardenOptions {
            runs_dir: tmp.path().join("runs"),
            worktrees_dir: tmp.path().join("worktrees"),
            max_candidates: 1,
            dry_run: false,
            html_out: None,
            prepare_cmd: None,
        };
        let paths = Paths::new(tmp.path().join("state"));
        let config = AppConfig {
            claude_path: Some("/usr/bin/true".into()),
            codex_path: Some("/usr/bin/false".into()),
            ..Default::default()
        };
        let runner = NullMoveRunner { mode };
        let resolver = PathResolver::default();
        let ctx =
            AgentContext { config: &config, resolver: &resolver, runner: &runner, secrets: None };
        let reports = garden(&repo, &options, &paths, &ctx).unwrap();
        assert_eq!(reports.len(), 1);
        let r = &reports[0];
        assert_eq!(r.status, expected_status, "{mode}: {}", r.detail);
        assert_eq!(r.detail, expected_detail, "{mode}");
        if matches!(mode, "intentional_null" | "contract_null" | "redacted_drop") {
            let saved =
                fs::read_to_string(options.runs_dir.join(&r.run_id).join("run.json")).unwrap();
            let cli_json = serde_json::to_string(r).unwrap();
            for serialized in [&saved, &cli_json] {
                assert!(!serialized.contains("private-one"), "{mode}: leaked in {serialized}");
                assert!(serialized.contains("api_token=…"), "{mode}: missing redaction");
            }
        }
        let cooldown = CooldownFile::load(&repo).unwrap();
        let entry = cooldown.get(&r.candidate.candidate_id, &r.candidate.files_hash).unwrap();
        match mode {
            "intentional_null" => {
                assert!(matches!(
                    entry.status,
                    tempest_core::arch::config::CooldownStatus::Intentional
                ));
                assert_eq!(entry.quote_text, "Keep api_token=… for compatibility.");
            }
            "contract_null" => {
                assert!(matches!(
                    entry.status,
                    tempest_core::arch::config::CooldownStatus::Deferred
                ));
                // A second sweep skips the cooled-down deferred candidate instead of re-triaging it.
                assert!(garden(&repo, &options, &paths, &ctx).unwrap().is_empty());
            }
            _ => {
                assert!(matches!(
                    entry.status,
                    tempest_core::arch::config::CooldownStatus::Dismissed
                ));
            }
        }
    }
}

#[test]
fn failed_prepare_script_redacts_signed_and_password_urls_in_report() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    fixture(&repo);
    let options = GardenOptions {
        runs_dir: tmp.path().join("runs"),
        worktrees_dir: tmp.path().join("worktrees"),
        max_candidates: 1,
        dry_run: false,
        html_out: None,
        prepare_cmd: Some(
            "echo 'download failed: https://example.com/file?X-Amz-Signature=abcdef123456' >&2; \
             echo 'clone failed: https://user:secret-pass@host/repo.git'; exit 1"
                .into(),
        ),
    };
    let paths = Paths::new(tmp.path().join("state"));
    let config = AppConfig {
        claude_path: Some("/usr/bin/true".into()),
        codex_path: Some("/usr/bin/false".into()),
        ..Default::default()
    };
    let runner = Runner { mode: "", calls: Default::default() };
    let resolver = PathResolver::default();
    let ctx = AgentContext { config: &config, resolver: &resolver, runner: &runner, secrets: None };
    let reports = garden(&repo, &options, &paths, &ctx).unwrap();
    assert_eq!(reports.len(), 1);
    let r = &reports[0];
    assert_eq!(r.status, "discarded");
    let saved = fs::read_to_string(options.runs_dir.join(&r.run_id).join("run.json")).unwrap();
    for text in [&r.detail, &saved] {
        assert!(!text.contains("abcdef123456"), "leaked signature in: {text}");
        assert!(!text.contains("secret-pass"), "leaked password in: {text}");
        assert!(text.contains("https://example.com/file?…"), "missing redacted query in: {text}");
        assert!(text.contains("https://…@host/repo.git"), "missing redacted userinfo in: {text}");
    }
}

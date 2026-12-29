//! Offline regression and compatibility tests for Change Review explanation
//! integrity (standalone harm explanations without peer IDs) and informational
//! citation provenance.

use std::collections::{HashMap, HashSet};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::Path;
use std::sync::OnceLock;
use std::time::Duration;

use serde_json::{Value, json};
use tempest_core::change_review::decide::{
    Sources, contains_finding_id_token, settle, standalone_harm_why,
};
use tempest_core::change_review::scope::ChangeScope;
use tempest_core::change_review::{
    Cause, Check, CitationProvenance, Consequence, Finding, Harm, Holds, Intent, Origin,
    ReviewReport, ReviewRequest, Severity, Tier, Trigger, WithheldAs, load_report, page, progress,
    prompt, run_review, save_report,
};
use tempest_core::config::{AppConfig, PathResolver, Paths};
use tempest_core::pr::understanding::{AgentContext, AgentInvocation, CommandRunner};

fn sh(dir: &Path, script: &str) {
    let status = std::process::Command::new("sh")
        .arg("-c")
        .arg(script)
        .current_dir(dir)
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.com")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.com")
        .status()
        .unwrap();
    assert!(status.success(), "{script}");
}

fn copy_dir_all(src: &Path, dst: &Path) {
    std::fs::create_dir_all(dst).unwrap();
    for entry in std::fs::read_dir(src).unwrap() {
        let entry = entry.unwrap();
        let kind = match entry.file_type() {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            kind => kind.unwrap(),
        };
        let target = dst.join(entry.file_name());
        if kind.is_symlink() {
            if let Ok(link) = std::fs::read_link(entry.path()) {
                #[cfg(unix)]
                let _ = std::os::unix::fs::symlink(link, &target);
            }
        } else if kind.is_dir() {
            copy_dir_all(&entry.path(), &target);
        } else {
            match std::fs::copy(entry.path(), target) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                copied => {
                    copied.unwrap();
                }
            }
        }
    }
}

/// Scratch repository mirroring `scope::tests::repository`: branch `work` edits
/// `src/lib.rs`, adds `src/new.rs`, and leaves an uncommitted edit on line 3.
fn repository() -> tempfile::TempDir {
    static TEMPLATE: OnceLock<tempfile::TempDir> = OnceLock::new();
    let src = TEMPLATE
        .get_or_init(|| {
            let dir = tempfile::tempdir().unwrap();
            let lines: String = (1..=40).map(|n| format!("line {n}\n")).collect();
            std::fs::create_dir_all(dir.path().join("src")).unwrap();
            std::fs::write(dir.path().join("src/lib.rs"), &lines).unwrap();
            std::fs::write(
                dir.path().join("CLAUDE.md"),
                "Every change adds a changelog entry.\n",
            )
            .unwrap();
            sh(
                dir.path(),
                "git init -q -b main && git config gc.auto 0 && git config maintenance.auto false && git config core.fsmonitor false && git add -A && git commit -q -m base",
            );
            sh(dir.path(), "git checkout -q -b work");
            std::fs::write(
                dir.path().join("src/lib.rs"),
                lines.replace("line 20\n", "line twenty\n"),
            )
            .unwrap();
            std::fs::write(dir.path().join("src/new.rs"), "fn new() {}\n").unwrap();
            sh(dir.path(), "git add -A && git commit -q -m change");
            let edited = std::fs::read_to_string(dir.path().join("src/lib.rs")).unwrap();
            std::fs::write(
                dir.path().join("src/lib.rs"),
                edited.replace("line 3\n", "line three\n"),
            )
            .unwrap();
            dir
        })
        .path();
    let dir = tempfile::tempdir().unwrap();
    copy_dir_all(src, dir.path());
    dir
}

fn scope(dir: &Path) -> ChangeScope {
    ChangeScope::collect(dir, Path::new("git"), None).unwrap()
}

struct MockAgents {
    dir: tempfile::TempDir,
    resolver: PathResolver,
    config: AppConfig,
}

fn stand_in_search_path(bin: &Path) -> String {
    let git = std::env::var_os("PATH")
        .into_iter()
        .flat_map(|path| std::env::split_paths(&path).collect::<Vec<_>>())
        .map(|dir| dir.join("git"))
        .find(|path| path.is_file())
        .expect("git must be on PATH");
    symlink(git, bin.join("git")).unwrap();
    bin.to_string_lossy().into_owned()
}

impl MockAgents {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("bin")).unwrap();
        let search = stand_in_search_path(&dir.path().join("bin"));
        Self { resolver: PathResolver::with_search_path(search), config: AppConfig::default(), dir }
    }

    fn paths(&self) -> Paths {
        Paths::new(self.dir.path().join("data"))
    }

    fn install(&self, name: &str, review: &Value, pairing: &Value) {
        let root = self.dir.path().display().to_string();
        std::fs::write(format!("{root}/{name}.review"), review.to_string()).unwrap();
        std::fs::write(format!("{root}/{name}.pairing"), pairing.to_string()).unwrap();
        for kind in ["check", "reading", "harm", "focused", "standing"] {
            let path = format!("{root}/{name}.{kind}");
            if !Path::new(&path).exists() {
                std::fs::write(path, json!({ "findings": [] }).to_string()).unwrap();
            }
        }
        let bin = self.dir.path().join("bin").join(name);
        if !bin.exists() {
            std::fs::write(&bin, "#!/bin/sh\nexit 0\n").unwrap();
            std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
    }

    fn write_reply(&self, name: &str, kind: &str, reply: &Value) {
        let root = self.dir.path().display();
        std::fs::write(format!("{root}/{name}.{kind}"), reply.to_string()).unwrap();
    }

    fn read(&self, file: &str) -> String {
        std::fs::read_to_string(self.dir.path().join(file)).unwrap_or_default()
    }

    fn review(&self, worktree: &Path, request: &ReviewRequest<'_>) -> Result<ReviewReport, String> {
        self.review_again(worktree, &ReviewRequest { full: true, ..request.clone() })
    }

    fn review_again(
        &self,
        worktree: &Path,
        request: &ReviewRequest<'_>,
    ) -> Result<ReviewReport, String> {
        let context = AgentContext {
            config: &self.config,
            resolver: &self.resolver,
            secrets: None,
            runner: self,
        };
        run_review(&context, &self.paths(), worktree, request)
    }
}

impl CommandRunner for MockAgents {
    fn run(
        &self,
        invocation: &AgentInvocation,
        _cwd: &Path,
        _timeout: Duration,
    ) -> Result<String, String> {
        let name = Path::new(&invocation.command[0])
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| "missing agent binary".to_owned())?;
        let prompt = invocation.stdin.as_deref().unwrap_or("");
        let root = self.dir.path();
        let reply_file = if prompt.starts_with("Two reviewers reviewed") {
            format!("{name}.pairing")
        } else if prompt.starts_with("You are doing one focused pass") {
            format!("{name}.focused")
        } else if prompt.starts_with("You are deciding which review findings") {
            format!("{name}.check")
        } else if prompt.starts_with("You are helping order") {
            std::fs::write(root.join(format!("{name}.harm-prompt")), prompt).unwrap();
            format!("{name}.harm")
        } else if prompt.starts_with("You are checking whether an edit") {
            format!("{name}.standing")
        } else if prompt.starts_with("You are helping decide which review findings") {
            format!("{name}.reading")
        } else {
            format!("{name}.review")
        };
        std::fs::read_to_string(root.join(&reply_file)).map_err(|error| {
            format!("{} exited with code 1: {error}", invocation.agent.display_name())
        })
    }
}

fn raw_finding(title: &str, file: &str, line: usize, evidence: &str) -> Value {
    json!({
        "title": title,
        "file": file,
        "line": line,
        "caused_by_file": file,
        "caused_by_line": line,
        "failure_scenario": format!("{title}: concrete failure on reachable input."),
        "consequence": "wrong_result",
        "trigger": "normal_use",
        "origin": "introduced",
        "evidence": evidence,
        "rule": "",
        "security": false
    })
}

fn sample_finding(id: &str) -> Finding {
    Finding {
        architecture: false,
        id: id.to_owned(),
        tier: Tier::Ask,
        severity: Severity::Major,
        title: "Sample".to_owned(),
        file: "src/lib.rs".to_owned(),
        line: 20,
        failure_scenario: "Reachable input skips check.".to_owned(),
        consequence: Consequence::WrongResult,
        trigger: Trigger::NormalUse,
        origin: Origin::Introduced,
        evidence: "line twenty".to_owned(),
        rule: String::new(),
        security: false,
        focused: false,
        reviewers: vec!["Claude".to_owned()],
        corroborated: false,
        grounded: true,
        why: String::new(),
        withheld_as: None,
        check: None,
        carried: None,
    }
}

#[test]
fn harm_prompt_uses_standalone_wording_and_preserves_realistic_trigger_without_altering_other_prompts()
 {
    let repo = repository();
    let sc = scope(repo.path());
    let f = sample_finding("F1");

    let harm = prompt::harm_prompt(&sc, &[(&f, "Traced it.")]);
    assert!(harm.starts_with("You are helping order"), "{harm}");
    assert!(
        harm.contains(
            "Write each explanation so it stands on its own. Describe the concrete harm and how it occurs, even if another item overlaps. Never cite or compare another finding or mention finding IDs in the explanation. Use each supplied key only in the key field."
        ),
        "{harm}"
    );
    assert!(harm.contains("realistic, reachable trigger"), "{harm}");
    assert!(harm.contains("1. `harm`: what the worst realistic outcome is."), "{harm}");
    assert!(harm.contains("2. `reach`:"), "{harm}");

    // Unrelated prompts stay untouched.
    let review = prompt::review_prompt(&sc, Some("Spell out numbers."));
    let check = prompt::check_prompt(&sc, None, Some("Spell out numbers."), &[&f]);
    let reading = prompt::reading_prompt(&sc, Some("Spell out numbers."), &[&f]);
    let route = prompt::route_check_prompt(&sc, Some("Spell out numbers."), &[&f]);
    for other in [review, check, reading, route] {
        assert!(!other.contains("Never cite or compare another finding"), "{other}");
    }
}

#[test]
fn peer_id_safeguard_strips_finding_ids_and_markdown_emphasis_while_preserving_normal_and_identifier_text()
 {
    // Peer IDs in varied punctuation, casing, and Markdown emphasis are omitted without rewriting.
    for leaky in [
        "Same leak as F10.",
        "See f2 for the root cause.",
        "Duplicates (F1) and (F3).",
        "Overlaps with `F12` in this batch.",
        "F4/F5 both expose credentials.",
        "Same as #F01.",
        "Same data loss as _F2_.",
        "Matches __f10__ in this report.",
        // Standalone literal F-key is conservatively omitted rather than rewritten.
        "Pressing F2 renames files without confirmation.",
    ] {
        assert!(contains_finding_id_token(leaky), "expected ID match in {leaky:?}");
        assert_eq!(standalone_harm_why(leaky), "", "expected omission for {leaky:?}");
    }

    // Normal prose and compound code/hex/snake_case identifiers survive untouched.
    for safe in [
        "Unredacted API tokens are written to stderr when a request times out.",
        "Reads F10_KEY and _F10_KEY from the process environment without redaction.",
        "Sentinel byte 0xF2 truncates persisted records on reload.",
        "Helper foo_f1(), foo_f1_(), and utf8_f2_mode bypass the boundary check.",
        "Flag F-12 disables certificate verification on startup.",
        "Identifier F1a is dropped before persisting state.",
    ] {
        assert!(!contains_finding_id_token(safe), "unexpected ID match in {safe:?}");
        assert_eq!(standalone_harm_why(safe), safe);
    }
}

#[test]
fn swapping_order_omits_peer_id_harm_why_while_preserving_ranking_decision_and_outputs() {
    let repo = repository();
    let agents = MockAgents::new();
    let review_json = json!({
        "summary": "Reviewed diff.",
        "findings": [
            raw_finding("Alpha error", "src/lib.rs", 3, "line three"),
            raw_finding("Beta leak", "src/lib.rs", 20, "line twenty"),
        ]
    });
    let pairs = json!({ "pairs": [{ "a": "A1", "b": "B1" }, { "a": "A2", "b": "B2" }] });
    agents.install("claude", &review_json, &pairs);
    // Both become Ask first via new_path; before harm sorting, Alpha is F1 and Beta is F2.
    agents.write_reply(
        "claude",
        "check",
        &json!({
            "findings": [
                { "key": "F1", "holds": "yes", "cause": "new_path", "intent": "none", "why": "Alpha traced." },
                { "key": "F2", "holds": "yes", "cause": "new_path", "intent": "none", "why": "Beta traced." },
            ]
        }),
    );
    // Beta (initially F2) is rated serious and leaks a peer reference to F1 (Alpha).
    // Sorting moves Beta to F1 and Alpha to F2.
    agents.write_reply(
        "claude",
        "harm",
        &json!({
            "findings": [
                { "key": "F1", "harm": "limited", "reach": "ordinary", "because": "Only changes a message." },
                { "key": "F2", "harm": "serious", "reach": "ordinary", "because": "Same credential leak as F1." },
            ]
        }),
    );

    let report = agents.review(repo.path(), &ReviewRequest::default()).unwrap();
    let harm_prompt = agents.read("claude.harm-prompt");
    assert!(harm_prompt.contains("Never cite or compare another finding"), "{harm_prompt}");

    // Beta moved ahead of Alpha and took id F1; Alpha became F2.
    assert_eq!(report.findings.len(), 2);
    assert_eq!(
        (report.findings[0].id.as_str(), report.findings[0].title.as_str()),
        ("F1", "Beta leak")
    );
    assert_eq!(
        (report.findings[1].id.as_str(), report.findings[1].title.as_str()),
        ("F2", "Alpha error")
    );

    // Beta keeps tier, severity, harm rating, claim, evidence, and check.why; only harm_why is omitted.
    let beta = &report.findings[0];
    assert_eq!((beta.tier, beta.severity), (Tier::Ask, Severity::Major));
    assert_eq!(beta.evidence, "line twenty");
    assert!(beta.failure_scenario.contains("Beta leak"));
    let beta_check = beta.check.as_ref().unwrap();
    assert_eq!(beta_check.harm, Harm::Serious);
    assert_eq!(beta_check.harm_why, "");
    assert_eq!(beta_check.why, "Beta traced.");

    // Alpha's normal standalone harm explanation is preserved.
    let alpha_check = report.findings[1].check.as_ref().unwrap();
    assert_eq!(alpha_check.harm, Harm::Limited);
    assert_eq!(alpha_check.harm_why, "Only changes a message.");

    // Rendered Markdown shows "Serious if left" cleanly with no dangling colon or stale ID.
    let md = page::report_markdown(&report);
    assert!(md.contains("Serious if left\n"), "{md}");
    assert!(!md.contains("Serious if left:"), "{md}");
    assert!(!md.contains("Same credential leak"), "{md}");
    assert_eq!(page::serious_if_left(beta_check).as_deref(), Some("Serious if left"));
}

#[test]
fn carried_findings_in_rereview_strip_legacy_peer_ids_and_keep_standalone_explanations() {
    let repo = repository();
    let agents = MockAgents::new();
    let review_json = json!({
        "summary": "Round 1.",
        "findings": [
            raw_finding("Legacy Ask with ref", "src/lib.rs", 20, "line twenty"),
            raw_finding("Standalone Ask", "src/lib.rs", 3, "line three"),
            {
                "title": "Legacy Follow-up with ref",
                "file": "src/lib.rs",
                "line": 35,
                "caused_by_file": "src/lib.rs",
                "caused_by_line": 35,
                "failure_scenario": "Pre-existing leak.",
                "consequence": "secret_leak",
                "trigger": "normal_use",
                "origin": "pre_existing",
                "evidence": "line 35",
                "rule": "",
                "security": true
            }
        ]
    });
    let pairs = json!({
        "pairs": [
            { "a": "A1", "b": "B1" },
            { "a": "A2", "b": "B2" },
            { "a": "A3", "b": "B3" },
        ]
    });
    agents.install("claude", &review_json, &pairs);
    agents.write_reply(
        "claude",
        "check",
        &json!({
            "findings": [
                { "key": "F1", "holds": "yes", "cause": "new_path", "intent": "none", "why": "First ask." },
                { "key": "F2", "holds": "yes", "cause": "new_path", "intent": "none", "why": "Second ask." },
                { "key": "F3", "holds": "yes", "cause": "before", "intent": "none", "why": "Older secret leak." },
            ]
        }),
    );
    agents.write_reply(
        "claude",
        "harm",
        &json!({
            "findings": [
                { "key": "F1", "harm": "serious", "because": "Standalone explanation: clears user files." },
                { "key": "F2", "harm": "serious", "because": "Token leak via helper_f1_path." },
                { "key": "F3", "harm": "serious", "because": "Old token leaks to logs." },
            ]
        }),
    );

    // Run round 1, then simulate a legacy saved report on disk containing stale peer IDs
    // in `harmWhy` (as created by earlier Tempest builds before this safeguard).
    let mut round1 = agents.review(repo.path(), &ReviewRequest::default()).unwrap();
    assert_eq!(round1.findings.len(), 3);
    for f in &mut round1.findings {
        if f.title == "Legacy Ask with ref" {
            f.check.as_mut().unwrap().harm_why = "Same exposure as F10.".to_owned();
        } else if f.title == "Legacy Follow-up with ref" {
            assert_eq!(f.tier, Tier::FollowUp);
            f.check.as_mut().unwrap().harm_why = "Duplicates f2 on disk.".to_owned();
        }
    }
    save_report(&agents.paths(), &round1).unwrap();

    // Edit src/new.rs (leaving src/lib.rs untouched so earlier findings carry unchanged)
    // and have round 2 report a new Fix finding so IDs renumber.
    std::fs::write(repo.path().join("src/new.rs"), "fn new() { let x = 1; }\n").unwrap();
    let round2_review = json!({
        "summary": "Round 2.",
        "findings": [raw_finding("New fix defect", "src/new.rs", 1, "let x = 1;")]
    });
    agents.install("claude", &round2_review, &json!({ "pairs": [{ "a": "A1", "b": "B1" }] }));
    agents.write_reply(
        "claude",
        "check",
        &json!({
            "findings": [
                { "key": "F1", "holds": "yes", "cause": "change", "intent": "none", "since_review": "edit", "why": "Edit broke it." }
            ]
        }),
    );

    let round2 = agents.review_again(repo.path(), &ReviewRequest::default()).unwrap();
    assert!(round2.round.as_ref().unwrap().is_rereview());

    // F1 is now the new Fix finding; carried findings shifted to F2, F3, F4.
    assert_eq!((round2.findings[0].id.as_str(), round2.findings[0].tier), ("F1", Tier::Fix));

    let legacy_ask = round2.findings.iter().find(|f| f.title == "Legacy Ask with ref").unwrap();
    assert_eq!(legacy_ask.tier, Tier::Ask);
    assert!(legacy_ask.carried.is_some());
    assert_eq!(legacy_ask.check.as_ref().unwrap().harm, Harm::Serious);
    assert_eq!(legacy_ask.check.as_ref().unwrap().harm_why, "");

    let standalone_ask = round2.findings.iter().find(|f| f.title == "Standalone Ask").unwrap();
    assert_eq!(standalone_ask.tier, Tier::Ask);
    assert!(standalone_ask.carried.is_some());
    assert_eq!(standalone_ask.check.as_ref().unwrap().harm, Harm::Serious);
    assert!(!standalone_ask.check.as_ref().unwrap().harm_why.is_empty());

    let legacy_fu =
        round2.findings.iter().find(|f| f.title == "Legacy Follow-up with ref").unwrap();
    assert_eq!(legacy_fu.tier, Tier::FollowUp);
    assert!(legacy_fu.carried.is_some());
    assert_eq!(legacy_fu.check.as_ref().unwrap().harm, Harm::Serious);
    assert_eq!(legacy_fu.check.as_ref().unwrap().harm_why, "");

    let md = page::report_markdown(&round2);
    assert!(!md.contains("Same exposure as F10"), "{md}");
    assert!(!md.contains("Duplicates f2"), "{md}");
    assert!(md.contains("Serious if left\n"), "{md}");
}

#[test]
fn citation_provenance_distinguishes_request_base_removed_moves_reviewed_only_and_boundaries() {
    let repo = repository();
    let root = repo.path();
    let external_dir = tempfile::tempdir().unwrap();
    let external_file = external_dir.path().join("research.md");
    std::fs::write(&external_file, "External research quote that must never be followed.\n")
        .unwrap();

    // Commit base files covering: kept base text, removed text, renamed file, moved text, and deleted file.
    sh(root, "git checkout -q -f main");
    std::fs::write(
        root.join("src/kept.rs"),
        "// Existing base contract: preserve literal spacing.\nfn kept() {}\n",
    )
    .unwrap();
    std::fs::write(
        root.join("src/removed_comment.rs"),
        "// Legacy comment removed in this branch.\nfn keep_fn() {}\n",
    )
    .unwrap();
    std::fs::write(
        root.join("src/before_rename.rs"),
        "// Renamed module keeps this exact base rationale.\nfn alpha() { let a = 1; let b = 2; let c = 3; }\n",
    )
    .unwrap();
    std::fs::write(
        root.join("src/move_src.rs"),
        "// Moved rationale cut from original module.\nfn still_here() {}\n",
    )
    .unwrap();
    std::fs::write(
        root.join("src/deleted_doc.md"),
        "Deleted base documentation explaining why fallback exists.\n",
    )
    .unwrap();
    sh(root, "git add -A && git commit -q -m add_base_cases");

    sh(root, "git checkout -q -b provenance-work");
    std::fs::write(
        root.join("src/kept.rs"),
        "// Existing base contract: preserve literal spacing.\n// Newly written comment only at reviewed path.\nfn kept() {}\n",
    )
    .unwrap();
    std::fs::write(root.join("src/removed_comment.rs"), "fn keep_fn() { let x = 1; }\n").unwrap();
    sh(root, "git mv src/before_rename.rs src/after_rename.rs");
    std::fs::write(root.join("src/move_src.rs"), "fn still_here() {}\n").unwrap();
    std::fs::write(
        root.join("src/move_dst.rs"),
        "// Moved rationale cut from original module.\nfn moved_here() {}\n",
    )
    .unwrap();
    sh(root, "git rm -q src/deleted_doc.md");
    std::fs::write(
        root.join("src/brand_new.rs"),
        "// Brand new behavior note present only in reviewed file.\nfn brand_new() {}\n",
    )
    .unwrap();
    // Escaping file symlink and escaping directory symlink to verify worktree boundary.
    symlink(&external_file, root.join("src/escape_link.md")).unwrap();
    symlink(external_dir.path(), root.join("src/escape_dir")).unwrap();
    sh(
        root,
        "git add src/kept.rs src/removed_comment.rs src/move_src.rs src/move_dst.rs src/brand_new.rs",
    );

    let sc = scope(root);
    let git = Path::new("git");
    let mut sources = Sources::new(&sc);
    let req = Some("Preserve literal spacing for legacy readers.");

    // 1. Request: verified, unverified, unavailable.
    assert_eq!(
        sources.verify_citation(
            Some(git),
            "request",
            "Preserve literal spacing for legacy readers.",
            req
        ),
        (true, CitationProvenance::Request)
    );
    assert_eq!(
        sources.verify_citation(Some(git), "request", "This sentence is not in the request.", req),
        (false, CitationProvenance::Unverified)
    );
    assert_eq!(
        sources.verify_citation(
            Some(git),
            "request",
            "Preserve literal spacing for legacy readers.",
            None
        ),
        (false, CitationProvenance::Unavailable)
    );

    // 2. Base text still present in reviewed version.
    assert_eq!(
        sources.verify_citation(
            Some(git),
            "src/kept.rs:1",
            "Existing base contract: preserve literal spacing.",
            req
        ),
        (true, CitationProvenance::Base)
    );

    // 3. Text only found in the reviewed version at the cited path.
    assert_eq!(
        sources.verify_citation(
            Some(git),
            "src/kept.rs:2",
            "Newly written comment only at reviewed path.",
            req
        ),
        (true, CitationProvenance::ReviewedOnly)
    );
    assert_eq!(
        sources.verify_citation(
            Some(git),
            "src/brand_new.rs:1",
            "Brand new behavior note present only in reviewed file.",
            req
        ),
        (true, CitationProvenance::ReviewedOnly)
    );

    // 4. Removed text (modified file + deleted file): verified via diff rows, marked BaseRemoved.
    assert_eq!(
        sources.verify_citation(
            Some(git),
            "src/removed_comment.rs:1",
            "Legacy comment removed in this branch.",
            req
        ),
        (true, CitationProvenance::BaseRemoved)
    );
    assert_eq!(
        sources.verify_citation(
            Some(git),
            "src/deleted_doc.md:1",
            "Deleted base documentation explaining why fallback exists.",
            req
        ),
        (true, CitationProvenance::BaseRemoved)
    );

    // 5. Moves: whole-file rename (`git mv`) and contiguous cross-file cut/paste move -> Base.
    assert_eq!(
        sources.verify_citation(
            Some(git),
            "src/after_rename.rs:1",
            "Renamed module keeps this exact base rationale.",
            req
        ),
        (true, CitationProvenance::Base)
    );
    assert_eq!(
        sources.verify_citation(
            Some(git),
            "src/move_dst.rs:1",
            "Moved rationale cut from original module.",
            req
        ),
        (true, CitationProvenance::Base)
    );

    // 6. Unavailable base data: never mislabels as ReviewedOnly.
    assert_eq!(
        sources.verify_citation(
            None,
            "src/brand_new.rs:1",
            "Brand new behavior note present only in reviewed file.",
            req
        ),
        (true, CitationProvenance::BaseUnavailable)
    );
    let mut missing_base_scope = sc.clone();
    missing_base_scope.base = "deadbeefdeadbeefdeadbeefdeadbeefdeadbeef".to_owned();
    let mut missing_base_sources = Sources::new(&missing_base_scope);
    assert_eq!(
        missing_base_sources.verify_citation(
            Some(git),
            "src/brand_new.rs:1",
            "Brand new behavior note present only in reviewed file.",
            req
        ),
        (true, CitationProvenance::BaseUnavailable)
    );

    // 7. Worktree safety boundaries: external paths, traversal, missing relative paths, and symlinks are Unavailable.
    let ext_source = format!("{}:1", external_file.display());
    assert_eq!(
        sources.verify_citation(
            Some(git),
            &ext_source,
            "External research quote that must never be followed.",
            req
        ),
        (false, CitationProvenance::Unavailable)
    );
    assert_eq!(
        sources.verify_citation(
            Some(git),
            "../outside/research.md:1",
            "External research quote that must never be followed.",
            req
        ),
        (false, CitationProvenance::Unavailable)
    );
    assert_eq!(
        sources.verify_citation(
            Some(git),
            "research/evidence-audit.md:10",
            "External research quote that must never be followed.",
            req
        ),
        (false, CitationProvenance::Unavailable)
    );
    assert_eq!(
        sources.verify_citation(
            Some(git),
            "src/escape_link.md:1",
            "External research quote that must never be followed.",
            req
        ),
        (false, CitationProvenance::Unavailable)
    );
    assert_eq!(
        sources.verify_citation(
            Some(git),
            "src/escape_dir/research.md:1",
            "External research quote that must never be followed.",
            req
        ),
        (false, CitationProvenance::Unavailable)
    );

    // 8. Inspected worktree file whose text does not match is Unverified (distinct from Unavailable).
    assert_eq!(
        sources.verify_citation(
            Some(git),
            "src/kept.rs:1",
            "Text that is definitely not in kept.rs.",
            req
        ),
        (false, CitationProvenance::Unverified)
    );
}

#[test]
fn end_to_end_provenance_for_intent_quotes_and_open_reading_passages_preserves_placement() {
    let repo = repository();
    let root = repo.path();
    std::fs::write(
        root.join("src/new.rs"),
        "// Intentional branch behavior note in reviewed file.\nfn new() {}\n",
    )
    .unwrap();
    sh(root, "git add src/new.rs");

    let agents = MockAgents::new();
    let review_json = json!({
        "summary": "Reviewed diff.",
        "findings": [
            raw_finding("Intent from reviewed file", "src/new.rs", 2, "fn new() {}"),
            raw_finding("Reading from external path", "src/lib.rs", 20, "line twenty"),
            raw_finding("Reading from base file", "src/lib.rs", 3, "line three"),
        ]
    });
    let pairs = json!({
        "pairs": [
            { "a": "A1", "b": "B1" },
            { "a": "A2", "b": "B2" },
            { "a": "A3", "b": "B3" },
        ]
    });
    agents.install("claude", &review_json, &pairs);
    agents.write_reply(
        "claude",
        "check",
        &json!({
            "findings": [
                { "key": "F1", "holds": "yes", "cause": "change", "intent": "none", "why": "Base reading candidate." },
                { "key": "F2", "holds": "yes", "cause": "change", "intent": "none", "why": "External reading candidate." },
                { "key": "F3", "holds": "yes", "cause": "change", "intent": "stated",
                  "quote": "Intentional branch behavior note in reviewed file.",
                  "source": "src/new.rs:1",
                  "why": "Comment in new.rs says so." }
            ]
        }),
    );
    agents.write_reply(
        "claude",
        "reading",
        &json!({
            "findings": [
                { "key": "F1", "reading": "open",
                  "quote": "line 10\nline 11",
                  "source": "src/lib.rs:10-11",
                  "other_reading": "Unchanged base lines keep digits." },
                { "key": "F2", "reading": "open",
                  "quote": "External research note outside repo.",
                  "source": "/external/research/decision-study.md:42",
                  "other_reading": "External note allows either form." }
            ]
        }),
    );

    let report = agents.review(root, &ReviewRequest::default()).unwrap();
    // All three stay under Ask first (neither reviewed-only nor unavailable promotes to Fix).
    assert_eq!(report.in_tier(Tier::Fix).count(), 0);
    assert_eq!(report.in_tier(Tier::Ask).count(), 3);

    let by_title = |title: &str| report.findings.iter().find(|f| f.title == title).unwrap();

    let reviewed_only = by_title("Intent from reviewed file").check.as_ref().unwrap();
    assert_eq!(
        (reviewed_only.quote_found, reviewed_only.quote_provenance),
        (true, Some(CitationProvenance::ReviewedOnly))
    );
    let reviewed_line = page::written_at(reviewed_only);
    assert_eq!(
        reviewed_line,
        "Written in src/new.rs:1 (only found in the reviewed version at this path)."
    );
    assert!(!reviewed_line.to_lowercase().contains("author"));

    let base_reading = by_title("Reading from base file").check.as_ref().unwrap();
    assert_eq!(
        (base_reading.passage_found, base_reading.passage_provenance),
        (true, Some(CitationProvenance::Base))
    );
    assert_eq!(
        page::written_at(base_reading),
        "Written in src/lib.rs:10-11 (already present at base). Read another way, the code is right: Unchanged base lines keep digits."
    );

    let ext_reading = by_title("Reading from external path").check.as_ref().unwrap();
    assert_eq!(
        (ext_reading.passage_found, ext_reading.passage_provenance),
        (false, Some(CitationProvenance::Unavailable))
    );
    assert_eq!(
        page::written_at(ext_reading),
        "Said to be written in /external/research/decision-study.md:42; that source was unavailable here, so it could not be checked. Read another way, the code is right: External note allows either form."
    );

    let md = page::report_markdown(&report);
    assert!(md.contains("(only found in the reviewed version at this path)."), "{md}");
    assert!(md.contains("(already present at base)."), "{md}");
    assert!(md.contains("that source was unavailable here, so it could not be checked."), "{md}");
}

#[test]
fn old_saved_reports_without_provenance_or_with_empty_harm_why_remain_compatible() {
    let legacy_json = r#"{
        "schemaVersion": 2,
        "id": "cr-legacy-1",
        "worktree": "/tmp/demo",
        "baseName": "main",
        "base": "0123456789abcdef0123456789abcdef01234567",
        "head": "fedcba9876543210fedcba9876543210fedcba98",
        "createdAtMs": 1700000000000,
        "filesChanged": 1,
        "additions": 2,
        "deletions": 1,
        "reviewers": [{ "agent": "Claude", "summary": "Checked.", "reported": 2 }],
        "findings": [
            {
                "id": "F1",
                "tier": "ask",
                "severity": "major",
                "title": "Legacy verified quote",
                "file": "src/lib.rs",
                "line": 10,
                "failureScenario": "Legacy scenario.",
                "consequence": "wrong_result",
                "trigger": "normal_use",
                "origin": "introduced",
                "evidence": "fn f() {}",
                "rule": "",
                "security": false,
                "reviewers": ["Claude"],
                "corroborated": false,
                "grounded": true,
                "why": "Intent stated.",
                "check": {
                    "holds": "yes",
                    "cause": "change",
                    "intent": "stated",
                    "quote": "Keep legacy format.",
                    "source": "src/lib.rs:2",
                    "quoteFound": true,
                    "why": "Comment matches.",
                    "reading": "one",
                    "passage": "",
                    "passageSource": "",
                    "passageFound": false,
                    "otherReading": "",
                    "harm": "serious",
                    "harmWhy": ""
                }
            },
            {
                "id": "F2",
                "tier": "ask",
                "severity": "major",
                "title": "Legacy unverified quote",
                "file": "src/lib.rs",
                "line": 20,
                "failureScenario": "Another legacy scenario.",
                "consequence": "wrong_result",
                "trigger": "normal_use",
                "origin": "introduced",
                "evidence": "fn g() {}",
                "rule": "",
                "security": false,
                "reviewers": ["Claude"],
                "corroborated": false,
                "grounded": true,
                "why": "Open reading.",
                "check": {
                    "holds": "yes",
                    "cause": "change",
                    "intent": "none",
                    "quote": "",
                    "source": "",
                    "quoteFound": false,
                    "why": "Traced.",
                    "reading": "open",
                    "passage": "Missing passage.",
                    "passageSource": "docs/spec.md:5",
                    "passageFound": false,
                    "otherReading": "Alternative reading.",
                    "harm": "limited",
                    "harmWhy": ""
                }
            }
        ],
        "notes": []
    }"#;

    let report: ReviewReport = serde_json::from_str(legacy_json).unwrap();
    assert_eq!(report.findings[0].check.as_ref().unwrap().quote_provenance, None);
    assert_eq!(report.findings[1].check.as_ref().unwrap().passage_provenance, None);

    let md = page::report_markdown(&report);
    assert!(md.contains("Written in src/lib.rs:2.\n"), "{md}");
    assert!(md.contains("Serious if left\n"), "{md}");
    assert!(!md.contains("Serious if left:"), "{md}");
    assert!(
        md.contains("Said to be written in docs/spec.md:5; the quotation was not found there, so check it. Read another way, the code is right: Alternative reading."),
        "{md}"
    );
}

#[test]
fn provenance_handles_request_filenames_spaced_arch_paths_short_arch_quotes_split_deletions_diff_spans_and_oversized_files()
 {
    let repo = repository();
    let root = repo.path();
    sh(root, "git checkout -q -f main");
    std::fs::create_dir_all(root.join("docs")).unwrap();
    std::fs::write(root.join("request-policy.md"), "Preserve the existing behavior.\n").unwrap();
    std::fs::write(root.join("docs/Policy"), "Preserve pending jobs.\n").unwrap();
    std::fs::write(root.join("docs/Design Notes.md"), "Use TLS.\n").unwrap();
    std::fs::write(root.join("src/split.txt"), "Retain\nunrelated policy\npending jobs\n").unwrap();
    std::fs::write(root.join("src/span.txt"), "old behavior line\n").unwrap();
    std::fs::write(root.join("src/big.txt"), "Preserve pending jobs in large file.\n").unwrap();
    sh(root, "git add -A && git commit -q -m provenance_edge_base");

    sh(root, "git checkout -q -b provenance-edges");
    // New file with space in name whose prefix matches existing `docs/Policy`.
    std::fs::write(root.join("docs/Policy Notes.md"), "Preserve pending jobs.\n").unwrap();
    // Delete line 1 and line 3 while keeping line 2, then assemble them in a new file.
    std::fs::write(root.join("src/split.txt"), "unrelated policy\n").unwrap();
    std::fs::write(root.join("src/assembled.txt"), "Retain pending jobs\n").unwrap();
    // Replace line so a combined diff quote spans removed + added lines.
    std::fs::write(root.join("src/span.txt"), "new behavior line\n").unwrap();
    // Grow `src/big.txt` past MAX_FILE_BYTES while keeping line 1 intact in diff context.
    let padding = "x".repeat(2_050_000);
    std::fs::write(
        root.join("src/big.txt"),
        format!("Preserve pending jobs in large file.\n{padding}\n"),
    )
    .unwrap();
    sh(root, "git add -A");

    let sc = scope(root);
    let git = Path::new("git");
    let mut sources = Sources::new(&sc);

    // Filename beginning with `request` is classified as a file, not the request.
    assert_eq!(
        sources.verify_citation(
            Some(git),
            "request-policy.md:1",
            "Preserve the existing behavior.",
            None
        ),
        (true, CitationProvenance::Base)
    );
    assert_eq!(
        sources.provenance_for_verified(
            Some(git),
            "request-policy.md:1",
            "Preserve the existing behavior.",
            None,
            true
        ),
        CitationProvenance::Base
    );

    // Architecture filename with spaces is not truncated to `docs/Policy`.
    assert_eq!(
        sources.provenance_for_verified(
            Some(git),
            "docs/Policy Notes.md:1",
            "Preserve pending jobs.",
            None,
            true
        ),
        CitationProvenance::ReviewedOnly
    );

    // Verified short architecture quote (< 12 chars) gets Base provenance instead of BaseUnavailable.
    assert_eq!(
        sources.provenance_for_verified(
            Some(git),
            "docs/Design Notes.md:1",
            "Use TLS.",
            None,
            true
        ),
        CitationProvenance::Base
    );

    // Non-contiguous deletions separated by context are never joined into a base passage.
    assert_eq!(
        sources.verify_citation(Some(git), "src/assembled.txt:1", "Retain pending jobs", None),
        (true, CitationProvenance::ReviewedOnly)
    );

    // Combined removed + added diff span is reported as DiffSpan (not BaseUnavailable).
    assert_eq!(
        sources.verify_citation(
            Some(git),
            "src/span.txt:1",
            "old behavior line new behavior line",
            None
        ),
        (true, CitationProvenance::DiffSpan)
    );

    // Oversized reviewed file with unchanged quote in diff context is Base, never BaseRemoved.
    assert_eq!(
        sources.verify_citation(
            Some(git),
            "src/big.txt:1",
            "Preserve pending jobs in large file.",
            None
        ),
        (true, CitationProvenance::Base)
    );
}

#[test]
fn opening_a_saved_report_filters_stale_peer_ids_without_modifying_disk() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::new(dir.path().join("data"));
    let legacy_json = r#"{
        "schemaVersion": 2,
        "id": "cr-saved-stale",
        "worktree": "/tmp/demo",
        "baseName": "main",
        "base": "0123456789abcdef0123456789abcdef01234567",
        "head": "fedcba9876543210fedcba9876543210fedcba98",
        "createdAtMs": 1700000000000,
        "filesChanged": 1,
        "additions": 2,
        "deletions": 1,
        "reviewers": [{ "agent": "Claude", "summary": "Checked.", "reported": 2 }],
        "findings": [
            {
                "id": "F1",
                "tier": "ask",
                "severity": "major",
                "title": "Stale peer reference",
                "file": "src/lib.rs",
                "line": 10,
                "failureScenario": "Leaks token.",
                "consequence": "secret_leak",
                "trigger": "normal_use",
                "origin": "introduced",
                "evidence": "fn f() {}",
                "rule": "",
                "security": true,
                "reviewers": ["Claude"],
                "corroborated": false,
                "grounded": true,
                "why": "Intent stated.",
                "check": {
                    "holds": "yes",
                    "cause": "change",
                    "intent": "stated",
                    "quote": "Keep legacy format.",
                    "source": "src/lib.rs:2",
                    "quoteFound": true,
                    "why": "Comment matches.",
                    "harm": "serious",
                    "harmWhy": "Same exposure as F10."
                }
            },
            {
                "id": "F2",
                "tier": "ask",
                "severity": "major",
                "title": "Standalone saved reason",
                "file": "src/lib.rs",
                "line": 20,
                "failureScenario": "Drops writes.",
                "consequence": "data_loss",
                "trigger": "normal_use",
                "origin": "introduced",
                "evidence": "fn g() {}",
                "rule": "",
                "security": false,
                "reviewers": ["Claude"],
                "corroborated": false,
                "grounded": true,
                "why": "Intent stated.",
                "check": {
                    "holds": "yes",
                    "cause": "change",
                    "intent": "stated",
                    "quote": "Skip fsync.",
                    "source": "src/lib.rs:20",
                    "quoteFound": true,
                    "why": "Comment matches.",
                    "harm": "serious",
                    "harmWhy": "Persisted writes can be lost on power loss."
                }
            }
        ],
        "notes": []
    }"#;

    let raw: ReviewReport = serde_json::from_str(legacy_json).unwrap();
    // Even before load_report, page::serious_if_left and report_markdown filter stale peer IDs.
    assert_eq!(
        page::serious_if_left(raw.findings[0].check.as_ref().unwrap()).as_deref(),
        Some("Serious if left")
    );
    let raw_md = page::report_markdown(&raw);
    assert!(!raw_md.contains("Same exposure as F10"), "{raw_md}");
    assert!(raw_md.contains("Serious if left\n"), "{raw_md}");
    assert!(
        raw_md.contains("Serious if left: Persisted writes can be lost on power loss."),
        "{raw_md}"
    );

    save_report(&paths, &raw).unwrap();
    let on_disk_before =
        std::fs::read_to_string(paths.root().join("change-reviews/cr-saved-stale.json")).unwrap();
    assert!(on_disk_before.contains("Same exposure as F10."));

    // Opening via load_report and list_reports strips the stale ID while keeping harm & standalone text.
    let loaded = load_report(&paths, "cr-saved-stale").unwrap();
    assert_eq!(loaded.findings[0].check.as_ref().unwrap().harm, Harm::Serious);
    assert_eq!(loaded.findings[0].check.as_ref().unwrap().harm_why, "");
    assert_eq!(
        loaded.findings[1].check.as_ref().unwrap().harm_why,
        "Persisted writes can be lost on power loss."
    );

    let listed = progress::list_reports(&paths, Some("/tmp/demo"));
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].findings[0].check.as_ref().unwrap().harm_why, "");
    assert_eq!(
        listed[0].findings[1].check.as_ref().unwrap().harm_why,
        "Persisted writes can be lost on power loss."
    );

    // Loading never rewrites the saved JSON file on disk.
    let on_disk_after =
        std::fs::read_to_string(paths.root().join("change-reviews/cr-saved-stale.json")).unwrap();
    assert_eq!(on_disk_before, on_disk_after);
}

fn settle_single(check: Check) -> (Tier, Option<WithheldAs>) {
    let mut findings = vec![Finding {
        architecture: false,
        id: "F1".to_owned(),
        tier: Tier::Fix,
        severity: Severity::Major,
        title: "Synthetic finding".to_owned(),
        file: "src/lib.rs".to_owned(),
        line: 1,
        failure_scenario: "Scenario.".to_owned(),
        consequence: Consequence::WrongResult,
        trigger: Trigger::NormalUse,
        origin: Origin::Introduced,
        evidence: "fn f() {}".to_owned(),
        rule: String::new(),
        security: false,
        focused: false,
        reviewers: vec!["Claude".to_owned()],
        corroborated: false,
        grounded: true,
        why: String::new(),
        withheld_as: None,
        check: None,
        carried: None,
    }];
    let checks = HashMap::from([("F1".to_owned(), check)]);
    assert_eq!(settle(&mut findings, checks, &HashSet::new()), 0);
    (findings[0].tier, findings[0].withheld_as)
}

fn verify_consistent(
    sources: &mut Sources<'_>,
    git: Option<&Path>,
    source: &str,
    quote: &str,
    request: Option<&str>,
) -> (bool, CitationProvenance) {
    let verified = sources.verify_citation(git, source, quote, request);
    assert_eq!(
        sources.has_quote(source, quote, request),
        verified.0,
        "has_quote and verify_citation disagreed for {source:?} / {quote:?}"
    );
    verified
}

#[test]
fn missing_short_negation_is_rejected_and_does_not_hide_pre_existing_defect() {
    let repo = repository();
    let root = repo.path();
    sh(root, "git checkout -q -f main");
    std::fs::write(root.join("policy"), "publish private reports\n").unwrap();
    std::fs::write(
        root.join("src/literal.rs"),
        "const SPEC: &str = r#\"intro\\nCONFIG_URL = example\"#;\n",
    )
    .unwrap();
    sh(root, "git add policy src/literal.rs && git commit -q -m add_policy");

    // Case A: Change adds "Never" in front of "publish private reports".
    sh(root, "git checkout -q -b negation-edited");
    std::fs::write(root.join("policy"), "Never publish private reports\n").unwrap();
    let sc_edited = scope(root);
    let git = Path::new("git");
    let mut sources_edited = Sources::new(&sc_edited);
    let quote = "Never ... publish private reports";
    assert_eq!(
        verify_consistent(&mut sources_edited, Some(git), "policy:1", quote, None),
        (true, CitationProvenance::ReviewedOnly)
    );
    // The bare phrase without "Never" is still present at base.
    assert_eq!(
        verify_consistent(
            &mut sources_edited,
            Some(git),
            "policy:1",
            "publish private reports",
            None
        ),
        (true, CitationProvenance::Base)
    );
    // Substantial single-fragment anchor inside raw string literal (after `\n`) still verifies.
    assert_eq!(
        verify_consistent(
            &mut sources_edited,
            Some(git),
            "src/literal.rs:1",
            "CONFIG_URL = example",
            None
        ),
        (true, CitationProvenance::Base)
    );

    // Case B: Neither base nor reviewed has "Never"; only an unrelated file changes.
    std::fs::write(root.join("policy"), "publish private reports\n").unwrap();
    std::fs::write(root.join("src/lib.rs"), "fn changed_elsewhere() {}\n").unwrap();
    let sc_absent = scope(root);
    let mut sources_absent = Sources::new(&sc_absent);
    let (found, provenance) =
        verify_consistent(&mut sources_absent, Some(git), "policy:1", quote, None);
    assert_eq!((found, provenance), (false, CitationProvenance::Unverified));

    // Placement check: for a confirmed pre-existing defect with stated intent,
    // failing to verify the missing "Never" leaves it as Follow-up instead of withholding it.
    let pre_existing_check = Check {
        holds: Holds::Yes,
        cause: Cause::Before,
        intent: Intent::Stated,
        quote: quote.to_owned(),
        source: "policy:1".to_owned(),
        quote_found: found,
        ..Default::default()
    };
    assert_eq!(settle_single(pre_existing_check.clone()), (Tier::FollowUp, None));
    // When verified (e.g. Case A), placement policy is unchanged: Before+Stated -> Withheld(PreExisting),
    // and Change+Stated -> Ask regardless of quote_found.
    let verified_pre_existing = Check { quote_found: true, ..pre_existing_check.clone() };
    assert_eq!(
        settle_single(verified_pre_existing),
        (Tier::Withheld, Some(WithheldAs::PreExisting))
    );
    let change_unverified =
        Check { cause: Cause::Change, quote_found: false, ..pre_existing_check };
    let change_verified = Check { quote_found: true, ..change_unverified.clone() };
    assert_eq!(settle_single(change_unverified), (Tier::Ask, None));
    assert_eq!(settle_single(change_verified), (Tier::Ask, None));

    // End-to-end review check: missing "Never" keeps pre-existing finding in FollowUp
    // with quote_found=false and quote_provenance=Unverified; change-caused finding stays Ask.
    let agents = MockAgents::new();
    let mut pre =
        raw_finding("Pre-existing private leak", "src/lib.rs", 1, "fn changed_elsewhere() {}");
    pre["origin"] = json!("pre_existing");
    let introduced =
        raw_finding("Change-caused leak", "src/lib.rs", 1, "fn changed_elsewhere() {}");
    agents.install(
        "claude",
        &json!({ "summary": "Reviewed.", "findings": [pre, introduced] }),
        &json!({ "pairs": [{ "a": "A1", "b": "B1" }, { "a": "A2", "b": "B2" }] }),
    );
    agents.write_reply(
        "claude",
        "check",
        &json!({
            "findings": [
                { "key": "F1", "holds": "yes", "cause": "change", "intent": "stated",
                  "quote": quote, "source": "policy:1", "why": "Policy claims never." },
                { "key": "F2", "holds": "yes", "cause": "before", "intent": "stated",
                  "quote": quote, "source": "policy:1", "why": "Policy claims never." }
            ]
        }),
    );
    let report = agents.review(root, &ReviewRequest::default()).unwrap();
    let by_title = |title: &str| report.findings.iter().find(|f| f.title == title).unwrap();
    let pre_finding = by_title("Pre-existing private leak");
    assert_eq!(pre_finding.tier, Tier::FollowUp);
    assert_eq!(pre_finding.withheld_as, None);
    let pre_check = pre_finding.check.as_ref().unwrap();
    assert_eq!(
        (pre_check.quote_found, pre_check.quote_provenance),
        (false, Some(CitationProvenance::Unverified))
    );
    let change_finding = by_title("Change-caused leak");
    assert_eq!(change_finding.tier, Tier::Ask);
    let change_check = change_finding.check.as_ref().unwrap();
    assert_eq!(
        (change_check.quote_found, change_check.quote_provenance),
        (false, Some(CitationProvenance::Unverified))
    );
}

#[test]
fn partial_inspection_hunk_boundaries_incompatible_versions_and_deleted_vs_missing_files() {
    let repo = repository();
    let root = repo.path();
    sh(root, "git checkout -q -f main");
    let mut lines: Vec<String> = (0..100).map(|i| format!("policy line {i}")).collect();
    std::fs::write(root.join("large"), format!("{}\n", lines.join("\n"))).unwrap();
    std::fs::write(
        root.join("src/version_split.txt"),
        format!(
            "publish private reports\n{}Never log secret tokens\n",
            (2..50).map(|i| format!("filler line {i}\n")).collect::<String>()
        ),
    )
    .unwrap();
    std::fs::write(root.join("src/hunk_replace.txt"), "Never allow this\n").unwrap();
    std::fs::write(root.join("src/span_ok.txt"), "old behavior line\n").unwrap();
    std::fs::write(
        root.join("src/deleted_text.md"),
        "Deleted policy explaining why legacy fallback exists.\n",
    )
    .unwrap();
    std::fs::write(root.join("src/deleted_bin.dat"), [0x00, 0x01, 0x02, 0xff, 0xfe]).unwrap();
    sh(root, "git add -A && git commit -q -m partial_and_hunks_base");

    sh(root, "git checkout -q -b partial-and-hunks");
    // Oversized modified file with two separate hunks (lines 1-4 and lines 96-100).
    lines[0] = "x".repeat(2_000_001);
    lines[99] = "last line changed".to_owned();
    std::fs::write(root.join("large"), format!("{}\n", lines.join("\n"))).unwrap();
    // Delete line 1 while keeping line 50 in the reviewed file (incompatible versions).
    std::fs::write(
        root.join("src/version_split.txt"),
        format!(
            "{}Never log secret tokens\n",
            (2..50).map(|i| format!("filler line {i}\n")).collect::<String>()
        ),
    )
    .unwrap();
    // Replace a removed line containing "Never" with an added line containing "publish private reports".
    std::fs::write(root.join("src/hunk_replace.txt"), "publish private reports\n").unwrap();
    // Contiguous replacement for legitimate DiffSpan.
    std::fs::write(root.join("src/span_ok.txt"), "new behavior line\n").unwrap();
    sh(root, "git rm -q src/deleted_text.md src/deleted_bin.dat");

    let sc = scope(root);
    let git = Path::new("git");
    let mut sources = Sources::new(&sc);

    // 1. Oversized file: miss outside visible hunks is Unavailable (not Unverified).
    assert_eq!(
        verify_consistent(&mut sources, Some(git), "large", &lines[50], None),
        (false, CitationProvenance::Unavailable)
    );
    // Positive evidence from visible rows is preserved.
    assert_eq!(
        verify_consistent(&mut sources, Some(git), "large", &lines[2], None),
        (true, CitationProvenance::Base)
    );
    assert_eq!(
        verify_consistent(&mut sources, Some(git), "large", "last line changed", None),
        (true, CitationProvenance::ReviewedOnly)
    );
    // 2. Hunk boundaries: neither adjacent nor ellipsis matches stitch hunk 1 to hunk 2.
    let cross_hunk_adjacent = format!("{} {}", lines[3], lines[96]);
    let cross_hunk_ellipsis = format!("{} ... {}", lines[3], lines[96]);
    assert_eq!(
        verify_consistent(&mut sources, Some(git), "large", &cross_hunk_adjacent, None),
        (false, CitationProvenance::Unavailable)
    );
    assert_eq!(
        verify_consistent(&mut sources, Some(git), "large", &cross_hunk_ellipsis, None),
        (false, CitationProvenance::Unavailable)
    );
    // Architecture provenance miss on an oversized file is also Unavailable (not Unverified).
    assert_eq!(
        sources.provenance_for_verified(Some(git), "large:50", &lines[50], None, false),
        CitationProvenance::Unavailable
    );

    // 3. Incompatible versions are never stitched across reviewed file + removed hunk,
    //    or across removed + added lines with ellipsis.
    assert_eq!(
        verify_consistent(
            &mut sources,
            Some(git),
            "src/version_split.txt:1",
            "Never ... publish private reports",
            None
        ),
        (false, CitationProvenance::Unverified)
    );
    assert_eq!(
        verify_consistent(
            &mut sources,
            Some(git),
            "src/hunk_replace.txt:1",
            "Never ... publish private reports",
            None
        ),
        (false, CitationProvenance::Unverified)
    );
    // Legitimate single-hunk contiguous diff-span and removed lines are preserved.
    assert_eq!(
        verify_consistent(
            &mut sources,
            Some(git),
            "src/span_ok.txt:1",
            "old behavior line new behavior line",
            None
        ),
        (true, CitationProvenance::DiffSpan)
    );
    assert_eq!(
        verify_consistent(
            &mut sources,
            Some(git),
            "src/version_split.txt:1",
            "publish private reports",
            None
        ),
        (true, CitationProvenance::BaseRemoved)
    );

    // 4. Missing vs deleted text vs deleted binary files.
    assert_eq!(
        verify_consistent(
            &mut sources,
            Some(git),
            "src/never_existed.rs:1",
            "publish private reports",
            None
        ),
        (false, CitationProvenance::Unavailable)
    );
    assert_eq!(
        verify_consistent(
            &mut sources,
            Some(git),
            "src/deleted_text.md:1",
            "Deleted policy explaining why legacy fallback exists.",
            None
        ),
        (true, CitationProvenance::BaseRemoved)
    );
    assert_eq!(
        verify_consistent(
            &mut sources,
            Some(git),
            "src/deleted_text.md:1",
            "Quote absent from deleted file.",
            None
        ),
        (false, CitationProvenance::Unverified)
    );
    assert_eq!(
        verify_consistent(
            &mut sources,
            Some(git),
            "src/deleted_bin.dat:1",
            "Quote absent from binary file.",
            None
        ),
        (false, CitationProvenance::Unavailable)
    );
}

#[test]
fn request_source_labels_and_explicit_file_path_never_search_second_source_and_keep_path_safety() {
    let external_dir = tempfile::tempdir().unwrap();
    let external_file = external_dir.path().join("outside.txt");
    std::fs::write(&external_file, "External secret quote that must stay blocked.\n").unwrap();

    let repo = repository();
    let root = repo.path();
    sh(root, "git checkout -q -f main");
    std::fs::write(root.join("request"), format!("{}publish private reports\n", "\n".repeat(11)))
        .unwrap();
    std::fs::write(root.join("request-policy.md"), "Preserve policy file wording.\n").unwrap();
    sh(root, "git add request request-policy.md && git commit -q -m add_request_file");

    sh(root, "git checkout -q -b request-disambiguation");
    // Tracked escaping symlink and directory symlink to verify safety even when staged.
    symlink(&external_file, root.join("tracked_escape_link.txt")).unwrap();
    symlink(external_dir.path(), root.join("escape_dir")).unwrap();
    std::fs::write(root.join("src/lib.rs"), "fn edited_line() {}\n").unwrap();
    sh(root, "git add tracked_escape_link.txt src/lib.rs");

    let sc = scope(root);
    let git = Path::new("git");
    let mut sources = Sources::new(&sc);
    let req = Some("A completely different owner instruction.");

    let mut check_consistent = |source: &str, quote: &str, request: Option<&str>| {
        let verified = sources.verify_citation(Some(git), source, quote, request);
        assert_eq!(
            sources.has_quote(source, quote, request),
            verified.0,
            "has_quote and verify_citation disagreed for {source:?}"
        );
        verified
    };

    // Bare `request`, backtick-wrapped `` `request` ``, and `request:12` inspect ONLY the review request (never fallback to file `request`).
    for label in ["request:12", "`request`", "`request:12`"] {
        assert_eq!(
            check_consistent(label, "publish private reports", req),
            (false, CitationProvenance::Unverified),
            "expected request-only miss for {label:?}"
        );
    }
    assert_eq!(
        check_consistent("request:12", "publish private reports", None),
        (false, CitationProvenance::Unavailable)
    );
    // Explicit `./request:12` (including backtick-wrapped) inspects ONLY the repository file `request`.
    for label in ["./request:12", "`./request:12`"] {
        assert_eq!(
            check_consistent(label, "publish private reports", req),
            (true, CitationProvenance::Base),
            "expected file hit for {label:?}"
        );
    }
    assert_eq!(
        check_consistent("./request:12", "A completely different owner instruction.", req),
        (false, CitationProvenance::Unverified)
    );

    // Placement reflects verification: `request:12` miss keeps pre-existing finding in FollowUp,
    // whereas `./request:12` hit withholds it as PreExisting.
    let pre_base = Check {
        holds: Holds::Yes,
        cause: Cause::Before,
        intent: Intent::Stated,
        ..Default::default()
    };
    assert_eq!(
        settle_single(Check { quote_found: false, ..pre_base.clone() }),
        (Tier::FollowUp, None)
    );
    assert_eq!(
        settle_single(Check { quote_found: true, ..pre_base }),
        (Tier::Withheld, Some(WithheldAs::PreExisting))
    );

    // Existing request labels (including backtick-wrapped) remain recognized.
    for label in [
        "request",
        "Request",
        "`request`",
        "request (paragraph 2)",
        "Request: section 1",
        "request, note",
    ] {
        assert_eq!(
            check_consistent(label, "A completely different owner instruction.", req),
            (true, CitationProvenance::Request)
        );
    }
    // Filenames beginning with `request` remain files.
    assert_eq!(
        check_consistent("request-policy.md:1", "Preserve policy file wording.", req),
        (true, CitationProvenance::Base)
    );

    // Path safety boundaries: tracked symlink, escaping directory symlink, traversal, external path, and `.git`.
    let external_source = format!("{}:1", external_file.display());
    let link_target = external_file.to_string_lossy().into_owned();
    for (src, q) in [
        ("tracked_escape_link.txt:1", "External secret quote that must stay blocked."),
        ("tracked_escape_link.txt:1", link_target.as_str()),
        ("escape_dir/outside.txt:1", "External secret quote that must stay blocked."),
        ("../outside.txt:1", "External secret quote that must stay blocked."),
        (external_source.as_str(), "External secret quote that must stay blocked."),
        (".git/HEAD:1", "ref: refs/heads/"),
        (".GIT/HEAD:1", "ref: refs/heads/"),
    ] {
        assert_eq!(
            check_consistent(src, q, req),
            (false, CitationProvenance::Unavailable),
            "path safety failed for {src:?}"
        );
    }
}

#[test]
fn single_sided_hunks_preserve_insertion_base_passages_and_oversized_deletion_reviewed_passages() {
    let repo = repository();
    let root = repo.path();
    sh(root, "git checkout -q -f main");
    // Insertion-only case: two adjacent base lines separated by an inserted line.
    std::fs::write(root.join("src/insert_split.txt"), "Never\npublish private reports\n").unwrap();
    // Deletion-only case on an oversized file: middle line removed, surrounding context survives.
    let padding = "x".repeat(2_000_001);
    std::fs::write(
        root.join("src/large_delete.txt"),
        format!("Never\nsilently\npublish private reports\n{padding}\n"),
    )
    .unwrap();
    sh(root, "git add src/insert_split.txt src/large_delete.txt && git commit -q -m single_sided");

    sh(root, "git checkout -q -b single-sided-hunks");
    std::fs::write(root.join("src/insert_split.txt"), "Never\nsilently\npublish private reports\n")
        .unwrap();
    std::fs::write(
        root.join("src/large_delete.txt"),
        format!("Never\npublish private reports\n{padding}\n"),
    )
    .unwrap();

    let sc = scope(root);
    let git = Path::new("git");
    let mut sources = Sources::new(&sc);

    // Insertion-only hunk: original contiguous base passage verifies as BaseRemoved.
    assert_eq!(
        verify_consistent(
            &mut sources,
            Some(git),
            "src/insert_split.txt:1",
            "Never publish private reports",
            None
        ),
        (true, CitationProvenance::BaseRemoved)
    );
    // Deletion-only hunk on oversized file: surviving contiguous reviewed passage verifies.
    // Base blob is also > MAX_FILE_BYTES, so provenance is conservative BaseUnavailable.
    assert_eq!(
        verify_consistent(
            &mut sources,
            Some(git),
            "src/large_delete.txt:1",
            "Never publish private reports",
            None
        ),
        (true, CitationProvenance::BaseUnavailable)
    );
}

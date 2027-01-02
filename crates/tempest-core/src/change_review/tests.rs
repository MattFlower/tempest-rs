//! Whole reviews, with in-process stand-ins for the agents.

use std::collections::HashMap;
use std::io::Write as _;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::Mutex;

use serde_json::{Value, json};

use super::scope::tests::repository;
use super::*;
use crate::config::{AppConfig, PathResolver};
use crate::pr::understanding::{AgentInvocation, CommandRunner};

struct Agents {
    dir: tempfile::TempDir,
    resolver: PathResolver,
    config: AppConfig,
    codes: Mutex<HashMap<String, i32>>,
}

impl Agents {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("bin")).unwrap();
        let search = crate::config::stand_in_search_path(&dir.path().join("bin"), &["git"]);
        Agents {
            resolver: PathResolver::with_search_path(search),
            config: AppConfig::default(),
            codes: Mutex::new(HashMap::new()),
            dir,
        }
    }

    /// A stand-in for `name`: it keeps the prompt it was given, answers a
    /// pairing prompt with `pairing`, a check with what [`Agents::checks`]
    /// set (no answers, unless it was called) and any other with `review`,
    /// and exits `code`.
    fn install(&self, name: &str, review: &Value, pairing: &Value, code: i32) {
        let root = self.dir.path().display().to_string();
        std::fs::write(format!("{root}/{name}.review"), review.to_string()).unwrap();
        std::fs::write(format!("{root}/{name}.pairing"), pairing.to_string()).unwrap();
        if !Path::new(&format!("{root}/{name}.check")).exists() {
            self.checks(name, &json!({ "findings": [] }));
            self.readings(name, &json!({ "findings": [] }));
            self.harms(name, &json!({ "findings": [] }));
            self.focused(name, &json!({ "findings": [] }));
            self.standings(name, &json!({ "findings": [] }));
        }
        self.codes.lock().unwrap().insert(name.to_owned(), code);
        let path = self.dir.path().join("bin").join(name);
        if !path.exists() {
            std::fs::write(&path, "#!/bin/sh\nexit 0\n").unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
    }

    /// What `name` answers when it is asked to check findings.
    fn checks(&self, name: &str, reply: &Value) {
        let root = self.dir.path().display();
        std::fs::write(format!("{root}/{name}.check"), reply.to_string()).unwrap();
    }

    /// What `name` answers instead when the check prompt it is given holds `text`.
    fn checks_when(&self, name: &str, text: &str, reply: &Value) {
        let root = self.dir.path().display();
        std::fs::write(format!("{root}/{name}.check-when"), text).unwrap();
        std::fs::write(format!("{root}/{name}.check-other"), reply.to_string()).unwrap();
    }

    /// What `name` answers instead when the reading prompt it is given holds `text`.
    fn readings_when(&self, name: &str, text: &str, reply: &Value) {
        let root = self.dir.path().display();
        std::fs::write(format!("{root}/{name}.reading-when"), text).unwrap();
        std::fs::write(format!("{root}/{name}.reading-other"), reply.to_string()).unwrap();
    }

    /// What `name` answers when it is asked how an earlier review's findings stand.
    fn standings(&self, name: &str, reply: &Value) {
        let root = self.dir.path().display();
        std::fs::write(format!("{root}/{name}.standing"), reply.to_string()).unwrap();
    }

    /// What `name` answers when it is asked for the focused pass.
    fn focused(&self, name: &str, reply: &Value) {
        let root = self.dir.path().display();
        std::fs::write(format!("{root}/{name}.focused"), reply.to_string()).unwrap();
    }

    /// What `name` answers when it is asked what leaving a finding would cost.
    fn harms(&self, name: &str, reply: &Value) {
        let root = self.dir.path().display();
        std::fs::write(format!("{root}/{name}.harm"), reply.to_string()).unwrap();
    }

    /// What `name` answers when it is asked how the request reads.
    fn readings(&self, name: &str, reply: &Value) {
        let root = self.dir.path().display();
        std::fs::write(format!("{root}/{name}.reading"), reply.to_string()).unwrap();
    }

    fn read(&self, file: &str) -> String {
        std::fs::read_to_string(self.dir.path().join(file)).unwrap_or_default()
    }

    /// A review of the whole change, whatever was reviewed before.
    fn review(&self, worktree: &Path, request: &ReviewRequest<'_>) -> Result<ReviewReport, String> {
        self.review_again(worktree, &ReviewRequest { full: true, ..request.clone() })
    }

    /// A review as it is asked for: a re-review where one has gone before.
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
        run_review(&context, &Paths::new(self.dir.path().join("data")), worktree, request)
    }

    fn review_with_single_secret(
        &self,
        worktree: &Path,
        request: &ReviewRequest<'_>,
        secret_name: &'static str,
        secret_value: &str,
    ) -> Result<ReviewReport, String> {
        let store = crate::pr::understanding::StaticSecretStore::new(secret_name, secret_value);
        let context = AgentContext {
            config: &self.config,
            resolver: &self.resolver,
            secrets: Some(&store),
            runner: self,
        };
        run_review(&context, &Paths::new(self.dir.path().join("data")), worktree, request)
    }
}

impl CommandRunner for Agents {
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
        let append = |file: &str| {
            let mut f = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(root.join(file))
                .unwrap();
            f.write_all(prompt.as_bytes()).unwrap();
        };
        let reply_file = if prompt.starts_with("Two reviewers reviewed") {
            std::fs::write(root.join(format!("{name}.pairing-prompt")), prompt).unwrap();
            format!("{name}.pairing")
        } else if prompt.starts_with("You are doing one focused pass") {
            std::fs::write(root.join(format!("{name}.focused-prompt")), prompt).unwrap();
            format!("{name}.focused")
        } else if prompt.starts_with("You are deciding which review findings") {
            append(&format!("{name}.check-prompt"));
            let when_path = root.join(format!("{name}.check-when"));
            if when_path.is_file()
                && prompt.contains(&std::fs::read_to_string(&when_path).unwrap_or_default())
            {
                format!("{name}.check-other")
            } else {
                format!("{name}.check")
            }
        } else if prompt.starts_with("You are helping order") {
            format!("{name}.harm")
        } else if prompt.starts_with("You are checking whether an edit") {
            append(&format!("{name}.standing-prompt"));
            format!("{name}.standing")
        } else if prompt.starts_with("You are helping decide which review findings") {
            std::fs::write(root.join(format!("{name}.reading-prompt")), prompt).unwrap();
            let when_path = root.join(format!("{name}.reading-when"));
            if when_path.is_file()
                && prompt.contains(&std::fs::read_to_string(&when_path).unwrap_or_default())
            {
                format!("{name}.reading-other")
            } else {
                format!("{name}.reading")
            }
        } else {
            std::fs::write(root.join(format!("{name}.prompt")), prompt).unwrap();
            format!("{name}.review")
        };
        let stdout = std::fs::read_to_string(root.join(&reply_file)).map_err(|error| {
            crate::pr::understanding::format_agent_exit_error(
                invocation,
                "",
                &error.to_string(),
                Some(1),
            )
        })?;
        let code = self.codes.lock().unwrap().get(name).copied().unwrap_or(0);
        if code != 0 {
            return Err(crate::pr::understanding::format_agent_exit_error(
                invocation,
                &stdout,
                "",
                Some(code),
            ));
        }
        Ok(stdout)
    }
}

fn finding(title: &str, line: usize, consequence: &str, trigger: &str) -> Value {
    json!({
        "title": title, "file": "src/lib.rs", "line": line,
        "caused_by_file": "src/lib.rs", "caused_by_line": line,
        "failure_scenario": format!("{title}: a reader gets the wrong line."),
        "consequence": consequence, "trigger": trigger, "origin": "introduced",
        "evidence": "line twenty", "rule": "", "security": false
    })
}

fn review(findings: Value) -> Value {
    json!({ "summary": "Read the diff and its callers.", "findings": findings })
}

const NO_PAIRS: fn() -> Value = || json!({ "pairs": [] });

#[test]
fn two_agents_review_and_a_third_run_checks_what_they_found() {
    let agents = Agents::new();
    // Claude answers in its CLI's envelope and a fence, Codex bare.
    let claude = review(json!([
        finding("Number lost", 20, "wrong_result", "normal_use"),
        finding("Odd spacing", 20, "style", "normal_use"),
        finding("Old bug", 35, "data_loss", "normal_use"),
    ]));
    let envelope =
        json!({ "type": "result", "is_error": false, "result": format!("```json\n{claude}\n```") });
    agents.install("claude", &envelope, &json!({ "pairs": [{ "a": "A1", "b": "B2" }] }), 0);
    let codex = review(json!([
        finding("Crash on empty", 3, "crash", "Normal Use"),
        finding("The number is gone", 21, "wrong_result", "normal_use"),
    ]));
    agents.install("codex", &codex, &NO_PAIRS(), 0);
    // The checker says where each goes itself, and is not believed.
    agents.checks(
        "claude",
        &json!({ "findings": [
            { "key": "F1", "holds": "yes", "cause": "change", "intent": "none",
              "hand_off": "drop", "why": "Line 20 no longer holds a number." },
            { "key": "f2", "holds": "Yes", "cause": "change", "intent": "stated",
              "quote": "Spell out the numbers.", "source": "request", "hand_off": "fix",
              "why": "An empty file does crash, and the request asks for words." },
        ] }),
    );

    let repo = repository();
    let request = ReviewRequest { request: Some("Spell out the numbers."), ..Default::default() };
    let report = agents.review(repo.path(), &request).unwrap();

    let got: Vec<(&str, Tier)> =
        report.findings.iter().map(|f| (f.title.as_str(), f.tier)).collect();
    assert_eq!(
        got,
        [
            // Of two accounts of one defect, the fuller is shown.
            ("The number is gone", Tier::Fix),
            ("Crash on empty", Tier::Ask),
            ("Old bug", Tier::Withheld),
            ("Odd spacing", Tier::Withheld),
        ]
    );
    assert_eq!(report.findings[0].reviewers, ["Claude", "Codex"]);
    assert_eq!(report.checker.as_deref(), Some("Claude"));
    let fixed = report.findings[0].check.as_ref().unwrap();
    assert_eq!((fixed.holds, fixed.intent), (Holds::Yes, Intent::None));
    // What is said to be written is looked up, here in the request.
    let asked = report.findings[1].check.as_ref().unwrap();
    assert_eq!((asked.quote.as_str(), asked.quote_found), ("Spell out the numbers.", true));
    assert!(report.notes.iter().all(|note| !note.contains("not checked")), "{:?}", report.notes);
    // The checker is given what passed the rules, and what may be a
    // follow-up; nothing withheld as small.
    let asked_of_it = agents.read("claude.check-prompt");
    assert!(asked_of_it.contains("\"key\": \"F2\"") && asked_of_it.contains("Crash on empty"));
    assert!(asked_of_it.contains("> Spell out the numbers."), "{asked_of_it}");
    assert!(!asked_of_it.contains("Odd spacing") && asked_of_it.contains("Old bug"));
    // Only what would be fixed is asked how the request reads.
    let read = agents.read("claude.reading-prompt");
    assert!(read.contains("The number is gone") && !read.contains("Crash on empty"), "{read}");
    assert_eq!(report.withheld_counts(), [(WithheldAs::Nit, 1), (WithheldAs::OutOfScope, 1)]);
    assert_eq!(report.reviewers[0].reported, 3);
    assert_eq!(report.reviewers[1].summary, "Read the diff and its callers.");
    assert_eq!((report.base_name.as_str(), report.files_changed), ("main", 3));
    // The file git does not track is named, not passed over in silence.
    assert!(report.notes.iter().any(|note| note.contains("scratch.txt")), "{:?}", report.notes);

    // Each reviewer got the same prompt, and the pairing step only labels.
    assert_eq!(agents.read("claude.prompt"), agents.read("codex.prompt"));
    assert!(agents.read("claude.prompt").contains("> Spell out the numbers."));
    assert!(agents.read("claude.pairing-prompt").contains("- B2: The number is gone"));

    // The report is kept, and read back by its id.
    let paths = Paths::new(agents.dir.path().join("data"));
    assert_eq!(load_report(&paths, &report.id).unwrap(), report);
    assert!(load_report(&paths, "../config").is_err());
    assert!(load_report(&paths, "cr-missing").unwrap_err().contains("no review"));
}

#[test]
fn a_review_asked_for_in_a_subdirectory_is_of_the_whole_change() {
    let agents = Agents::new();
    let found = review(json!([finding("Number lost", 20, "wrong_result", "normal_use")]));
    agents.install("claude", &found, &json!({ "pairs": [{ "a": "A1", "b": "B1" }] }), 0);
    let repo = repository();
    let report = agents.review(&repo.path().join("src"), &ReviewRequest::default()).unwrap();
    // Paths are the repository's, so the finding is found in the change.
    assert_eq!(report.files_changed, 3);
    assert_eq!(report.findings[0].tier, Tier::Fix);
    assert!(!report.worktree.ends_with("src"), "{}", report.worktree);
    // The report is the user's alone to read.
    let saved = agents.dir.path().join("data/change-reviews").join(format!("{}.json", report.id));
    assert_eq!(std::fs::metadata(saved).unwrap().permissions().mode() & 0o777, 0o600);
}

#[test]
fn antigravity_reviews_only_when_named() {
    let agents = Agents::new();
    let clean = review(json!([]));
    agents.install("agy", &clean, &NO_PAIRS(), 0);
    let repo = repository();
    // Installed alone, it is not picked.
    let error = agents.review(repo.path(), &ReviewRequest::default()).unwrap_err();
    assert!(error.contains("Claude or Codex must be installed"), "{error}");
    // Beside another agent, that agent reviews twice.
    agents.install("codex", &clean, &NO_PAIRS(), 0);
    let report = agents.review(repo.path(), &ReviewRequest::default()).unwrap();
    let names: Vec<&str> = report.reviewers.iter().map(|run| run.agent.as_str()).collect();
    assert_eq!(names, ["Codex 1", "Codex 2"]);
    // A caller that has to name the review beforehand gets that name.
    let named = ReviewRequest {
        reviewers: vec![ReviewAgentKind::Antigravity, ReviewAgentKind::Codex],
        id: Some("cr-chosen"),
        ..Default::default()
    };
    let report = agents.review(repo.path(), &named).unwrap();
    assert_eq!(report.id, "cr-chosen");
    assert_eq!(report.reviewers[0].agent, "Antigravity");
}

#[test]
fn a_review_has_a_page_and_a_worktree_has_a_latest_review() {
    let agents = Agents::new();
    let found = review(json!([
        finding("Number <b>lost</b> in `total`", 20, "wrong_result", "normal_use"),
        finding("Odd spacing", 20, "style", "normal_use"),
    ]));
    agents.install("claude", &found, &json!({ "pairs": [{ "a": "A1", "b": "B1" }] }), 0);
    let repo = repository();
    let paths = Paths::new(agents.dir.path().join("data"));
    let worktree = repo.path().to_string_lossy().into_owned();
    assert!(page::latest_report(&paths, &worktree).is_none());

    let first = agents.review(repo.path(), &ReviewRequest::default()).unwrap();
    let text = page::report_markdown(&first);
    assert!(text.contains("## Fix (1)"), "{text}");
    // The check answered nothing, and the page says so.
    assert!(text.contains("Found by Claude 1 and Claude 2. Not checked:"), "{text}");
    assert!(text.contains("> One finding under Fix was not checked"), "{text}");
    // Reviewers' words are text, not markup.
    assert!(text.contains(r"Number &lt;b>lost&lt;/b> in \`total\`"), "{text}");
    assert!(text.contains("`src/lib.rs:20`"));
    assert!(text.contains("~~~~~~\nline twenty\n~~~~~~"), "{text}");
    // What was withheld is counted and not listed.
    assert!(text.contains("## Not shown\n\n2 style."), "{text}");
    assert!(!text.contains("Odd spacing"));
    let saved = page::save_page(&paths, &first).unwrap();
    assert_eq!(std::fs::metadata(&saved).unwrap().permissions().mode() & 0o777, 0o600);
    assert!(saved.ends_with(format!("change-reviews/{}.md", first.id)));

    // The newest review of this worktree, and of no other.
    let later = ReviewRequest { id: Some("cr-later"), ..Default::default() };
    let mut second = agents.review(repo.path(), &later).unwrap();
    second.created_at_ms = first.created_at_ms + 1;
    save_report(&paths, &second).unwrap();
    assert_eq!(page::latest_report(&paths, &worktree).unwrap().id, "cr-later");
    assert!(page::latest_report(&paths, "/somewhere/else").is_none());

    // A finding to ask about carries what is written, and where.
    let mut asked = first.clone();
    asked.findings[0].tier = Tier::Ask;
    asked.findings[0].check = Some(Check {
        intent: Intent::Stated,
        quote: "Numbers are *words* here.".to_owned(),
        source: "src/lib.rs:3".to_owned(),
        why: "The comment says so.".to_owned(),
        ..Default::default()
    });
    let text = page::report_markdown(&asked);
    assert!(text.contains("## Ask first (1)") && !text.contains("## Fix"), "{text}");
    assert!(text.contains(r"> Numbers are \*words\* here."), "{text}");
    assert!(text.contains("Said to be written in src/lib.rs:3; the quotation was not found"));

    let clean = ReviewReport { findings: Vec::new(), ..first };
    assert!(page::report_markdown(&clean).contains("**No findings.**"));
}

#[test]
fn a_finding_that_rests_on_one_reading_of_the_request_is_asked_about() {
    let agents = Agents::new();
    let found = review(json!([
        finding("Number lost", 20, "wrong_result", "normal_use"),
        finding("Crash on empty", 3, "crash", "normal_use"),
    ]));
    agents.install(
        "claude",
        &found,
        &json!({ "pairs": [{ "a": "A1", "b": "B1" }, { "a": "A2", "b": "B2" }] }),
        0,
    );
    let fix = |key: &str| {
        json!({ "key": key, "holds": "yes", "cause": "change", "intent": "none",
        // Said in the first answer, it is not taken.
        "reading": "open" })
    };
    agents.checks("claude", &json!({ "findings": [fix("F1"), fix("F2")] }));
    agents.readings(
        "claude",
        &json!({ "findings": [
            { "key": "F2", "reading": "open", "quote": "Spell out the numbers.", "source": "request",
              "other_reading": "Words were asked for, so a reader that parses digits is not served." },
            { "key": "F1", "reading": "one", "quote": "ignored" },
        ] }),
    );
    let repo = repository();
    let request = ReviewRequest { request: Some("Spell out the numbers."), ..Default::default() };
    let report = agents.review(repo.path(), &request).unwrap();
    let got: Vec<(&str, Tier)> =
        report.findings.iter().map(|f| (f.title.as_str(), f.tier)).collect();
    assert_eq!(got, [("Crash on empty", Tier::Fix), ("Number lost", Tier::Ask)]);
    let asked = report.findings[1].check.as_ref().unwrap();
    assert_eq!((asked.reading, asked.passage_found), (Reading::Open, true));
    assert!(report.findings[1].why.contains("one reading"), "{}", report.findings[1].why);
    let fixed = report.findings[0].check.as_ref().unwrap();
    assert_eq!((fixed.reading, fixed.passage.as_str()), (Reading::One, ""));
    let text = page::report_markdown(&report);
    assert!(text.contains("> Spell out the numbers.\n\nWritten in request. Read another way, the code is right: Words were asked for"), "{text}");

    // When that step fails, the findings stay to be fixed, and the report says so.
    agents.readings("claude", &json!("no"));
    let report = agents.review(repo.path(), &request).unwrap();
    assert!(report.findings.iter().all(|f| f.tier == Tier::Fix));
    assert!(report.notes.iter().any(|note| note.contains("one reading of the request")));
}

#[test]
fn codex_also_tries_to_get_past_the_changes_filters() {
    let agents = Agents::new();
    agents.install("claude", &review(json!([])), &NO_PAIRS(), 0);
    agents.install("codex", &review(json!([])), &NO_PAIRS(), 0);
    agents.focused(
        "codex",
        &json!({ "filters": ["Digits must not reach the reader."], "outputs": [], "findings": [
            { "title": "A digit in a heading gets through", "file": "src/lib.rs", "line": 20,
              "input": "# 20 things", "trace": "src/lib.rs:20 only spells out whole lines.",
              "consequence": "The reader is shown a digit." },
            { "title": "No trace given", "file": "src/lib.rs", "line": 20, "input": "x" },
        ] }),
    );
    let repo = repository();
    let report = agents.review(repo.path(), &ReviewRequest::default()).unwrap();
    // It is one reviewer's finding, rated by what it is and not by how odd the input.
    let found = &report.findings[0];
    assert_eq!(
        (report.findings.len(), found.tier, found.severity),
        (1, Tier::Fix, Severity::Major)
    );
    assert_eq!(found.reviewers, ["Codex"]);
    assert!(
        found.failure_scenario.starts_with("Input: # 20 things\n"),
        "{}",
        found.failure_scenario
    );
    assert_eq!(report.focused.as_ref().map(|run| run.reported), Some(1));
    assert_eq!(report.reviewers[1].reported, 0);
    // It reads the change itself: no diff, no request.
    let asked = agents.read("codex.focused-prompt");
    assert!(asked.starts_with("You are doing one focused pass") && !asked.contains("line twenty"));

    // Failing, it costs the review nothing but a note.
    agents.focused("codex", &json!("quota exceeded"));
    let report = agents.review(repo.path(), &ReviewRequest::default()).unwrap();
    assert!(report.findings.is_empty() && report.focused.unwrap().error.is_some());
    assert!(report.notes.iter().any(|note| note.contains("get past the change's filters")));

    // Without Codex among the reviewers it is not run.
    let alone = Agents::new();
    alone.install("claude", &review(json!([])), &NO_PAIRS(), 0);
    let report = alone.review(repo.path(), &ReviewRequest::default()).unwrap();
    assert!(report.focused.is_none() && alone.read("claude.focused-prompt").is_empty());
}

#[test]
fn what_would_be_serious_to_leave_comes_first_under_ask_first() {
    let agents = Agents::new();
    let found = review(json!([
        finding("Crash on empty", 3, "crash", "normal_use"),
        finding("Number lost", 20, "wrong_result", "normal_use"),
    ]));
    let pairs = json!({ "pairs": [{ "a": "A1", "b": "B1" }, { "a": "A2", "b": "B2" }] });
    agents.install("claude", &found, &pairs, 0);
    let meant = |key: &str| json!({ "key": key, "holds": "yes", "cause": "new_path", "intent": "none", "harm": "serious" });
    agents.checks("claude", &json!({ "findings": [meant("F1"), meant("F2")] }));
    let repo = repository();
    // Unrated, they are in their usual order, and nothing is said.
    let report = agents.review(repo.path(), &ReviewRequest::default()).unwrap();
    let titles = |report: &ReviewReport| -> Vec<String> {
        report.findings.iter().map(|f| f.title.clone()).collect()
    };
    assert_eq!(titles(&report), ["Crash on empty", "Number lost"]);
    assert!(!page::report_markdown(&report).contains("Serious if left"));

    agents.harms(
        "claude",
        &json!({ "findings": [
            { "key": "F1", "harm": "limited", "because": "The user sees the error." },
            { "key": "F2", "harm": "serious", "reach": "unusual", "because": "The total is stored wrong." },
        ] }),
    );
    let report = agents.review(repo.path(), &ReviewRequest::default()).unwrap();
    assert_eq!(titles(&report), ["Number lost", "Crash on empty"]);
    assert!(report.findings.iter().all(|f| f.tier == Tier::Ask));
    let text = page::report_markdown(&report);
    assert!(text.contains("Serious if left: The total is stored wrong."), "{text}");
    assert_eq!(text.matches("Serious if left").count(), 1);
}

#[test]
fn what_the_change_did_not_cause_is_a_follow_up_until_the_user_decides() {
    let agents = Agents::new();
    let paths = Paths::new(agents.dir.path().join("data"));
    let mut old = finding("Number lost", 20, "wrong_result", "normal_use");
    old["origin"] = json!("pre_existing");
    let pairs = json!({ "pairs": [{ "a": "A1", "b": "B1" }] });
    agents.install("claude", &review(json!([old])), &pairs, 0);
    let checked = |cause: &str, intent: &str| json!({ "findings": [{ "key": "F1", "holds": "yes", "cause": cause, "intent": intent, "why": "Same on main." }] });
    let repo = repository();
    let placed = || {
        let report = agents.review(repo.path(), &ReviewRequest::default()).unwrap();
        let found = report.findings[0].clone();
        assert_eq!(report.findings.len(), 1);
        (report, found)
    };
    // Nobody has looked into it: it is not offered.
    let (_, found) = placed();
    assert_eq!((found.tier, found.withheld_as), (Tier::Withheld, Some(WithheldAs::PreExisting)));
    // Said to be meant, with nothing found written to say so: offered.
    agents.checks("claude", &checked("before", "stated"));
    assert_eq!(placed().1.tier, Tier::FollowUp);
    // The check says it is the change's after all: not one for later.
    agents.checks("claude", &checked("change", "none"));
    let (report, found) = placed();
    assert_eq!(found.tier, Tier::Ask);
    let text = page::report_markdown(&report);
    assert!(
        text.contains("The rules had withheld it as not this change's")
            && !text.contains("quotation"),
        "{text}"
    );

    agents.checks("claude", &checked("before", "none"));
    agents.harms(
        "claude",
        &json!({ "findings": [{ "key": "F1", "harm": "serious", "because": "Data goes." }] }),
    );
    let (report, found) = placed();
    assert_eq!((found.tier, found.withheld_as), (Tier::FollowUp, None));
    let text = page::report_markdown(&report);
    assert!(
        text.contains("## Follow-ups (1)") && text.contains("Serious if left: Data goes."),
        "{text}"
    );
    // Follow-ups alone are not "no findings".
    assert!(text.contains("**Nothing to fix or ask about.**") && !text.contains("No findings"));
    assert!(text.contains("Nothing here needs fixing before a pull request"), "{text}");
    let prompt = follow_ups::session_prompt(&found);
    assert!(
        prompt.contains("> Where: src/lib.rs:20")
            && prompt.contains("> Checked against the code: Same on main."),
        "{prompt}"
    );

    // Decided, it is not raised again, until that is taken back.
    let (report, found) = follow_ups::find(&paths, &report.id, "f1").unwrap();
    follow_ups::decide(&paths, &report, &found, follow_ups::Action::Discard, None).unwrap();
    let (_, again) = placed();
    assert_eq!((again.tier, again.withheld_as), (Tier::Withheld, Some(WithheldAs::AlreadyDecided)));
    // Another repository's decisions are its own.
    let other = follow_ups::repository_of(repository().path());
    assert!(follow_ups::decisions(&paths, &other).is_empty());
    // One decision settles one finding, whatever the pairing says.
    // (The one agent reviews twice, so one of the two comes back twice.)
    let mut other = old.clone();
    other["title"] = json!("Another number lost");
    let twice = json!({ "pairs": [{ "a": "A1", "b": "B1" }, { "a": "A2", "b": "B1" }] });
    agents.install("claude", &review(json!([old, other])), &twice, 0);
    agents.checks(
        "claude",
        &json!({ "findings": [
        { "key": "F1", "holds": "yes", "cause": "before", "intent": "none", "why": "Same." },
        { "key": "F2", "holds": "yes", "cause": "before", "intent": "none", "why": "Same." }, { "key": "F3", "holds": "yes", "cause": "before", "intent": "none", "why": "Same." },
    ] }),
    );
    let both = agents.review(repo.path(), &ReviewRequest::default()).unwrap();
    assert_eq!(both.in_tier(Tier::FollowUp).count(), 2);
    assert_eq!(both.withheld_counts(), [(WithheldAs::AlreadyDecided, 1)]);
    // A worktree since removed still says which repository it was of.
    assert_eq!(report.repository.as_deref(), Some(follow_ups::repository_of(repo.path()).as_str()));
    let gone = ReviewReport { worktree: "/gone".into(), ..report.clone() };
    assert_eq!(follow_ups::repository(&gone), follow_ups::repository(&report));

    agents.install("claude", &review(json!([old])), &pairs, 0);
    agents.checks("claude", &checked("before", "none"));
    follow_ups::undo(&paths, &report, &found).unwrap();
    assert_eq!(placed().1.tier, Tier::FollowUp);
    assert!(follow_ups::find(&paths, &report.id, "F9").is_err());
}

#[test]
fn a_clean_change_gets_an_empty_report() {
    let agents = Agents::new();
    agents.install("claude", &review(json!([])), &NO_PAIRS(), 0);
    let repo = repository();
    let report = agents.review(repo.path(), &ReviewRequest::default()).unwrap();
    assert!(report.findings.is_empty());
    // One agent installed: it reviews twice.
    let reviewers: Vec<&str> = report.reviewers.iter().map(|r| r.agent.as_str()).collect();
    assert_eq!(reviewers, ["Claude 1", "Claude 2"]);
    // With nothing to pair, the pairing step is not run.
    assert_eq!(agents.read("claude.pairing-prompt"), "");
}

#[test]
fn one_reviewer_failing_leaves_one_reviewers_review() {
    let agents = Agents::new();
    let found = review(json!([finding("Number lost", 20, "wrong_result", "normal_use")]));
    agents.install("claude", &found, &NO_PAIRS(), 0);
    agents.install("codex", &json!("quota exceeded"), &NO_PAIRS(), 1);
    let repo = repository();
    let report = agents.review(repo.path(), &ReviewRequest::default()).unwrap();
    assert_eq!(report.findings.len(), 1);
    assert_eq!((report.findings[0].tier, report.findings[0].corroborated), (Tier::Fix, false));
    assert!(report.reviewers[1].error.is_some());
    assert!(report.notes[0].contains("Codex did not finish"), "{:?}", report.notes);
}

/// Claude is installed on many SSH hosts where it is not signed in.
#[test]
fn an_agent_that_could_not_review_is_not_left_to_check() {
    let agents = Agents::new();
    agents.install("claude", &json!("Not logged in"), &NO_PAIRS(), 1);
    let found = review(json!([finding("Number lost", 20, "wrong_result", "normal_use")]));
    agents.install("codex", &found, &NO_PAIRS(), 0);
    let holds = json!({ "key": "F1", "holds": "yes", "cause": "change", "intent": "none" });
    agents.checks("codex", &json!({ "findings": [holds] }));
    let repo = repository();
    let one = agents.review_again(repo.path(), &ReviewRequest::default()).unwrap();
    assert_eq!(one.checker.as_deref(), Some("Codex"));
    assert_eq!(one.findings[0].tier, Tier::Fix);
    assert_eq!(one.findings[0].check.as_ref().unwrap().holds, Holds::Yes);
    let said = |report: &ReviewReport| {
        report.notes.iter().any(|note| {
            note == "Codex checked the findings, because Claude did not finish its review."
        })
    };
    assert!(said(&one), "{:?}", one.notes);

    // Nor to say how the earlier findings stand.
    edit_after_review(repo.path());
    agents.install("codex", &review(json!([])), &NO_PAIRS(), 0);
    let still = json!({ "key": "F1", "standing": "still_present", "why": "It is a word yet." });
    agents.standings("codex", &json!({ "findings": [still] }));
    let two = agents.review_again(repo.path(), &ReviewRequest::default()).unwrap();
    let carried = two.findings[0].carried.as_ref().unwrap();
    assert_eq!(carried.standing, Standing::StillPresent, "{:?}", two.notes);
    assert_eq!(two.checker.as_deref(), Some("Codex"));
    assert!(said(&two), "{:?}", two.notes);
}

/// Named alone, Codex reviews twice and Claude is first asked to check.
#[test]
fn a_checker_that_was_not_a_reviewer_and_does_not_answer_is_replaced() {
    let mut agents = Agents::new();
    agents.config.set_review_telemetry_enabled(true);
    agents.install("claude", &json!("Not logged in"), &NO_PAIRS(), 1);
    let found = review(json!([finding("Number lost", 20, "wrong_result", "normal_use")]));
    let paired = json!({ "pairs": [{ "a": "A1", "b": "B1" }] });
    agents.install("codex", &found, &paired, 0);
    let holds = json!({ "key": "F1", "holds": "yes", "cause": "change", "intent": "none" });
    agents.checks("codex", &json!({ "findings": [holds] }));
    let repo = repository();
    let request = ReviewRequest { reviewers: vec![ReviewAgentKind::Codex], ..Default::default() };
    let one = agents.review_again(repo.path(), &request).unwrap();
    let said = "Codex checked the findings, because Claude did not answer.";
    assert_eq!(one.checker.as_deref(), Some("Codex"));
    assert_eq!(one.findings[0].check.as_ref().unwrap().holds, Holds::Yes);
    assert!(one.notes.iter().any(|note| note == said), "{:?}", one.notes);
    // The attempt that failed is in the statistics, as its time is.
    let paths = Paths::new(agents.dir.path().join("data"));
    let events = crate::review_stats::read_events(&paths.review_telemetry_file());
    let ReviewTelemetryEvent::ChangeReviewCompleted(counted) = &events[0] else {
        panic!("{events:?}");
    };
    assert_eq!((counted.check_batches, counted.check_batch_failures), (2, 1));

    // Nor does it leave the earlier findings unanswered for.
    edit_after_review(repo.path());
    agents.install("codex", &review(json!([])), &NO_PAIRS(), 0);
    let still = json!({ "key": "F1", "standing": "still_present", "why": "It is a word yet." });
    agents.standings("codex", &json!({ "findings": [still] }));
    let two = agents.review_again(repo.path(), &request).unwrap();
    let carried = two.findings[0].carried.as_ref().unwrap();
    assert_eq!(carried.standing, Standing::StillPresent, "{:?}", two.notes);
    assert_eq!(two.checker.as_deref(), Some("Codex"));
    assert!(two.notes.iter().any(|note| note == said), "{:?}", two.notes);
}

/// A checker can answer for the earlier findings and still fail its review.
#[test]
fn the_one_who_said_how_earlier_findings_stand_is_named_as_the_checker() {
    let agents = Agents::new();
    let found = review(json!([finding("Number lost", 20, "wrong_result", "normal_use")]));
    agents.install("claude", &found, &json!({ "pairs": [{ "a": "A1", "b": "B1" }] }), 0);
    agents.install("codex", &found, &NO_PAIRS(), 0);
    let repo = repository();
    agents.review_again(repo.path(), &ReviewRequest::default()).unwrap();

    edit_after_review(repo.path());
    agents.install("claude", &json!("I would rather not."), &NO_PAIRS(), 0);
    agents.install("codex", &review(json!([])), &NO_PAIRS(), 0);
    let still = json!({ "key": "F1", "standing": "still_present", "why": "It is a word yet." });
    agents.standings("claude", &json!({ "findings": [still] }));
    let two = agents.review_again(repo.path(), &ReviewRequest::default()).unwrap();
    assert!(two.reviewers[0].error.is_some());
    let carried = two.findings[0].carried.as_ref().unwrap();
    assert_eq!(carried.standing, Standing::StillPresent, "{:?}", two.notes);
    assert_eq!(two.checker.as_deref(), Some("Claude"));
    assert!(!two.notes.iter().any(|note| note.contains("Codex checked")), "{:?}", two.notes);
}

#[test]
fn a_failed_pairing_step_falls_back_to_wording() {
    let agents = Agents::new();
    let found = review(json!([finding("Number lost", 20, "wrong_result", "normal_use")]));
    agents.install("claude", &found, &json!("I cannot compare these."), 0);
    let repo = repository();
    let report = agents.review(repo.path(), &ReviewRequest::default()).unwrap();
    // The same words at the same place still pair.
    assert_eq!(report.findings.len(), 1);
    assert!(report.findings[0].corroborated);
    assert!(report.notes.iter().any(|note| note.contains("matched by their wording")));
    // The check answered nothing: the finding stays, marked as not checked.
    assert_eq!((report.findings[0].tier, report.checker.as_deref()), (Tier::Fix, None));
    assert!(report.notes.iter().any(|note| note.contains("was not checked")), "{:?}", report.notes);
}

#[test]
fn no_reviewer_and_no_agent_are_errors() {
    let agents = Agents::new();
    let repo = repository();
    let error = agents.review(repo.path(), &ReviewRequest::default()).unwrap_err();
    assert!(error.contains("No agent to review with"), "{error}");

    agents.install("claude", &json!({ "note": "no findings key" }), &NO_PAIRS(), 0);
    let error = agents.review(repo.path(), &ReviewRequest::default()).unwrap_err();
    assert!(error.starts_with("Neither reviewer finished"), "{error}");
}

#[test]
fn replies_are_read_leniently() {
    let reply = json!({
        "summary": ["Checked a.", "Checked b."],
        "findings": [
            { "title": "T", "line": "42", "consequence": "Data Loss", "trigger": "REALISTIC",
              "origin": null, "security": "yes", "evidence": ["a", "b"], "caused_by_line": null },
            { "title": "", "failure_scenario": "  " },
        ]
    });
    let review = parse_review(&reply.to_string()).unwrap();
    assert_eq!(review.summary, "Checked a.\nChecked b.");
    assert_eq!(review.findings.len(), 1);
    let finding = &review.findings[0];
    assert_eq!(
        (finding.line, finding.consequence, finding.trigger),
        (42, Consequence::DataLoss, Trigger::NormalUse)
    );
    assert_eq!(
        (finding.origin, finding.security, finding.evidence.as_str()),
        (Origin::Unclear, true, "a\nb")
    );

    let pairs = json!({ "pairs": [{ "a": "A2", "b": "b1" }, { "a": "B1", "b": "A1" }, { "a": "A0", "b": "B1" }] });
    assert_eq!(parse_pairs(&pairs.to_string()).unwrap(), [(1, 0)]);

    let checks = json!({ "findings": [
        { "key": " f3 ", "holds": true, "cause": "Before", "intent": null, "quote": ["a", "b"] },
        { "key": "F4" },
    ] });
    let checks = parse_checks(&checks.to_string()).unwrap();
    // A bare `true` is not one of the answers asked for.
    assert_eq!((checks["F3"].holds, checks["F3"].cause), (Holds::Unsure, Cause::Before));
    assert_eq!((checks["F3"].intent, checks["F3"].quote.as_str()), (Intent::None, "a\nb"));
    assert_eq!((checks["F4"].holds, checks["F4"].cause), (Holds::Unsure, Cause::Unclear));
    assert!(parse_checks(r#"{"summary":"none"}"#).is_err());

    // A reply in some other shape is a failure, not an empty answer.
    assert!(parse_pairs(r#"{"pairs":[]}"#).unwrap().is_empty());
    assert!(parse_pairs(r#"{"pairs":[{"a":1,"b":2}]}"#).is_err());
    assert!(parse_review(r#"{"findings":[]}"#).unwrap().findings.is_empty());
    assert!(parse_review(r#"{"findings":[{"description":"It breaks."}]}"#).is_err());
}

#[test]
fn review_saves_point_in_time_file_snapshots_and_cleans_up_live_progress() {
    let agents = Agents::new();
    let found = review(json!([finding("Number lost", 3, "wrong_result", "normal_use")]));
    agents.install("claude", &found, &json!({ "pairs": [{ "a": "A1", "b": "B1" }] }), 0);

    let repo = repository();
    let paths = Paths::new(agents.dir.path().join("data"));
    let request = ReviewRequest {
        request: Some("Spell out numbers."),
        invoked_by: Some("mcp"),
        ..Default::default()
    };
    let report = agents.review(repo.path(), &request).unwrap();

    // Live progress file is cleaned up on completion.
    assert!(progress::list_active_reviews(&paths, None).is_empty());
    assert_eq!(report.invoked_by.as_deref(), Some("mcp"));
    assert_eq!(report.request.as_deref(), Some("Spell out numbers."));

    // Snapshot file exists with 0600 permissions and is excluded from list_reports.
    let snap_path =
        agents.dir.path().join("data/change-reviews").join(format!("{}.snapshot.json", report.id));
    assert!(snap_path.is_file());
    assert_eq!(std::fs::metadata(&snap_path).unwrap().permissions().mode() & 0o777, 0o600);
    let listed = progress::list_reports(&paths, Some(&report.worktree));
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].id, report.id);

    // Overwrite src/lib.rs on disk after the review ran: the snapshot still
    // shows the exact uncommitted working-tree state (`line three`) from review time.
    std::fs::write(repo.path().join("src/lib.rs"), "completely rewritten later\n").unwrap();
    let resolved = snapshot::load_file_at_review(&paths, &report, "src/lib.rs").unwrap();
    assert_eq!(resolved.origin, snapshot::FileSnapshotOrigin::ReviewSnapshot);
    assert!(resolved.content.contains("line three"), "{}", resolved.content);
    assert!(!resolved.content.contains("completely rewritten later"));
    assert!(resolved.diff.is_some());

    // Without a snapshot (older report), fallback reads from git commit `report.head`.
    std::fs::remove_file(&snap_path).unwrap();
    let fallback = snapshot::load_file_at_review(&paths, &report, "src/lib.rs").unwrap();
    assert!(matches!(fallback.origin, snapshot::FileSnapshotOrigin::GitCommit(_)));
    assert!(fallback.content.contains("line twenty"), "{}", fallback.content);
    assert!(!fallback.content.contains("completely rewritten later"));

    // Source location parser accepts file:line, `file (symbol)`, files with spaces,
    // and filenames starting with `request`, while ignoring request citations or escaping paths.
    assert_eq!(
        snapshot::parse_source_location(repo.path(), "src/lib.rs:20-25"),
        Some(("src/lib.rs".to_owned(), Some(20)))
    );
    assert_eq!(
        snapshot::parse_source_location(repo.path(), "src/lib.rs (some_function)"),
        Some(("src/lib.rs".to_owned(), None))
    );
    assert_eq!(
        snapshot::parse_source_location(repo.path(), "docs/Design Notes.md:12"),
        Some(("docs/Design Notes.md".to_owned(), Some(12)))
    );
    assert_eq!(
        snapshot::parse_source_location(repo.path(), "docs/Design Notes.md:12 (overview)"),
        Some(("docs/Design Notes.md".to_owned(), Some(12)))
    );
    assert_eq!(
        snapshot::parse_source_location(repo.path(), "request.rs:12"),
        Some(("request.rs".to_owned(), Some(12)))
    );
    assert_eq!(
        snapshot::parse_source_location(repo.path(), "requests/client.py:20"),
        Some(("requests/client.py".to_owned(), Some(20)))
    );
    assert_eq!(snapshot::parse_source_location(repo.path(), "request"), None);
    assert_eq!(snapshot::parse_source_location(repo.path(), "request (paragraph 2)"), None);
    assert_eq!(snapshot::parse_source_location(repo.path(), "Request: section 1"), None);
    assert_eq!(snapshot::parse_source_location(repo.path(), "../secrets:1"), None);
}

#[test]
fn snapshot_respects_clean_filters_strict_text_and_non_withheld_augmentation() {
    use std::collections::BTreeMap;

    let repo = repository();
    // Configure a .gitattributes clean filter on secrets.cfg, plus a file with a NUL byte past 8 KiB
    // and an invalid-UTF-8 file, plus a gitignored .env.local.
    std::fs::write(repo.path().join(".gitattributes"), "secrets.cfg filter=redact\n").unwrap();
    std::fs::write(repo.path().join(".gitignore"), ".env.local\n").unwrap();
    std::fs::write(repo.path().join("secrets.cfg"), "token=raw-plaintext\n").unwrap();
    std::fs::write(repo.path().join(".env.local"), "API_KEY=do-not-archive\n").unwrap();
    let mut late_nul = vec![b'a'; 9000];
    late_nul.push(0);
    std::fs::write(repo.path().join("late_nul.txt"), &late_nul).unwrap();
    std::fs::write(repo.path().join("bad_utf8.txt"), [0x61, 0xff, 0xfe, 0x0a]).unwrap();
    // An unchanged tracked policy file to test review-start augmentation via HEAD.
    std::fs::write(repo.path().join("policy.md"), "Retries are forbidden.\n").unwrap();
    super::scope::tests::sh(
        repo.path(),
        "git add .gitattributes .gitignore secrets.cfg late_nul.txt bad_utf8.txt policy.md && git commit -q -m 'attrs and binary'",
    );
    // Modify secrets.cfg in working copy so it's in the diff.
    std::fs::write(repo.path().join("secrets.cfg"), "token=edited-plaintext\n").unwrap();

    let scope = super::scope::tests::scope(repo.path());
    let mut snap = snapshot::capture_initial_snapshot("cr-strict-1", &scope);
    // Clean-filtered file, NUL-past-8KiB file, and invalid-UTF-8 file must all be excluded.
    assert!(!snap.files.contains_key("secrets.cfg"), "clean-filtered file must not be archived");
    assert!(!snap.files.contains_key("late_nul.txt"), "NUL byte past 8 KiB must be rejected");
    assert!(!snap.files.contains_key("bad_utf8.txt"), "invalid UTF-8 must be rejected");

    // Edit policy.md mid-review (after HEAD) — augmentation must read HEAD's review-start bytes!
    std::fs::write(repo.path().join("policy.md"), "Retries are required.\n").unwrap();
    let withheld_env = Finding {
        architecture: false,
        id: "F1".to_owned(),
        tier: Tier::Withheld,
        severity: Severity::Minor,
        title: "Out of scope".to_owned(),
        file: ".env.local".to_owned(),
        line: 1,
        failure_scenario: String::new(),
        consequence: Consequence::Unclear,
        trigger: Trigger::Unclear,
        origin: Origin::PreExisting,
        evidence: String::new(),
        rule: String::new(),
        security: false,
        focused: false,
        reviewers: vec!["Claude".to_owned()],
        corroborated: false,
        grounded: false,
        why: String::new(),
        withheld_as: Some(WithheldAs::OutOfScope),
        check: None,
        carried: None,
    };
    let ask_policy = Finding {
        architecture: false,
        id: "F2".to_owned(),
        tier: Tier::Ask,
        severity: Severity::Major,
        title: "Retries".to_owned(),
        file: "src/lib.rs".to_owned(),
        line: 1,
        failure_scenario: String::new(),
        consequence: Consequence::WrongResult,
        trigger: Trigger::NormalUse,
        origin: Origin::Introduced,
        evidence: String::new(),
        rule: String::new(),
        security: false,
        focused: false,
        reviewers: vec!["Claude".to_owned()],
        corroborated: false,
        grounded: true,
        why: String::new(),
        withheld_as: None,
        check: Some(Check {
            holds: Holds::Yes,
            cause: Cause::Change,
            intent: Intent::Stated,
            quote: "Retries are forbidden.".to_owned(),
            source: "policy.md:1".to_owned(),
            quote_found: true,
            ..Default::default()
        }),
        carried: None,
    };
    snap.files.remove("policy.md");
    snapshot::augment_snapshot_for_findings(repo.path(), &[withheld_env, ask_policy], &mut snap);
    // Withheld finding's ignored file must NOT be archived.
    assert!(!snap.files.contains_key(".env.local"));
    // Non-withheld checker citation captures HEAD (review-start) content, not mid-review edit!
    let policy = snap.files.get("policy.md").expect("policy.md augmented from HEAD");
    assert_eq!(policy.content, "Retries are forbidden.\n");
    let _ = BTreeMap::<String, String>::new();
}

#[test]
fn snapshot_rejects_symlinks_and_binary_git_fallback_and_preserves_deleted_diff() {
    use std::collections::BTreeMap;

    let repo = repository();
    let outside = tempfile::tempdir().unwrap();
    let secret = outside.path().join("secret.txt");
    std::fs::write(&secret, "TOP SECRET\n").unwrap();

    // Add a symlink pointing outside the worktree, a binary file, and delete a tracked file.
    std::os::unix::fs::symlink(&secret, repo.path().join("leak.txt")).unwrap();
    std::fs::write(repo.path().join("data.bin"), b"\x00\x01\x02binary").unwrap();
    super::scope::tests::sh(
        repo.path(),
        "git add leak.txt data.bin && git rm -q src/new.rs && git commit -q -m 'link bin del'",
    );

    let scope = super::scope::tests::scope(repo.path());
    let snap = snapshot::capture_initial_snapshot("cr-sec-1", &scope);
    // Symlink target must NEVER be archived into the snapshot, nor the binary file.
    assert!(!snap.files.contains_key("leak.txt"), "symlink should be skipped");
    assert!(!snap.files.contains_key("data.bin"), "binary file should be skipped");

    let paths = Paths::new(outside.path().join("data"));
    let report = ReviewReport {
        schema_version: REPORT_SCHEMA_VERSION,
        id: "cr-sec-1".to_owned(),
        worktree: scope.worktree.to_string_lossy().into_owned(),
        repository: None,
        base_name: scope.base_name.clone(),
        base: scope.base.clone(),
        head: scope.head.clone(),
        created_at_ms: 1,
        files_changed: scope.files.len(),
        additions: scope.additions(),
        deletions: scope.deletions(),
        reviewers: Vec::new(),
        focused: None,
        checker: None,
        stages: None,
        request: None,
        invoked_by: None,
        reviewed_tree: None,
        round: None,
        harm_stage: None,
        findings: Vec::new(),
        notes: Vec::new(),
    };
    snapshot::save_snapshot(&paths, &snap).unwrap();

    // Binary file is also rejected by the git show fallback.
    let bin_err = snapshot::load_file_at_review(&paths, &report, "data.bin").unwrap_err();
    assert!(bin_err.contains("binary"), "{bin_err}");

    // Deleted file retains its saved deletion diff instead of failing.
    let deleted_snap = snapshot::ReviewSnapshot {
        review_id: "cr-del-1".to_owned(),
        worktree: report.worktree.clone(),
        base: report.base.clone(),
        head: report.head.clone(),
        diff_text: "diff --git a/removed.rs b/removed.rs\ndeleted file mode 100644\n--- a/removed.rs\n+++ /dev/null\n@@ -1,2 +0,0 @@\n-fn gone() {}\n-fn also_gone() {}\n".to_owned(),
        diff_truncated: true,
        files: BTreeMap::new(),
    };
    snapshot::save_snapshot(&paths, &deleted_snap).unwrap();
    let del_report = ReviewReport { id: "cr-del-1".to_owned(), ..report };
    let resolved = snapshot::load_file_at_review(&paths, &del_report, "removed.rs").unwrap();
    assert_eq!(resolved.origin, snapshot::FileSnapshotOrigin::DeletedInReview);
    assert!(resolved.file_missing);
    assert!(resolved.diff_truncated);
    assert!(resolved.diff.is_some());

    // An uncommitted deletion (file still exists in HEAD!) shows DeletedInReview instead of HEAD.
    let uncomm_del_snap = snapshot::ReviewSnapshot {
        review_id: "cr-uncomm-del".to_owned(),
        worktree: del_report.worktree.clone(),
        base: del_report.base.clone(),
        head: del_report.head.clone(),
        diff_text: "diff --git a/src/lib.rs b/src/lib.rs\ndeleted file mode 100644\n--- a/src/lib.rs\n+++ /dev/null\n@@ -1,1 +0,0 @@\n-line 1\n".to_owned(),
        diff_truncated: false,
        files: BTreeMap::new(),
    };
    snapshot::save_snapshot(&paths, &uncomm_del_snap).unwrap();
    let uncomm_report = ReviewReport { id: "cr-uncomm-del".to_owned(), ..del_report.clone() };
    let resolved = snapshot::load_file_at_review(&paths, &uncomm_report, "src/lib.rs").unwrap();
    assert_eq!(resolved.origin, snapshot::FileSnapshotOrigin::DeletedInReview);
    assert!(resolved.file_missing);

    // A modified file without a file body (e.g. archived worktree + over budget) is DiffOnly, not DeletedInReview.
    let diff_only_snap = snapshot::ReviewSnapshot {
        review_id: "cr-diff-only".to_owned(),
        worktree: "/nonexistent/archived-wt".to_owned(),
        base: "a".to_owned(),
        head: "b".to_owned(),
        diff_text: "diff --git a/first.rs b/first.rs\n--- a/first.rs\n+++ b/first.rs\n@@ -1,1 +1,1 @@\n-a\n+b\ndiff --git a/second.rs b/second.rs\n--- a/second.rs\n+++ b/second.rs\n@@ -1,1 +1,1 @@\n-c\n+d\n".to_owned(),
        diff_truncated: true,
        files: BTreeMap::new(),
    };
    snapshot::save_snapshot(&paths, &diff_only_snap).unwrap();
    let diff_only_report = ReviewReport {
        id: "cr-diff-only".to_owned(),
        worktree: "/nonexistent/archived-wt".to_owned(),
        ..del_report
    };
    let first = snapshot::load_file_at_review(&paths, &diff_only_report, "first.rs").unwrap();
    assert_eq!(first.origin, snapshot::FileSnapshotOrigin::DiffOnly);
    // Earlier file in a truncated combined diff is complete -> diff_truncated is false!
    assert!(!first.diff_truncated);
    let second = snapshot::load_file_at_review(&paths, &diff_only_report, "second.rs").unwrap();
    assert_eq!(second.origin, snapshot::FileSnapshotOrigin::DiffOnly);
    // Last file in a truncated combined diff was cut -> diff_truncated is true!
    assert!(second.diff_truncated);
}

#[test]
fn active_progress_tracks_stages_filters_by_worktree_and_reaps_dead_pids() {
    use progress::{ReviewProgress, ReviewStage, ReviewerTaskProgress, TaskState};

    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::new(dir.path().join("data"));
    let wt_a = dir.path().join("wt-a");
    let wt_b = dir.path().join("wt-b");
    std::fs::create_dir_all(&wt_a).unwrap();
    std::fs::create_dir_all(&wt_b).unwrap();

    let now = crate::time::now_ms();
    let mut live = ReviewProgress {
        id: "cr-live-a".to_owned(),
        worktree: wt_a.to_string_lossy().into_owned(),
        pid: std::process::id(),
        started_at_ms: now.saturating_sub(15_000),
        updated_at_ms: now,
        stage: ReviewStage::Collecting,
        invoked_by: Some("mcp".to_owned()),
        base_name: Some("main".to_owned()),
        files_changed: 3,
        additions: 40,
        deletions: 5,
        reviewers: vec![
            ReviewerTaskProgress {
                label: "Claude".to_owned(),
                state: TaskState::Running,
                reported: 0,
                error: None,
            },
            ReviewerTaskProgress {
                label: "Codex".to_owned(),
                state: TaskState::Running,
                reported: 0,
                error: None,
            },
        ],
        check_total: 0,
        check_completed: 0,
        findings_so_far: 0,
        detail: None,
    };
    let frac_collect = live.progress_fraction();
    live.stage = ReviewStage::Reviewing;
    let frac_rev_0 = live.progress_fraction();
    live.reviewers[0].state = TaskState::Done;
    live.reviewers[0].reported = 2;
    let frac_rev_1 = live.progress_fraction();
    live.stage = ReviewStage::Pairing;
    let frac_pair = live.progress_fraction();
    live.stage = ReviewStage::Checking;
    live.check_total = 2;
    live.check_completed = 1;
    let frac_check = live.progress_fraction();
    live.stage = ReviewStage::Saving;
    let frac_save = live.progress_fraction();
    assert!(frac_collect < frac_rev_0);
    assert!(frac_rev_0 < frac_rev_1);
    assert!(frac_rev_1 < frac_pair);
    assert!(frac_pair < frac_check);
    assert!(frac_check < frac_save);

    progress::save_progress(&paths, &live).unwrap();
    // Spawn a short-lived process to get a guaranteed-dead PID.
    let mut dead_child =
        std::process::Command::new("/bin/sh").arg("-c").arg("exit 0").spawn().unwrap();
    let dead_pid = dead_child.id();
    let _ = dead_child.wait();
    let stale = ReviewProgress {
        id: "cr-dead-b".to_owned(),
        worktree: wt_b.to_string_lossy().into_owned(),
        pid: dead_pid,
        ..live.clone()
    };
    progress::save_progress(&paths, &stale).unwrap();

    // Dead process entry is reaped automatically; live entry is returned and filtered accurately.
    let all = progress::list_active_reviews(&paths, None);
    assert_eq!(all.len(), 1);
    assert_eq!(all[0].id, "cr-live-a");
    assert_eq!(progress::list_active_reviews(&paths, Some(&wt_a.to_string_lossy())).len(), 1);
    assert!(progress::list_active_reviews(&paths, Some(&wt_b.to_string_lossy())).is_empty());
}

#[test]
fn change_review_telemetry_is_strictly_opt_in_and_records_completion_and_failure() {
    let mut agents = Agents::new();
    let found = review(json!([
        finding("Number lost", 20, "wrong_result", "normal_use"),
        finding("Odd spacing", 20, "style", "normal_use"),
    ]));
    agents.install("claude", &found, &json!({ "pairs": [{ "a": "A1", "b": "B1" }] }), 0);
    agents.checks(
        "claude",
        &json!({ "findings": [{ "key": "F1", "holds": "yes", "cause": "change", "intent": "none", "why": "Drops digit." }] }),
    );
    agents.readings("claude", &json!({ "findings": [{ "key": "F1", "reading": "one" }] }));

    let repo = repository();
    let paths = Paths::new(agents.dir.path().join("data"));

    // Opt-in is off by default: running a review writes no telemetry.
    assert!(!agents.config.review_telemetry_enabled());
    let _ = agents
        .review(repo.path(), &ReviewRequest { source: ReviewSource::Cli, ..Default::default() })
        .unwrap();
    assert!(
        !paths.review_telemetry_file().exists(),
        "telemetry file must not be created when opt-in is off"
    );

    // Enable opt-in: completed and failed reviews are recorded with structured counts.
    agents.config.set_review_telemetry_enabled(true);
    let report = agents
        .review(
            repo.path(),
            &ReviewRequest {
                request: Some("Keep numbers intact."),
                source: ReviewSource::Mcp,
                ..Default::default()
            },
        )
        .unwrap();
    let _ = agents
        .review(
            repo.path(),
            &ReviewRequest {
                base: Some("no-such-ref"),
                source: ReviewSource::App,
                ..Default::default()
            },
        )
        .unwrap_err();

    let events = crate::review_stats::read_events(&paths.review_telemetry_file());
    assert_eq!(events.len(), 2, "{events:#?}");
    match &events[0] {
        ReviewTelemetryEvent::ChangeReviewCompleted(completed) => {
            assert_eq!(completed.review_id, report.id);
            assert_eq!(completed.source, ReviewSource::Mcp);
            assert!(completed.has_request);
            assert_eq!(completed.fix_count, 1);
            assert_eq!(completed.ask_count, 0);
            assert_eq!(completed.withheld_count, 2);
            assert_eq!(completed.fix_corroborated, 1);
            assert_eq!(completed.pairing_mode, "model");
            assert_eq!(completed.pairs_found, 1);
            assert_eq!(completed.checker_agent.as_deref(), Some("Claude"));
            assert_eq!(completed.reviewers.len(), 2);
        }
        other => panic!("expected ChangeReviewCompleted, got {other:?}"),
    }
    match &events[1] {
        ReviewTelemetryEvent::ChangeReviewFailed { source, error_kind, .. } => {
            assert_eq!(*source, ReviewSource::App);
            assert!(!error_kind.is_empty());
        }
        other => panic!("expected ChangeReviewFailed, got {other:?}"),
    }
}

fn arch_repository(count: usize, freeze: bool) -> tempfile::TempDir {
    use std::fs::{create_dir_all, write};
    let repo = tempfile::tempdir().unwrap();
    let root = repo.path();
    create_dir_all(root.join(".tempest")).unwrap();
    create_dir_all(root.join("a")).unwrap();
    create_dir_all(root.join("b")).unwrap();
    write(
        root.join(".tempest/architecture.toml"),
        r#"
version=1
[[modules]]
name="a"
paths=["a/**"]
remediation="Call the adapter owned by A."
[[modules]]
name="b"
paths=["b/**"]
entrypoints=["b/index.ts"]
"#,
    )
    .unwrap();
    write(root.join("b/index.ts"), "export const dep = 1;\n").unwrap();
    let caller = "// Keep the adapter direct during migration.\nimport {dep} from '../b';\n";
    for n in 0..count {
        write(root.join(format!("a/c{n}.ts")), if freeze { caller } else { "// pending\n" })
            .unwrap();
    }
    if freeze {
        crate::arch::check::freeze_ratchet(root, None).unwrap();
    }
    scope::tests::sh(root, "git init -q -b main && git add . && git commit -qm base");
    for n in 0..count {
        write(root.join(format!("a/c{n}.ts")), format!("{caller}export const n = {n};\n")).unwrap();
    }
    repo
}

#[test]
fn arch_facts_survive_a_negative_checker_and_require_written_intent() {
    let agents = Agents::new();
    agents.install("claude", &review(json!([])), &NO_PAIRS(), 0);
    let repo = arch_repository(1, false);
    let req = ReviewRequest {
        base: Some("HEAD"),
        request: Some("Wire the adapter directly."),
        ..Default::default()
    };
    for (intent, quote, source, expected) in [
        ("none", "", "", Tier::Fix),
        ("stated", "Wire the adapter directly.", "request", Tier::Ask),
        ("stated", "Wire the adapter indirectly.", "request", Tier::Fix),
        ("stated", "Keep the adapter direct during migration.", "a/c0.ts:1", Tier::Ask),
        ("stated", "import {dep} from '../b';", "a/c0.ts:2", Tier::Fix),
    ] {
        agents.checks("claude", &json!({"findings":[{"key":"F1","holds":"no","cause":"before","intent":intent,"quote":quote,"source":source}]}));
        let report = agents.review(repo.path(), &req).unwrap();
        assert_eq!(report.findings.len(), 1);
        let f = &report.findings[0];
        assert!(f.architecture && f.title.contains("a/c0.ts:2 → b/index.ts"));
        assert!(f.failure_scenario.contains("Call the adapter owned by A."));
        assert_eq!(f.tier, expected, "{f:?}");
        let check = f.check.as_ref().unwrap();
        assert_eq!((check.holds, check.cause), (Holds::Yes, Cause::Change));
        if expected == Tier::Ask {
            assert!(check.quote_found);
        }
    }
    agents.checks(
        "claude",
        &json!({"findings":[{"key":"F1","holds":"unsure","cause":"before","intent":"none"}]}),
    );
    agents.readings("claude", &json!({"findings":[{"key":"F1","reading":"open","quote":"Wire the adapter directly.","source":"request","other_reading":"The request may explicitly require a shortcut."}]}));
    let report = agents.review(repo.path(), &req).unwrap();
    assert_eq!(report.findings[0].tier, Tier::Ask);
    assert!(report.findings[0].check.as_ref().unwrap().passage_found);
}

#[test]
fn arch_reviews_base_policy_without_an_unchecked_cap_and_silences_frozen_debt() {
    let agents = Agents::new();
    agents.install("codex", &review(json!([])), &NO_PAIRS(), 0);
    let req = ReviewRequest { base: Some("HEAD"), ..Default::default() };
    let repo = arch_repository(7, false);
    std::fs::remove_file(repo.path().join(".tempest/architecture.toml")).unwrap();
    let report = agents.review(repo.path(), &req).unwrap();
    assert_eq!(report.findings.len(), 7);
    assert!(report.findings.iter().all(|f| f.architecture && f.tier == Tier::Fix));
    let legacy = arch_repository(1, true);
    let report = agents.review(legacy.path(), &req).unwrap();
    assert!(report.findings.is_empty());
}

#[test]
fn a_reading_answer_about_a_finding_another_batch_was_asked_about_is_not_taken() {
    let agents = Agents::new();
    let titles =
        ["One", "Two", "Three", "Four", "Five", "Six", "Seven", "Eight", "Ninth wrong number"];
    let found: Vec<Value> =
        titles.iter().map(|title| finding(title, 20, "wrong_result", "normal_use")).collect();
    agents.install("claude", &review(json!(found)), &NO_PAIRS(), 0);
    agents.install("codex", &review(json!([])), &NO_PAIRS(), 0);
    let answers: Vec<Value> = (1..=titles.len())
        .map(|n| json!({ "key": format!("F{n}"), "holds": "yes", "cause": "change", "intent": "none", "why": "Traced." }))
        .collect();
    agents.checks("claude", &json!({ "findings": answers }));
    // The first batch reads F1 two ways; the second answers about F1 as well.
    agents.readings(
        "claude",
        &json!({ "findings": [{ "key": "F1", "reading": "open", "quote": "Spell out the numbers.", "source": "request", "other_reading": "Words only." }] }),
    );
    agents.readings_when(
        "claude",
        "Ninth wrong number",
        &json!({ "findings": [{ "key": "f1", "reading": "one" }] }),
    );
    let repo = repository();
    let request = ReviewRequest { request: Some("Spell out the numbers."), ..Default::default() };
    let report = agents.review(repo.path(), &request).unwrap();
    let first = report
        .findings
        .iter()
        .find(|f| f.check.as_ref().is_some_and(|c| c.passage == "Spell out the numbers."))
        .expect("the open reading stands");
    assert_eq!(first.tier, Tier::Ask);
}

#[test]
fn when_the_check_of_what_may_be_a_follow_up_does_not_finish_the_report_says_so() {
    let agents = Agents::new();
    let mut old = finding("Old bug", 20, "wrong_result", "normal_use");
    old["origin"] = json!("pre_existing");
    agents.install(
        "claude",
        &review(json!([finding("Number lost", 20, "wrong_result", "normal_use"), old])),
        &NO_PAIRS(),
        0,
    );
    agents.install("codex", &review(json!([])), &NO_PAIRS(), 0);
    agents.checks(
        "claude",
        &json!({ "findings": [{ "key": "F1", "holds": "yes", "cause": "change", "intent": "none", "why": "Traced." }] }),
    );
    agents.checks_when("claude", "Old bug", &json!("no answer at all"));
    let repo = repository();
    let report = agents.review(repo.path(), &ReviewRequest::default()).unwrap();
    let old = report.findings.iter().find(|f| f.title == "Old bug").unwrap();
    assert_eq!((old.tier, old.withheld_as), (Tier::Withheld, Some(WithheldAs::PreExisting)));
    assert!(
        report.notes.iter().any(|note| note.contains("not offered as follow-ups")),
        "{:?}",
        report.notes
    );
    // Nothing is said when it did finish.
    agents.checks_when("claude", "Old bug", &json!({ "findings": [] }));
    let report = agents.review(repo.path(), &ReviewRequest::default()).unwrap();
    assert!(report.notes.iter().all(|note| !note.contains("follow-ups")));
}

/// The fix an agent makes after a first review of [`repository`]: line 20
/// rewritten and a line added at the end, left uncommitted.
fn edit_after_review(repo: &Path) {
    let path = repo.join("src/lib.rs");
    let text = std::fs::read_to_string(&path).unwrap();
    std::fs::write(&path, text.replace("line twenty\n", "line 20 (twenty)\n") + "line 41\n")
        .unwrap();
}

#[test]
fn a_review_after_fixing_looks_only_at_the_fix_and_answers_for_the_first() {
    let agents = Agents::new();
    let in_new = json!({
        "title": "New is empty", "file": "src/new.rs", "line": 1,
        "caused_by_file": "src/new.rs", "caused_by_line": 1,
        "failure_scenario": "A caller of new gets nothing.",
        "consequence": "wrong_result", "trigger": "normal_use", "origin": "introduced",
        "evidence": "fn new() {}", "rule": "", "security": false
    });
    let first = review(json!([
        finding("Crash on empty", 3, "crash", "normal_use"),
        finding("Number lost", 20, "wrong_result", "normal_use"),
        in_new,
        finding("Old bug", 35, "data_loss", "normal_use"),
    ]));
    let all_paired = json!({ "pairs": [
        { "a": "A1", "b": "B1" }, { "a": "A2", "b": "B2" },
        { "a": "A3", "b": "B3" }, { "a": "A4", "b": "B4" },
    ] });
    agents.install("claude", &first, &all_paired, 0);
    let holds = |key: &str, cause: &str| json!({ "key": key, "holds": "yes", "cause": cause, "intent": "none" });
    agents.checks(
        "claude",
        &json!({ "findings": [
            holds("F1", "change"), holds("F2", "change"),
            { "key": "F3", "holds": "yes", "cause": "change", "intent": "stated",
              "quote": "Spell out the numbers.", "source": "request" },
            holds("F4", "before"),
        ] }),
    );
    let repo = repository();
    let request = ReviewRequest { request: Some("Spell out the numbers."), ..Default::default() };
    let one = agents.review_again(repo.path(), &request).unwrap();
    let placed = |report: &ReviewReport| -> Vec<(String, Tier)> {
        report.findings.iter().map(|f| (f.title.clone(), f.tier)).collect()
    };
    let named = |pairs: &[(&str, Tier)]| -> Vec<(String, Tier)> {
        pairs.iter().map(|(title, tier)| ((*title).to_owned(), *tier)).collect()
    };
    assert_eq!(
        placed(&one),
        named(&[
            ("Crash on empty", Tier::Fix),
            ("Number lost", Tier::Fix),
            ("New is empty", Tier::Ask),
            ("Old bug", Tier::FollowUp),
        ])
    );
    // The first review is of the whole change, says so, and records what it
    // was of: the uncommitted edit is in no commit.
    let round = one.round.clone().unwrap();
    assert_eq!((round.number, round.new_findings, round.is_rereview()), (1, 3, false));
    assert!(round.full_because.unwrap().contains("not been reviewed before"));
    let tree = one.reviewed_tree.clone().unwrap();
    let show = std::process::Command::new("git")
        .args(["show", &format!("{tree}:src/lib.rs")])
        .current_dir(repo.path())
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&show.stdout).contains("line three\n"));
    // Nothing of the user's was touched to record it.
    let status = std::process::Command::new("git")
        .args(["status", "--porcelain"])
        .current_dir(repo.path())
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&status.stdout), " M src/lib.rs\n?? scratch.txt\n");

    edit_after_review(repo.path());
    // The reviewers now find one thing in the fix, and two things in what
    // the first review already covered.
    let second = review(json!([
        {
            "title": "The fix dropped the word", "file": "src/lib.rs", "line": 20,
            "caused_by_file": "src/lib.rs", "caused_by_line": 20,
            "failure_scenario": "A reader of words gets digits again.",
            "consequence": "wrong_result", "trigger": "normal_use", "origin": "introduced",
            "evidence": "line 20 (twenty)", "rule": "", "security": false
        },
        finding("Line three is wrong too", 3, "data_loss", "normal_use"),
        finding("Another old bug", 30, "data_loss", "normal_use"),
    ]));
    agents.install("claude", &second, &all_paired, 0);
    agents.checks("claude", &json!({ "findings": [holds("F1", "change"), holds("F2", "change"), holds("F3", "change")] }));
    agents.standings(
        "claude",
        &json!({ "findings": [
            { "key": "F1", "standing": "still_present", "why": "An empty file still crashes." },
            { "key": "F2", "standing": "resolved", "quote": "line 20 (twenty)",
              "source": "src/lib.rs:20", "why": "The number is back." },
            // Nobody asked about this one: its file was not edited.
            { "key": "F3", "standing": "resolved", "quote": "fn new() {}", "source": "src/new.rs:1" },
        ] }),
    );
    std::fs::remove_file(agents.dir.path().join("claude.prompt")).unwrap();
    // Asked for the same way, with no request: it is the same change.
    let two = agents.review_again(repo.path(), &ReviewRequest::default()).unwrap();
    assert_eq!(two.request.as_deref(), Some("Spell out the numbers."));
    assert_eq!(
        placed(&two),
        named(&[
            ("Crash on empty", Tier::Fix),
            ("The fix dropped the word", Tier::Fix),
            ("New is empty", Tier::Ask),
            ("Old bug", Tier::FollowUp),
            ("Line three is wrong too", Tier::Withheld),
            ("Another old bug", Tier::Withheld),
            ("Number lost", Tier::Withheld),
        ])
    );
    let standing = |report: &ReviewReport, title: &str| {
        let found = report.findings.iter().find(|f| f.title == title).unwrap();
        found.carried.as_ref().map(|carried| (carried.standing, carried.id.clone()))
    };
    assert_eq!(standing(&two, "Crash on empty"), Some((Standing::StillPresent, "F1".to_owned())));
    assert_eq!(standing(&two, "Number lost"), Some((Standing::Resolved, "F2".to_owned())));
    // Not asked about, so not resolved on anyone's word; and it keeps what
    // the first check quoted.
    assert_eq!(standing(&two, "New is empty"), Some((Standing::Unchanged, "F3".to_owned())));
    assert_eq!(two.findings[2].check.as_ref().unwrap().quote, "Spell out the numbers.");
    assert_eq!(standing(&two, "Old bug"), Some((Standing::Unchanged, "F4".to_owned())));
    assert_eq!(standing(&two, "The fix dropped the word"), None);
    assert_eq!(two.withheld_counts(), [(WithheldAs::Resolved, 1), (WithheldAs::OutsideFix, 2)]);
    // What the round did: the growth of the change, in numbers.
    assert_eq!(
        two.round,
        Some(Round {
            number: 2,
            full_because: None,
            previous: Some(one.id.clone()),
            fix_files: 1,
            fix_additions: 2,
            fix_deletions: 1,
            resolved: 1,
            still_open: 2,
            new_findings: 1,
        })
    );
    // The whole change is still what the report is of.
    assert_eq!((two.files_changed, two.base.as_str()), (3, one.base.as_str()));

    // Reviewers were shown the edit alone, and told what is already known.
    let asked = agents.read("claude.prompt");
    assert!(asked.starts_with("You are an adversarial code reviewer."));
    assert!(asked.contains("# A re-review: only what was edited since the last review"), "{asked}");
    assert!(asked.contains("   20 +line 20 (twenty)\n") && asked.contains("      -line twenty\n"));
    assert!(!asked.contains("line three") && !asked.contains("fn new()"), "{asked}");
    assert!(asked.contains("> - Crash on empty (src/lib.rs:3)\n"), "{asked}");
    assert!(asked.contains(&format!("`git diff {}`", &tree[..12])), "{asked}");
    assert!(asked.contains("> Spell out the numbers."));
    // The checker was asked how the earlier findings stand only where the
    // edit touched their file.
    let stood = agents.read("claude.standing-prompt");
    assert!(stood.contains("Crash on empty") && stood.contains("Number lost"), "{stood}");
    assert!(!stood.contains("New is empty") && !stood.contains("Old bug"), "{stood}");
    assert!(stood.contains("because the lines it names have changed"));
    // Of the new findings only the one in the fix was checked: what is
    // outside it is not offered as a follow-up either.
    let checked = agents.read("claude.check-prompt");
    assert!(checked.contains("The fix dropped the word"));
    assert!(!checked.contains("Line three is wrong too") && !checked.contains("Another old bug"));

    let text = page::report_markdown(&two);
    assert!(text.contains(&format!("Re-review (round 2) of what was edited since review {}: 1 file, +2 -1. Of that review's findings, 1 resolved and 2 still open. 1 new finding.", one.id)), "{text}");
    assert!(
        text.contains(&format!(
            "Still present after the fix (F1 of review {}): An empty file still crashes. Found by",
            one.id
        )),
        "{text}"
    );
    assert!(
        text.contains("src/new.rs has not been edited since, so it was not checked again."),
        "{text}"
    );
    assert!(text.contains("## Resolved since the last review (1)\n\n- Number lost (`src/lib.rs`): The number is back."), "{text}");

    // The user chooses for the follow-up, under the first review's id.
    let paths = Paths::new(agents.dir.path().join("data"));
    let (report, found) = follow_ups::find(&paths, &one.id, "F4").unwrap();
    follow_ups::decide(&paths, &report, &found, follow_ups::Action::Discard, None).unwrap();

    // With nothing edited since, nobody is run: what was found is carried.
    std::fs::remove_file(agents.dir.path().join("claude.prompt")).unwrap();
    let three = agents.review_again(repo.path(), &ReviewRequest::default()).unwrap();
    assert_eq!(agents.read("claude.prompt"), "");
    assert!(three.reviewers.is_empty());
    let round = three.round.clone().unwrap();
    assert_eq!(
        (round.number, round.fix_files, round.resolved, round.still_open, round.new_findings),
        (3, 0, 0, 3, 0)
    );
    assert_eq!(
        placed(&three),
        named(&[
            ("Crash on empty", Tier::Fix),
            ("The fix dropped the word", Tier::Fix),
            ("New is empty", Tier::Ask),
            ("Old bug", Tier::Withheld),
        ])
    );
    assert_eq!(three.findings[3].withheld_as, Some(WithheldAs::AlreadyDecided));
    assert_eq!(three.findings[0].carried.as_ref().unwrap().rounds, 2);
    assert!(three.notes.iter().any(|note| note.contains("Nothing has been edited since review")));
    assert!(page::report_markdown(&three).contains("Reviewers: none ran."));
}

#[test]
fn resolved_takes_the_code_that_makes_it_so_and_an_unanswered_finding_stays_open() {
    let agents = Agents::new();
    let first = review(json!([
        finding("Crash on empty", 3, "crash", "normal_use"),
        finding("Number lost", 20, "wrong_result", "normal_use"),
    ]));
    let paired = json!({ "pairs": [{ "a": "A1", "b": "B1" }, { "a": "A2", "b": "B2" }] });
    agents.install("claude", &first, &paired, 0);
    let repo = repository();
    let one = agents.review_again(repo.path(), &ReviewRequest::default()).unwrap();
    assert_eq!(one.in_tier(Tier::Fix).count(), 2);

    edit_after_review(repo.path());
    agents.install("claude", &review(json!([])), &NO_PAIRS(), 0);
    // The lines it names changed, and the checker says resolved: without
    // code that is there to show for it, that is not taken.
    agents.standings(
        "claude",
        &json!({ "findings": [
            { "key": "F2", "standing": "resolved", "quote": "numbers are parsed again",
              "source": "src/lib.rs:20", "why": "Looks handled." },
        ] }),
    );
    let two = agents.review_again(repo.path(), &ReviewRequest::default()).unwrap();
    let fix: Vec<&Finding> = two.in_tier(Tier::Fix).collect();
    assert_eq!(fix.len(), 2);
    let standings: Vec<Standing> =
        fix.iter().map(|f| f.carried.as_ref().unwrap().standing).collect();
    assert_eq!(standings, [Standing::CannotTell, Standing::CannotTell]);
    assert!(fix[1].carried.as_ref().unwrap().why.contains("was not found where it said"));
    let round = two.round.clone().unwrap();
    assert_eq!((round.resolved, round.still_open, round.new_findings), (0, 2, 0));
    // The one nobody answered for is named in a note.
    assert!(
        two.notes
            .iter()
            .any(|note| note.contains("One finding from the earlier review was not checked again")),
        "{:?}",
        two.notes
    );
    assert_eq!(two.checker.as_deref(), Some("Claude"));
}

#[test]
fn the_whole_change_is_reviewed_again_when_the_earlier_review_cannot_be_followed() {
    let agents = Agents::new();
    agents.install("claude", &review(json!([])), &NO_PAIRS(), 0);
    agents.install("codex", &review(json!([])), &NO_PAIRS(), 0);
    let repo = repository();
    let because = |report: &ReviewReport| report.round.clone().unwrap().full_because;
    let paths = Paths::new(agents.dir.path().join("data"));

    let one = agents.review_again(repo.path(), &ReviewRequest::default()).unwrap();
    assert!(because(&one).unwrap().contains("not been reviewed before"));
    assert!(
        agents.read("codex.focused-prompt").contains("The change is everything in this worktree")
    );

    // Followed, Codex's focused pass is of the edit too.
    edit_after_review(repo.path());
    let two = agents.review_again(repo.path(), &ReviewRequest::default()).unwrap();
    assert_eq!(because(&two), None);
    let focused = agents.read("codex.focused-prompt");
    let tree = one.reviewed_tree.clone().unwrap();
    assert!(focused.starts_with("You are doing one focused pass"), "{focused}");
    assert!(focused.contains(&format!("`git diff {}` shows it", &tree[..12])), "{focused}");
    assert!(two.focused.is_some());

    // Asked for.
    let asked = ReviewRequest { full: true, ..Default::default() };
    let mut three = agents.review_again(repo.path(), &asked).unwrap();
    assert!(because(&three).unwrap().contains("was asked for"));
    assert!(agents.read("claude.prompt").contains("# The change under review"));

    // A review from before reviews recorded what they were of.
    three.reviewed_tree = None;
    three.created_at_ms += 1;
    save_report(&paths, &three).unwrap();
    let four = agents.review_again(repo.path(), &ReviewRequest::default()).unwrap();
    assert!(because(&four).unwrap().contains("did not record the state"));

    // The commit it was of is gone from the branch (amended, rebased).
    super::scope::tests::sh(repo.path(), "git commit -q --amend -m again");
    let five = agents.review_again(repo.path(), &ReviewRequest::default()).unwrap();
    assert!(
        because(&five).unwrap().contains("no longer in this branch's history"),
        "{:?}",
        because(&five)
    );

    // Measured against something else.
    let other = ReviewRequest { base: Some("work"), ..Default::default() };
    let six = agents.review_again(repo.path(), &other).unwrap();
    assert!(because(&six).unwrap().contains("another commit"), "{:?}", because(&six));
    assert!(
        page::report_markdown(&six).contains(
            "The whole change was reviewed: the change is measured against another commit"
        )
    );
}

#[test]
fn an_old_concern_restated_against_the_fix_is_withheld_on_the_reviewed_code() {
    let agents = Agents::new();
    let first = review(json!([finding("Number lost", 20, "wrong_result", "normal_use")]));
    let paired = json!({ "pairs": [{ "a": "A1", "b": "B1" }, { "a": "A2", "b": "B2" }] });
    agents.install("claude", &first, &paired, 0);
    let holds =
        |key: &str| json!({ "key": key, "holds": "yes", "cause": "change", "intent": "none" });
    agents.checks("claude", &json!({ "findings": [holds("F1")] }));
    let repo = repository();
    let one = agents.review_again(repo.path(), &ReviewRequest::default()).unwrap();
    assert_eq!(one.findings[0].tier, Tier::Fix);
    let asked = || std::fs::read_to_string(agents.dir.path().join("claude.check-prompt")).unwrap();
    // A review of the whole change is not asked what the edit brought.
    assert!(!asked().contains("since_review"));
    std::fs::remove_file(agents.dir.path().join("claude.check-prompt")).unwrap();

    edit_after_review(repo.path());
    // Both are pinned to the line the fix rewrote. One was true of that
    // line as it was reviewed; the other is claimed to be, on code the
    // reviewed file did not have.
    let on_the_fix = |title: &str| {
        json!({
            "title": title, "file": "src/lib.rs", "line": 20,
            "caused_by_file": "src/lib.rs", "caused_by_line": 20,
            "failure_scenario": format!("{title}: a reader gets the wrong thing."),
            "consequence": "wrong_result", "trigger": "normal_use", "origin": "introduced",
            "evidence": "line 20 (twenty)", "rule": "", "security": false
        })
    };
    let second =
        review(json!([on_the_fix("Twenty has no unit"), on_the_fix("Digits and words mixed")]));
    agents.install("claude", &second, &paired, 0);
    let before = |key: &str, quote: &str| {
        json!({ "key": key, "holds": "yes", "cause": "change", "intent": "none",
                "since_review": "there_before", "reviewed_quote": quote,
                "reviewed_source": "src/lib.rs:20" })
    };
    agents.checks(
        "claude",
        &json!({ "findings": [before("F1", "line 19\nline twenty\nline 21"), before("F2", "line 20 (twenty)")] }),
    );
    agents.standings(
        "claude",
        &json!({ "findings": [{ "key": "F1", "standing": "still_present", "why": "Still lost." }] }),
    );
    let two = agents.review_again(repo.path(), &ReviewRequest::default()).unwrap();
    let tree = one.reviewed_tree.unwrap();
    assert!(asked().contains(&format!("`git show {}:<path>`", &tree[..12])));
    let found = |title: &str| two.findings.iter().find(|f| f.title == title).unwrap();
    let restated = found("Twenty has no unit");
    assert_eq!(
        (restated.tier, restated.withheld_as),
        (Tier::Withheld, Some(WithheldAs::OutsideFix))
    );
    assert!(restated.why.contains("when it was last reviewed"));
    assert!(restated.check.as_ref().unwrap().reviewed_found);
    // Said to be older, on code the reviewed file never had: it stays.
    let new = found("Digits and words mixed");
    assert_eq!(new.tier, Tier::Fix);
    assert!(!new.check.as_ref().unwrap().reviewed_found);
    assert_eq!(two.round.unwrap().new_findings, 1);
}

mod second_opinion_tests {
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::change_review::second_opinion::{
        self, CandidateStatus, CauseVerdict, FailureKind, OwnerAction, ProposedAction, RawTier,
        ReviewOutcome, SECOND_OPINION_EFFORT, SECOND_OPINION_MODEL, SecondOpinionEvent,
        SecondOpinionReviewRecord,
    };
    use crate::pr::understanding::{AgentInvocation, CommandRunner, ReviewAgentKind};

    type Handler =
        dyn Fn(&AgentInvocation, &Path, Duration) -> Result<String, String> + Send + Sync;

    struct RecordingRunner {
        calls: Arc<Mutex<Vec<AgentInvocation>>>,
        handler: Arc<Handler>,
    }

    impl RecordingRunner {
        fn new(
            handler: impl Fn(&AgentInvocation, &Path, Duration) -> Result<String, String>
            + Send
            + Sync
            + 'static,
        ) -> Self {
            Self { calls: Arc::new(Mutex::new(Vec::new())), handler: Arc::new(handler) }
        }

        fn calls(&self) -> Vec<AgentInvocation> {
            self.calls.lock().unwrap().clone()
        }

        fn second_opinion_calls(&self) -> Vec<AgentInvocation> {
            self.calls()
                .into_iter()
                .filter(|inv| {
                    inv.agent == ReviewAgentKind::Codex
                        && inv.command.iter().any(|arg| arg == SECOND_OPINION_MODEL)
                })
                .collect()
        }
    }

    impl CommandRunner for RecordingRunner {
        fn run(
            &self,
            invocation: &AgentInvocation,
            cwd: &Path,
            timeout: Duration,
        ) -> Result<String, String> {
            self.calls.lock().unwrap().push(invocation.clone());
            (self.handler)(invocation, cwd, timeout)
        }
    }

    fn setup_binaries(dir: &Path, names: &[&str]) -> PathResolver {
        let bin = dir.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        for name in names {
            let path = bin.join(name);
            std::fs::write(&path, "#!/bin/sh\nexit 0\n").unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        PathResolver::with_search_path(crate::config::stand_in_search_path(&bin, &["git"]))
    }

    fn is_route_prompt(inv: &AgentInvocation) -> bool {
        inv.stdin.as_deref().is_some_and(|p| {
            p.contains("Compare the described entry point, recipient, guard and effect")
        })
    }

    fn focused_item(title: &str, file: &str, line: usize) -> Value {
        json!({
            "title": title,
            "file": file,
            "line": line,
            "input": "CANARY_SECRET_INPUT=token123",
            "trace": format!("{file}:{line} emits unfiltered secret"),
            "consequence": "Secret leak via new output"
        })
    }

    #[test]
    fn second_opinion_off_by_default_and_on_keeps_visible_outputs_identical_and_logs_metadata_only()
    {
        let repo = repository();
        // Add a second newly added tracked file so we test both `new_path` (raw Ask)
        // and `change` (raw Fix) mapping to `would_ask`.
        std::fs::write(repo.path().join("src/new_b.rs"), "fn b() { /* CANARY_SOURCE_CODE */ }\n")
            .unwrap();
        super::scope::tests::sh(repo.path(), "git add src/new_b.rs");

        let scratch = tempfile::tempdir().unwrap();
        let resolver = setup_binaries(scratch.path(), &["claude", "codex"]);

        let make_runner = || {
            RecordingRunner::new(|inv, _cwd, _timeout| {
                let prompt = inv.stdin.as_deref().unwrap_or("");
                if is_route_prompt(inv) {
                    return Ok(json!({
                        "findings": [
                            {
                                "key": "F2", "holds": "yes", "cause": "new_path", "intent": "none",
                                "hand_off": "ask", "why": "CANARY_RAW_RESPONSE_NEW_PATH"
                            },
                            {
                                "key": "F3", "holds": "yes", "cause": "change", "intent": "none",
                                "hand_off": "fix", "why": "CANARY_RAW_RESPONSE_FAULTY_EDIT"
                            }
                        ]
                    })
                    .to_string());
                }
                if prompt.starts_with("You are doing one focused pass") {
                    return Ok(json!({
                        "filters": [],
                        "outputs": ["src/new.rs", "src/new_b.rs"],
                        "findings": [
                            focused_item("CANARY_TITLE_NEW_RECIPIENT", "src/new.rs", 1),
                            focused_item("CANARY_TITLE_FAULTY_EDIT", "src/new_b.rs", 1)
                        ]
                    })
                    .to_string());
                }
                if prompt.starts_with("Two reviewers reviewed") {
                    return Ok(json!({ "pairs": [] }).to_string());
                }
                if prompt.starts_with("You are deciding which review findings") {
                    return Ok(json!({
                        "findings": [
                            {
                                "key": "F1", "holds": "yes", "cause": "change", "intent": "none",
                                "why": "Confirmed fix on modified file."
                            },
                            {
                                "key": "F2", "holds": "yes", "cause": "before", "intent": "none",
                                "why": "CANARY_FIRST_VERDICT_WHY_A"
                            },
                            {
                                "key": "F3", "holds": "yes", "cause": "before", "intent": "none",
                                "why": "CANARY_FIRST_VERDICT_WHY_B"
                            }
                        ]
                    })
                    .to_string());
                }
                if prompt.starts_with("You are helping decide which review findings") {
                    return Ok(json!({
                        "findings": [{ "key": "F1", "reading": "one" }]
                    })
                    .to_string());
                }
                if prompt.starts_with("You are helping order") {
                    return Ok(json!({ "findings": [] }).to_string());
                }
                // General reviewers.
                if inv.agent == ReviewAgentKind::Claude {
                    Ok(review(json!([finding("Number lost", 20, "wrong_result", "normal_use")]))
                        .to_string())
                } else {
                    Ok(review(json!([])).to_string())
                }
            })
        };

        let request = ReviewRequest {
            request: Some("CANARY_USER_REQUEST add new routes"),
            id: Some("cr-parity"),
            full: true,
            ..Default::default()
        };

        // 1. Default (OFF): no second-opinion call, no metrics file created.
        let paths_off = Paths::new(scratch.path().join("data-off"));
        let config_off = AppConfig::default();
        assert!(!config_off.change_review_second_opinion_enabled());
        let runner_off = make_runner();
        let ctx_off = AgentContext {
            config: &config_off,
            resolver: &resolver,
            secrets: None,
            runner: &runner_off,
        };
        let report_off = run_review(&ctx_off, &paths_off, repo.path(), &request).unwrap();
        assert!(runner_off.second_opinion_calls().is_empty());
        assert!(!paths_off.change_review_second_opinion_file().exists());

        // 2. Opt-in (ON): exact same visible report, ordering, notes, and markdown.
        let paths_on = Paths::new(scratch.path().join("data-on"));
        let mut config_on = AppConfig::default();
        config_on.set_change_review_second_opinion_enabled(true);
        config_on.save(&paths_on).unwrap();
        let runner_on = make_runner();
        let ctx_on = AgentContext {
            config: &config_on,
            resolver: &resolver,
            secrets: None,
            runner: &runner_on,
        };
        let report_on = run_review(&ctx_on, &paths_on, repo.path(), &request).unwrap();

        assert_eq!(report_on.findings, report_off.findings);
        assert_eq!(report_on.notes, report_off.notes);
        assert_eq!(report_on.reviewers, report_off.reviewers);
        assert_eq!(report_on.focused, report_off.focused);
        assert_eq!(report_on.checker, report_off.checker);
        assert_eq!(report_on.round, report_off.round);
        let mut norm_on = report_on.clone();
        norm_on.created_at_ms = report_off.created_at_ms;
        assert_eq!(page::report_markdown(&norm_on), page::report_markdown(&report_off));
        // Both follow-ups remain in FollowUp (never promoted to Ask or Fix).
        assert_eq!(report_on.in_tier(Tier::FollowUp).count(), 2);

        // Verify exact independent invocation of `gpt-6.1-terra` medium without first verdict.
        let so_calls = runner_on.second_opinion_calls();
        assert_eq!(so_calls.len(), 1);
        let so_inv = &so_calls[0];
        assert!(so_inv.command.windows(2).any(|w| w == ["--sandbox", "read-only"]));
        assert_impersonal(so_inv);
        assert!(so_inv.command.windows(2).any(|w| w == ["-m", SECOND_OPINION_MODEL]));
        assert!(
            so_inv.command.windows(2).any(
                |w| w == ["-c", &format!("model_reasoning_effort=\"{SECOND_OPINION_EFFORT}\"")]
            )
        );
        let so_prompt = so_inv.stdin.as_deref().unwrap();
        assert!(so_prompt.contains("CANARY_USER_REQUEST"));
        assert!(so_prompt.contains("CANARY_TITLE_NEW_RECIPIENT"));
        assert!(so_prompt.contains("CANARY_TITLE_FAULTY_EDIT"));
        assert!(!so_prompt.contains("CANARY_FIRST_VERDICT_WHY_A"));
        assert!(!so_prompt.contains("CANARY_FIRST_VERDICT_WHY_B"));
        assert!(!so_prompt.contains("follow_up"));

        // Verify separate private JSONL metrics without code, prompts, paths, or raw responses.
        let log_path = paths_on.change_review_second_opinion_file();
        assert_eq!(std::fs::metadata(&log_path).unwrap().permissions().mode() & 0o777, 0o600);
        let raw_log = std::fs::read_to_string(&log_path).unwrap();
        for forbidden in [
            "CANARY_SOURCE_CODE",
            "CANARY_SECRET_INPUT",
            "CANARY_USER_REQUEST",
            "CANARY_TITLE_NEW_RECIPIENT",
            "CANARY_TITLE_FAULTY_EDIT",
            "CANARY_RAW_RESPONSE_NEW_PATH",
            "CANARY_RAW_RESPONSE_FAULTY_EDIT",
            "CANARY_FIRST_VERDICT_WHY_A",
            "src/new.rs",
            "src/new_b.rs",
        ] {
            assert!(!raw_log.contains(forbidden), "metrics leaked {forbidden}: {raw_log}");
        }

        let events = second_opinion::read_events(&log_path);
        assert_eq!(events.len(), 1);
        let SecondOpinionEvent::Review(rec) = &events[0] else { panic!("expected review") };
        assert_eq!(rec.review_id, "cr-parity");
        assert_eq!(rec.model, SECOND_OPINION_MODEL);
        assert_eq!(rec.effort, SECOND_OPINION_EFFORT);
        assert_eq!(rec.status, ReviewOutcome::Completed);
        assert_eq!(rec.eligible_count, 2);
        assert_eq!(rec.candidates.len(), 2);
        assert_eq!(rec.candidates[0].finding_id, "F2");
        assert_eq!(rec.candidates[0].cause, Some(CauseVerdict::NewPath));
        assert_eq!(rec.candidates[0].raw_tier, Some(RawTier::Ask));
        assert_eq!(rec.candidates[0].proposed_action, Some(ProposedAction::WouldAsk));
        // Raw Fix is capped at `would_ask`.
        assert_eq!(rec.candidates[1].finding_id, "F3");
        assert_eq!(rec.candidates[1].cause, Some(CauseVerdict::Change));
        assert_eq!(rec.candidates[1].raw_tier, Some(RawTier::Fix));
        assert_eq!(rec.candidates[1].proposed_action, Some(ProposedAction::WouldAsk));

        // Subsequent owner decisions are recorded without leaking references or titles,
        // and saved follow-up decisions stay untouched on disk.
        let follow_up_finding = report_on.in_tier(Tier::FollowUp).next().unwrap().clone();
        follow_ups::decide(
            &paths_on,
            &report_on,
            &follow_up_finding,
            follow_ups::Action::Ticket,
            Some("https://linear.app/secret/TEM-999"),
        )
        .unwrap();
        let raw_after = std::fs::read_to_string(&log_path).unwrap();
        assert!(!raw_after.contains("TEM-999"), "{raw_after}");
        let summary = second_opinion::summarize(&log_path);
        assert_eq!(summary.owner_decisions_matched, 1);
        assert_eq!(summary.candidates[0].owner_action, Some(OwnerAction::Ticket));

        follow_ups::undo(&paths_on, &report_on, &follow_up_finding).unwrap();
        let summary_undone = second_opinion::summarize(&log_path);
        assert_eq!(summary_undone.owner_decisions_matched, 0);
        assert_eq!(summary_undone.candidates[0].owner_action, None);
        let owner_records_after_undo =
            second_opinion::status(&log_path, true).owner_decision_records;
        // Undoing an already-absent decision (`NotFound`) does not add a spurious record.
        follow_ups::undo(&paths_on, &report_on, &follow_up_finding).unwrap();
        assert_eq!(
            second_opinion::status(&log_path, true).owner_decision_records,
            owner_records_after_undo
        );

        // Turning the trial off stops recording new owner decisions.
        config_on.set_change_review_second_opinion_enabled(false);
        config_on.save(&paths_on).unwrap();
        follow_ups::decide(
            &paths_on,
            &report_on,
            &follow_up_finding,
            follow_ups::Action::Here,
            Some("abc1234"),
        )
        .unwrap();
        assert_eq!(
            second_opinion::status(&log_path, false).owner_decision_records,
            owner_records_after_undo
        );

        // When the trial was OFF, deciding a follow-up does not create the trial log.
        let off_fu = report_off.in_tier(Tier::FollowUp).next().unwrap().clone();
        follow_ups::decide(&paths_off, &report_off, &off_fu, follow_ups::Action::Discard, None)
            .unwrap();
        assert!(!paths_off.change_review_second_opinion_file().exists());
    }

    #[test]
    fn second_opinion_parity_excludes_renamed_prior_dismissed_explicit_intent_and_counts_empty_reviews()
     {
        let repo = repository();
        // Create an existing file on main and rename it on work (respect rename detection).
        super::scope::tests::sh(repo.path(), "git commit -q -am uncommitted_edit");
        super::scope::tests::sh(repo.path(), "git checkout -q main");
        std::fs::write(
            repo.path().join("src/existing_route.rs"),
            "fn route() {\n    let a = 1;\n    let b = 2;\n    let c = 3;\n}\n",
        )
        .unwrap();
        super::scope::tests::sh(
            repo.path(),
            "git add src/existing_route.rs && git commit -q -m existing_route",
        );
        super::scope::tests::sh(repo.path(), "git checkout -q work && git rebase -q main");
        super::scope::tests::sh(repo.path(), "git mv src/existing_route.rs src/renamed_route.rs");
        super::scope::tests::sh(repo.path(), "git config diff.renames false");

        let scratch = tempfile::tempdir().unwrap();
        let resolver = setup_binaries(scratch.path(), &["claude", "codex"]);
        let paths = Paths::new(scratch.path().join("data"));
        let mut config = AppConfig::default();
        config.set_change_review_second_opinion_enabled(true);

        // Record a prior dismissal for "Already dismissed route" in `src/new.rs`.
        let prior_report = ReviewReport {
            schema_version: REPORT_SCHEMA_VERSION,
            id: "cr-prior".to_owned(),
            worktree: repo.path().to_string_lossy().into_owned(),
            repository: Some(follow_ups::repository_of(repo.path())),
            base_name: "main".to_owned(),
            base: "base".to_owned(),
            head: "head".to_owned(),
            created_at_ms: 1,
            files_changed: 1,
            additions: 1,
            deletions: 0,
            reviewers: Vec::new(),
            focused: None,
            checker: None,
            stages: None,
            request: None,
            invoked_by: None,
            reviewed_tree: None,
            round: None,
            harm_stage: None,
            findings: Vec::new(),
            notes: Vec::new(),
        };
        let dismissed = Finding {
            architecture: false,
            id: "F1".to_owned(),
            tier: Tier::FollowUp,
            severity: Severity::Major,
            title: "Already dismissed route".to_owned(),
            file: "src/new.rs".to_owned(),
            line: 1,
            failure_scenario: "Input: secret\nsrc/new.rs:1\nSecret leak".to_owned(),
            consequence: Consequence::SecretLeak,
            trigger: Trigger::Unusual,
            origin: Origin::Introduced,
            evidence: String::new(),
            rule: String::new(),
            security: true,
            focused: true,
            reviewers: vec!["Codex".to_owned()],
            corroborated: false,
            grounded: false,
            why: String::new(),
            withheld_as: None,
            check: None,
            carried: None,
        };
        follow_ups::decide(&paths, &prior_report, &dismissed, follow_ups::Action::Discard, None)
            .unwrap();

        // Case A: Every follow-up is disqualified:
        // - F1: in renamed file `src/renamed_route.rs`
        // - F2: prior dismissal in `src/new.rs` (matched by `already_decided` pairing)
        // - F3: explicit `intent=stated` in `src/new.rs` (unverified quote -> stays FollowUp)
        // - F4: non-focused finding in `src/new.rs`
        // - F5: focused finding in modified file `src/lib.rs`
        let runner_empty = RecordingRunner::new(|inv, _cwd, _timeout| {
            let prompt = inv.stdin.as_deref().unwrap_or("");
            if prompt.starts_with("You are doing one focused pass") {
                return Ok(json!({
                    "filters": [], "outputs": [],
                    "findings": [
                        focused_item("Renamed route leak", "src/renamed_route.rs", 1),
                        focused_item("Already dismissed route", "src/new.rs", 1),
                        focused_item("Explicitly intended route", "src/new.rs", 1),
                        focused_item("Modified file leak", "src/lib.rs", 20),
                    ]
                })
                .to_string());
            }
            if prompt.starts_with("Two reviewers reviewed") {
                // Match "Already dismissed route" against prior decision B1.
                if prompt.contains("Already dismissed route") {
                    for line in prompt.lines() {
                        if let Some(rest) = line.strip_prefix("- A")
                            && rest.contains("Already dismissed route")
                        {
                            let num = rest.split(':').next().unwrap();
                            return Ok(json!({ "pairs": [{ "a": format!("A{num}"), "b": "B1" }] })
                                .to_string());
                        }
                    }
                }
                return Ok(json!({ "pairs": [] }).to_string());
            }
            if prompt.starts_with("You are deciding which review findings") {
                // Parse keys from the JSON payload inside the prompt to answer deterministically.
                let start = prompt.find("```json\n").unwrap() + 8;
                let end = prompt[start..].find("\n```").unwrap() + start;
                let items: Vec<Value> = serde_json::from_str(&prompt[start..end]).unwrap();
                let answers: Vec<Value> = items
                    .iter()
                    .map(|item| {
                        let key = item["key"].as_str().unwrap();
                        let title = item["title"].as_str().unwrap();
                        if title == "Explicitly intended route" {
                            json!({
                                "key": key, "holds": "yes", "cause": "before",
                                "intent": "stated", "quote": "not in file", "source": "src/new.rs:1"
                            })
                        } else {
                            json!({ "key": key, "holds": "yes", "cause": "before", "intent": "none" })
                        }
                    })
                    .collect();
                return Ok(json!({ "findings": answers }).to_string());
            }
            if prompt.starts_with("You are helping order") {
                return Ok(json!({ "findings": [] }).to_string());
            }
            if inv.agent == ReviewAgentKind::Claude {
                Ok(review(json!([{
                    "title": "Non focused finding in new file",
                    "file": "src/new.rs", "line": 1,
                    "caused_by_file": "src/new.rs", "caused_by_line": 1,
                    "failure_scenario": "General finding",
                    "consequence": "wrong_result", "trigger": "normal_use",
                    "origin": "introduced", "evidence": "fn new() {}",
                    "rule": "", "security": false
                }]))
                .to_string())
            } else {
                Ok(review(json!([])).to_string())
            }
        });
        let ctx = AgentContext {
            config: &config,
            resolver: &resolver,
            secrets: None,
            runner: &runner_empty,
        };
        let report_a = run_review(
            &ctx,
            &paths,
            repo.path(),
            &ReviewRequest { id: Some("cr-empty"), full: true, ..Default::default() },
        )
        .unwrap();
        // Verify the renamed, explicit-intent, non-focused, and modified-file findings are
        // indeed in FollowUp, and the dismissed one is Withheld(AlreadyDecided).
        assert_eq!(report_a.in_tier(Tier::FollowUp).count(), 4);
        assert!(report_a.findings.iter().any(|f| {
            f.title == "Already dismissed route"
                && f.tier == Tier::Withheld
                && f.withheld_as == Some(WithheldAs::AlreadyDecided)
        }));
        // None qualified -> NO unnecessary call to `gpt-6.1-terra`, and empty review IS counted.
        assert!(runner_empty.second_opinion_calls().is_empty());

        // Case B: Equivalent route in newly added file (fresh review directory) -> eligible,
        // model returns `before` -> `keep_follow_up`.
        let paths_equiv = Paths::new(scratch.path().join("data-equiv"));
        let runner_equiv = RecordingRunner::new(|inv, _cwd, _timeout| {
            let prompt = inv.stdin.as_deref().unwrap_or("");
            if is_route_prompt(inv) {
                return Ok(json!({
                    "findings": [{ "key": "F1", "holds": "yes", "cause": "before", "intent": "none" }]
                })
                .to_string());
            }
            if prompt.starts_with("You are doing one focused pass") {
                return Ok(json!({
                    "filters": [], "outputs": [],
                    "findings": [focused_item("Equivalent new name route", "src/new.rs", 1)]
                })
                .to_string());
            }
            if prompt.starts_with("Two reviewers reviewed") {
                return Ok(json!({ "pairs": [] }).to_string());
            }
            if prompt.starts_with("You are deciding which review findings") {
                return Ok(json!({
                    "findings": [{ "key": "F1", "holds": "yes", "cause": "before", "intent": "none" }]
                })
                .to_string());
            }
            if prompt.starts_with("You are helping order") {
                return Ok(json!({ "findings": [] }).to_string());
            }
            Ok(review(json!([])).to_string())
        });
        let ctx_b = AgentContext {
            config: &config,
            resolver: &resolver,
            secrets: None,
            runner: &runner_equiv,
        };
        let _report_b = run_review(
            &ctx_b,
            &paths_equiv,
            repo.path(),
            &ReviewRequest { id: Some("cr-equiv"), full: true, ..Default::default() },
        )
        .unwrap();
        assert_eq!(runner_equiv.second_opinion_calls().len(), 1);

        let summary_empty = second_opinion::summarize(&paths.change_review_second_opinion_file());
        assert_eq!(summary_empty.reviews_total, 1);
        assert_eq!(summary_empty.empty_reviews, 1);
        assert_eq!(summary_empty.reviews_with_candidates, 0);

        let summary_equiv =
            second_opinion::summarize(&paths_equiv.change_review_second_opinion_file());
        assert_eq!(summary_equiv.reviews_total, 1);
        assert_eq!(summary_equiv.empty_reviews, 0);
        assert_eq!(summary_equiv.reviews_with_candidates, 1);
        assert_eq!(summary_equiv.keep_follow_up_total, 1);
        assert_eq!(summary_equiv.would_ask_total, 0);
        assert_eq!(summary_equiv.causes.get("before"), Some(&1));
    }

    #[test]
    fn second_opinion_skips_rereviews_and_incomplete_first_reviews() {
        let repo = repository();
        let scratch = tempfile::tempdir().unwrap();
        let resolver = setup_binaries(scratch.path(), &["claude", "codex"]);
        let paths = Paths::new(scratch.path().join("data"));
        let mut config = AppConfig::default();
        config.set_change_review_second_opinion_enabled(true);

        // 1. Incomplete first review (one reviewer fails) -> skipped, no call, no record.
        let paths_inc = Paths::new(scratch.path().join("data-inc"));
        let runner_incomplete = RecordingRunner::new(|inv, _cwd, _timeout| {
            let prompt = inv.stdin.as_deref().unwrap_or("");
            if prompt.starts_with("You are doing one focused pass") {
                return Ok(json!({
                    "filters": [], "outputs": [],
                    "findings": [focused_item("Leak in new file", "src/new.rs", 1)]
                })
                .to_string());
            }
            if prompt.starts_with("You are deciding which review findings") {
                return Ok(json!({
                    "findings": [{ "key": "F1", "holds": "yes", "cause": "before", "intent": "none" }]
                })
                .to_string());
            }
            if prompt.starts_with("You are helping order") {
                return Ok(json!({ "findings": [] }).to_string());
            }
            if inv.agent == ReviewAgentKind::Claude {
                Err("Claude failed".to_owned())
            } else {
                Ok(review(json!([])).to_string())
            }
        });
        let ctx_inc = AgentContext {
            config: &config,
            resolver: &resolver,
            secrets: None,
            runner: &runner_incomplete,
        };
        let _ = run_review(
            &ctx_inc,
            &paths_inc,
            repo.path(),
            &ReviewRequest { id: Some("cr-inc"), full: true, ..Default::default() },
        )
        .unwrap();
        assert!(runner_incomplete.second_opinion_calls().is_empty());
        assert!(!paths_inc.change_review_second_opinion_file().exists());

        // 2. Complete first review (creates baseline for re-review), then edit and run re-review.
        let runner_ok = RecordingRunner::new(|inv, _cwd, _timeout| {
            let prompt = inv.stdin.as_deref().unwrap_or("");
            if is_route_prompt(inv) {
                return Ok(json!({
                    "findings": [{ "key": "F1", "holds": "yes", "cause": "new_path", "intent": "none" }]
                })
                .to_string());
            }
            if prompt.starts_with("You are doing one focused pass") {
                return Ok(json!({
                    "filters": [], "outputs": [],
                    "findings": [focused_item("Leak in new file", "src/new.rs", 1)]
                })
                .to_string());
            }
            if prompt.starts_with("Two reviewers reviewed") {
                return Ok(json!({ "pairs": [] }).to_string());
            }
            if prompt.starts_with("You are deciding which review findings") {
                return Ok(json!({
                    "findings": [{ "key": "F1", "holds": "yes", "cause": "before", "intent": "none" }]
                })
                .to_string());
            }
            if prompt.starts_with("You are helping order")
                || prompt.starts_with("You are checking whether an edit")
            {
                return Ok(json!({ "findings": [] }).to_string());
            }
            Ok(review(json!([])).to_string())
        });
        let ctx_ok = AgentContext {
            config: &config,
            resolver: &resolver,
            secrets: None,
            runner: &runner_ok,
        };
        let first = run_review(
            &ctx_ok,
            &paths,
            repo.path(),
            &ReviewRequest { id: Some("cr-first"), full: false, ..Default::default() },
        )
        .unwrap();
        assert!(!first.round.as_ref().unwrap().is_rereview());
        assert_eq!(runner_ok.second_opinion_calls().len(), 1);

        // Edit the newly added file and run a re-review (`full: false`).
        std::fs::write(repo.path().join("src/new.rs"), "fn new() { let x = 1; }\n").unwrap();
        let rereview = run_review(
            &ctx_ok,
            &paths,
            repo.path(),
            &ReviewRequest { id: Some("cr-second"), full: false, ..Default::default() },
        )
        .unwrap();
        assert!(rereview.round.as_ref().unwrap().is_rereview());
        // Still only 1 call (the first review's); re-review made zero second-opinion calls.
        assert_eq!(runner_ok.second_opinion_calls().len(), 1);

        // A `--full` re-run on the same worktree and base is also skipped (not a first review).
        let full_rerun = run_review(
            &ctx_ok,
            &paths,
            repo.path(),
            &ReviewRequest { id: Some("cr-full-rerun"), full: true, ..Default::default() },
        )
        .unwrap();
        assert!(!full_rerun.round.as_ref().unwrap().is_rereview());
        assert_eq!(runner_ok.second_opinion_calls().len(), 1);
        let events = second_opinion::read_events(&paths.change_review_second_opinion_file());
        assert_eq!(events.len(), 1);

        // 3. Missing per-finding reading answer makes the baseline review incomplete -> skipped.
        let paths_missing_reading = Paths::new(scratch.path().join("data-missing-reading"));
        let runner_missing_reading = RecordingRunner::new(|inv, _cwd, _timeout| {
            let prompt = inv.stdin.as_deref().unwrap_or("");
            if prompt.starts_with("You are doing one focused pass") {
                return Ok(json!({
                    "filters": [], "outputs": [],
                    "findings": [focused_item("Leak in new file", "src/new.rs", 1)]
                })
                .to_string());
            }
            if prompt.starts_with("Two reviewers reviewed") {
                return Ok(json!({ "pairs": [] }).to_string());
            }
            if prompt.starts_with("You are deciding which review findings") {
                return Ok(json!({
                    "findings": [
                        { "key": "F1", "holds": "yes", "cause": "change", "intent": "none" },
                        { "key": "F2", "holds": "yes", "cause": "before", "intent": "none" }
                    ]
                })
                .to_string());
            }
            // Omit F1 from reading response (valid JSON array, missing item).
            if prompt.starts_with("You are helping decide which review findings") {
                return Ok(json!({ "findings": [] }).to_string());
            }
            if prompt.starts_with("You are helping order") {
                return Ok(json!({ "findings": [] }).to_string());
            }
            if inv.agent == ReviewAgentKind::Claude {
                Ok(review(json!([finding("Number lost", 20, "wrong_result", "normal_use")]))
                    .to_string())
            } else {
                Ok(review(json!([])).to_string())
            }
        });
        let ctx_mr = AgentContext {
            config: &config,
            resolver: &resolver,
            secrets: None,
            runner: &runner_missing_reading,
        };
        let _ = run_review(
            &ctx_mr,
            &paths_missing_reading,
            repo.path(),
            &ReviewRequest { id: Some("cr-mr"), full: true, ..Default::default() },
        )
        .unwrap();
        assert!(runner_missing_reading.second_opinion_calls().is_empty());
        assert!(!paths_missing_reading.change_review_second_opinion_file().exists());
    }

    #[test]
    fn second_opinion_isolates_partial_malformed_timeout_unavailable_and_never_falls_back() {
        let repo = repository();
        std::fs::write(repo.path().join("src/new_b.rs"), "fn b() {}\n").unwrap();
        super::scope::tests::sh(repo.path(), "git add src/new_b.rs");

        let scratch = tempfile::tempdir().unwrap();
        let resolver = setup_binaries(scratch.path(), &["claude", "codex"]);
        let mut config = AppConfig::default();
        config.set_change_review_second_opinion_enabled(true);

        let run_case = |case_id: &str,
                        so_reply: Result<String, String>|
         -> (SecondOpinionReviewRecord, Vec<AgentInvocation>) {
            let paths = Paths::new(scratch.path().join(format!("data-{case_id}")));
            let runner = RecordingRunner::new(move |inv, _cwd, _timeout| {
                let prompt = inv.stdin.as_deref().unwrap_or("");
                if is_route_prompt(inv) {
                    return so_reply.clone();
                }
                if prompt.starts_with("You are doing one focused pass") {
                    return Ok(json!({
                        "filters": [], "outputs": [],
                        "findings": [
                            focused_item("Leak A", "src/new.rs", 1),
                            focused_item("Leak B", "src/new_b.rs", 1)
                        ]
                    })
                    .to_string());
                }
                if prompt.starts_with("Two reviewers reviewed") {
                    return Ok(json!({ "pairs": [] }).to_string());
                }
                if prompt.starts_with("You are deciding which review findings") {
                    return Ok(json!({
                        "findings": [
                            { "key": "F1", "holds": "yes", "cause": "before", "intent": "none" },
                            { "key": "F2", "holds": "yes", "cause": "before", "intent": "none" }
                        ]
                    })
                    .to_string());
                }
                if prompt.starts_with("You are helping order") {
                    return Ok(json!({ "findings": [] }).to_string());
                }
                Ok(review(json!([])).to_string())
            });
            let ctx = AgentContext {
                config: &config,
                resolver: &resolver,
                secrets: None,
                runner: &runner,
            };
            let report = run_review(
                &ctx,
                &paths,
                repo.path(),
                &ReviewRequest { id: Some(case_id), full: true, ..Default::default() },
            )
            .unwrap();
            assert_eq!(report.in_tier(Tier::FollowUp).count(), 2);
            let events = second_opinion::read_events(&paths.change_review_second_opinion_file());
            assert_eq!(events.len(), 1);
            let SecondOpinionEvent::Review(rec) = events.into_iter().next().unwrap() else {
                panic!("expected review record");
            };
            (rec, runner.calls())
        };

        // 1. Partial response: F1 answered as `new_path`, F2 omitted (`missing_answer`).
        let (partial, _) = run_case(
            "cr-partial",
            Ok(json!({
                "findings": [{ "key": "F1", "holds": "yes", "cause": "new_path", "intent": "none" }]
            })
            .to_string()),
        );
        assert_eq!(partial.status, ReviewOutcome::Partial);
        assert_eq!(partial.candidates[0].status, CandidateStatus::Answered);
        assert_eq!(partial.candidates[0].proposed_action, Some(ProposedAction::WouldAsk));
        assert_eq!(partial.candidates[1].status, CandidateStatus::Failed);
        assert_eq!(partial.candidates[1].proposed_action, None);
        assert_eq!(partial.candidates[1].failure_kind, Some(FailureKind::MissingAnswer));

        // 2. Malformed JSON response -> `malformed_answer`, NOT `keep_follow_up`.
        let (malformed, _) = run_case("cr-malformed", Ok("not valid json".to_owned()));
        assert_eq!(malformed.status, ReviewOutcome::Failed);
        assert_eq!(malformed.failure_kind, Some(FailureKind::MalformedAnswer));
        assert!(malformed.candidates.iter().all(|c| {
            c.status == CandidateStatus::Failed
                && c.proposed_action.is_none()
                && c.failure_kind == Some(FailureKind::MalformedAnswer)
        }));

        // 3. Timeout -> `timeout`, no retry/fallback.
        let (timed_out, calls) =
            run_case("cr-timeout", Err("Codex did not finish within 15 minutes.".to_owned()));
        assert_eq!(timed_out.status, ReviewOutcome::Failed);
        assert_eq!(timed_out.failure_kind, Some(FailureKind::Timeout));
        assert_eq!(calls.iter().filter(|inv| is_route_prompt(inv)).count(), 1);

        // 4. Unavailable model -> `unavailable_model`, never falls back to Claude or gpt-6.2-astra.
        let (unavail, calls) = run_case(
            "cr-unavail",
            Err("Codex exited with code 1: model `gpt-6.1-terra` not found".to_owned()),
        );
        assert_eq!(unavail.status, ReviewOutcome::Failed);
        assert_eq!(unavail.failure_kind, Some(FailureKind::UnavailableModel));
        let route_calls: Vec<_> = calls.iter().filter(|inv| is_route_prompt(inv)).collect();
        assert_eq!(route_calls.len(), 1);
        assert_eq!(route_calls[0].agent, ReviewAgentKind::Codex);
        assert!(route_calls[0].command.iter().any(|arg| arg == SECOND_OPINION_MODEL));

        // 5. Missing Codex binary when running shadow pass directly -> `unavailable_model`,
        //    ZERO fallback calls to Claude or any other agent.
        let claude_only = tempfile::tempdir().unwrap();
        let claude_resolver = setup_binaries(claude_only.path(), &["claude"]);
        let claude_paths = Paths::new(claude_only.path().join("data"));
        let claude_runner = RecordingRunner::new(|_inv, _cwd, _timeout| {
            panic!("runner must not be called when codex binary is unavailable");
        });
        let claude_ctx = AgentContext {
            config: &config,
            resolver: &claude_resolver,
            secrets: None,
            runner: &claude_runner,
        };
        let scope_snap = ChangeScope::collect(repo.path(), Path::new("git"), None).unwrap();
        let tree = scope::reviewed_tree(&scope_snap.worktree, Path::new("git"));
        let fake_report = ReviewReport {
            schema_version: REPORT_SCHEMA_VERSION,
            id: "cr-no-codex".to_owned(),
            worktree: scope_snap.worktree.to_string_lossy().into_owned(),
            repository: None,
            base_name: scope_snap.base_name.clone(),
            base: scope_snap.base.clone(),
            head: scope_snap.head.clone(),
            created_at_ms: 1,
            files_changed: scope_snap.files.len(),
            additions: scope_snap.additions(),
            deletions: scope_snap.deletions(),
            reviewers: Vec::new(),
            focused: None,
            checker: Some("Claude".to_owned()),
            stages: None,
            request: None,
            invoked_by: None,
            reviewed_tree: tree,
            round: None,
            harm_stage: None,
            findings: vec![Finding {
                architecture: false,
                id: "F1".to_owned(),
                tier: Tier::FollowUp,
                severity: Severity::Major,
                title: "Leak".to_owned(),
                file: "src/new.rs".to_owned(),
                line: 1,
                failure_scenario: "Leak".to_owned(),
                consequence: Consequence::SecretLeak,
                trigger: Trigger::Unusual,
                origin: Origin::Introduced,
                evidence: String::new(),
                rule: String::new(),
                security: true,
                focused: true,
                reviewers: vec!["Codex".to_owned()],
                corroborated: false,
                grounded: false,
                why: String::new(),
                withheld_as: None,
                check: Some(Check {
                    holds: Holds::Yes,
                    cause: Cause::Before,
                    intent: Intent::None,
                    ..Default::default()
                }),
                carried: None,
            }],
            notes: Vec::new(),
        };
        run_second_opinion_shadow(
            &claude_ctx,
            &claude_paths,
            &scope_snap,
            Path::new("git"),
            None,
            &fake_report,
        );
        assert!(claude_runner.calls().is_empty());
        let events = second_opinion::read_events(&claude_paths.change_review_second_opinion_file());
        assert_eq!(events.len(), 1);
        let SecondOpinionEvent::Review(rec) = &events[0] else { panic!("expected review") };
        assert_eq!(rec.status, ReviewOutcome::Failed);
        assert_eq!(rec.failure_kind, Some(FailureKind::UnavailableModel));
        assert_eq!(rec.candidates[0].failure_kind, Some(FailureKind::UnavailableModel));
        assert_eq!(rec.candidates[0].proposed_action, None);
    }

    #[test]
    fn second_opinion_isolates_stale_snapshots_before_and_during_model_run() {
        // Case 1: Worktree changes BEFORE second opinion starts -> no model call, `stale_snapshot`.
        {
            let repo = repository();
            let repo_path = repo.path().to_path_buf();
            let scratch = tempfile::tempdir().unwrap();
            let resolver = setup_binaries(scratch.path(), &["claude", "codex"]);
            let paths = Paths::new(scratch.path().join("data-before"));
            let mut config = AppConfig::default();
            config.set_change_review_second_opinion_enabled(true);

            let runner = RecordingRunner::new(move |inv, _cwd, _timeout| {
                let prompt = inv.stdin.as_deref().unwrap_or("");
                if prompt.starts_with("You are doing one focused pass") {
                    return Ok(json!({
                        "filters": [], "outputs": [],
                        "findings": [focused_item("Leak", "src/new.rs", 1)]
                    })
                    .to_string());
                }
                if prompt.starts_with("You are deciding which review findings") {
                    // Mutate a tracked file while the main check runs -> snapshot is stale before shadow pass.
                    std::fs::write(repo_path.join("src/new.rs"), "fn new() { /* mutated */ }\n")
                        .unwrap();
                    return Ok(json!({
                        "findings": [{ "key": "F1", "holds": "yes", "cause": "before", "intent": "none" }]
                    })
                    .to_string());
                }
                if prompt.starts_with("You are helping order") {
                    return Ok(json!({ "findings": [] }).to_string());
                }
                Ok(review(json!([])).to_string())
            });
            let ctx = AgentContext {
                config: &config,
                resolver: &resolver,
                secrets: None,
                runner: &runner,
            };
            let _ = run_review(
                &ctx,
                &paths,
                repo.path(),
                &ReviewRequest { id: Some("cr-stale-before"), full: true, ..Default::default() },
            )
            .unwrap();
            assert!(runner.second_opinion_calls().is_empty());
            let events = second_opinion::read_events(&paths.change_review_second_opinion_file());
            let SecondOpinionEvent::Review(rec) = &events[0] else { panic!("expected review") };
            assert_eq!(rec.status, ReviewOutcome::StaleSnapshot);
            assert_eq!(rec.batches_attempted, 0);
            assert_eq!(rec.candidates[0].failure_kind, Some(FailureKind::StaleSnapshot));
            assert_eq!(rec.candidates[0].proposed_action, None);
        }

        // Case 2: Worktree changes WHILE `gpt-6.1-terra` is running -> answer discarded as `stale_snapshot`.
        {
            let repo = repository();
            let repo_path = repo.path().to_path_buf();
            let scratch = tempfile::tempdir().unwrap();
            let resolver = setup_binaries(scratch.path(), &["claude", "codex"]);
            let paths = Paths::new(scratch.path().join("data-during"));
            let mut config = AppConfig::default();
            config.set_change_review_second_opinion_enabled(true);

            let runner = RecordingRunner::new(move |inv, _cwd, _timeout| {
                let prompt = inv.stdin.as_deref().unwrap_or("");
                if is_route_prompt(inv) {
                    // Mutate tracked file mid-flight before returning `new_path`.
                    std::fs::write(repo_path.join("src/new.rs"), "fn new() { /* midflight */ }\n")
                        .unwrap();
                    return Ok(json!({
                        "findings": [{ "key": "F1", "holds": "yes", "cause": "new_path", "intent": "none" }]
                    })
                    .to_string());
                }
                if prompt.starts_with("You are doing one focused pass") {
                    return Ok(json!({
                        "filters": [], "outputs": [],
                        "findings": [focused_item("Leak", "src/new.rs", 1)]
                    })
                    .to_string());
                }
                if prompt.starts_with("You are deciding which review findings") {
                    return Ok(json!({
                        "findings": [{ "key": "F1", "holds": "yes", "cause": "before", "intent": "none" }]
                    })
                    .to_string());
                }
                if prompt.starts_with("You are helping order") {
                    return Ok(json!({ "findings": [] }).to_string());
                }
                Ok(review(json!([])).to_string())
            });
            let ctx = AgentContext {
                config: &config,
                resolver: &resolver,
                secrets: None,
                runner: &runner,
            };
            let _ = run_review(
                &ctx,
                &paths,
                repo.path(),
                &ReviewRequest { id: Some("cr-stale-during"), full: true, ..Default::default() },
            )
            .unwrap();
            assert_eq!(runner.second_opinion_calls().len(), 1);
            let events = second_opinion::read_events(&paths.change_review_second_opinion_file());
            let SecondOpinionEvent::Review(rec) = &events[0] else { panic!("expected review") };
            assert_eq!(rec.status, ReviewOutcome::StaleSnapshot);
            assert_eq!(rec.batches_attempted, 1);
            assert_eq!(rec.candidates[0].failure_kind, Some(FailureKind::StaleSnapshot));
            assert_eq!(rec.candidates[0].proposed_action, None);
        }

        // Case 3: Worktree changes BEFORE shadow pass when 0 candidates qualify ->
        // recorded as `stale_snapshot`, NOT counted as an `empty` clean control.
        {
            let repo = repository();
            let repo_path = repo.path().to_path_buf();
            let scratch = tempfile::tempdir().unwrap();
            let resolver = setup_binaries(scratch.path(), &["claude", "codex"]);
            let paths = Paths::new(scratch.path().join("data-stale-empty"));
            let mut config = AppConfig::default();
            config.set_change_review_second_opinion_enabled(true);

            let runner = RecordingRunner::new(move |inv, _cwd, _timeout| {
                let prompt = inv.stdin.as_deref().unwrap_or("");
                if prompt.starts_with("You are doing one focused pass") {
                    std::fs::write(
                        repo_path.join("src/new.rs"),
                        "fn new() { /* stale empty */ }\n",
                    )
                    .unwrap();
                    return Ok(json!({ "filters": [], "outputs": [], "findings": [] }).to_string());
                }
                Ok(review(json!([])).to_string())
            });
            let ctx = AgentContext {
                config: &config,
                resolver: &resolver,
                secrets: None,
                runner: &runner,
            };
            let _ = run_review(
                &ctx,
                &paths,
                repo.path(),
                &ReviewRequest { id: Some("cr-stale-empty"), full: true, ..Default::default() },
            )
            .unwrap();
            assert!(runner.second_opinion_calls().is_empty());
            let summary = second_opinion::summarize(&paths.change_review_second_opinion_file());
            assert_eq!(summary.reviews_total, 1);
            assert_eq!(summary.empty_reviews, 0);
            assert_eq!(summary.reviews_with_candidates, 0);
            assert_eq!(summary.reviews_stale_snapshot, 1);
        }
    }

    #[test]
    fn eligibility_matches_screen_route_rule_exactly() {
        let added = HashSet::from(["src/new_route.rs"]);
        let base_follow_up = |id: &str, file: &str| Finding {
            architecture: false,
            id: id.to_owned(),
            tier: Tier::FollowUp,
            severity: Severity::Major,
            title: "New output skips redaction".to_owned(),
            file: file.to_owned(),
            line: 12,
            failure_scenario: "Secret reaches new output.".to_owned(),
            consequence: Consequence::SecretLeak,
            trigger: Trigger::Unusual,
            origin: Origin::Introduced,
            evidence: "emit(raw)".to_owned(),
            rule: String::new(),
            security: true,
            focused: true,
            reviewers: vec!["Codex".to_owned()],
            corroborated: false,
            grounded: true,
            why: "it holds, and the code behaved this way before the change".to_owned(),
            withheld_as: None,
            check: Some(Check {
                holds: Holds::Yes,
                cause: Cause::Before,
                intent: Intent::None,
                ..Default::default()
            }),
            carried: None,
        };

        assert!(second_opinion_is_eligible(&base_follow_up("F1", "src/new_route.rs"), &added));

        let mut req_other = base_follow_up("F2", "src/new_route.rs");
        req_other.check.as_mut().unwrap().intent = Intent::RequiredOtherwise;
        assert!(second_opinion_is_eligible(&req_other, &added));

        let mut stated = base_follow_up("F3", "src/new_route.rs");
        stated.check.as_mut().unwrap().intent = Intent::Stated;
        assert!(!second_opinion_is_eligible(&stated, &added));

        let mut unfocused = base_follow_up("F4", "src/new_route.rs");
        unfocused.focused = false;
        assert!(!second_opinion_is_eligible(&unfocused, &added));

        assert!(!second_opinion_is_eligible(&base_follow_up("F5", "src/renamed.rs"), &added));

        let mut arch = base_follow_up("F6", "src/new_route.rs");
        arch.architecture = true;
        assert!(!second_opinion_is_eligible(&arch, &added));

        let mut carried = base_follow_up("F7", "src/new_route.rs");
        carried.carried = Some(Carried {
            review: "cr-prev".to_owned(),
            id: "F1".to_owned(),
            rounds: 1,
            standing: Standing::Unchanged,
            ..Default::default()
        });
        assert!(!second_opinion_is_eligible(&carried, &added));
    }

    #[test]
    fn owner_decisions_on_carried_follow_ups_and_mid_shadow_decisions_are_recorded() {
        let repo = repository();
        let scratch = tempfile::tempdir().unwrap();
        let resolver = setup_binaries(scratch.path(), &["claude", "codex"]);
        let paths = Paths::new(scratch.path().join("data"));
        let mut config = AppConfig::default();
        config.set_change_review_second_opinion_enabled(true);
        config.save(&paths).unwrap();

        // Case 1: Decision made AFTER `save_report` while `gpt-6.1-terra` is still running
        // is reconciled as soon as the shadow `Review` record is appended.
        let paths_mid = Paths::new(scratch.path().join("data-mid"));
        config.save(&paths_mid).unwrap();
        let paths_mid_hook = paths_mid.clone();
        let runner_mid = RecordingRunner::new(move |inv, _cwd, _timeout| {
            let prompt = inv.stdin.as_deref().unwrap_or("");
            if is_route_prompt(inv) {
                // Report is already saved on disk; simulate owner deciding F1 mid-shadow.
                let (saved_report, saved_fu) =
                    follow_ups::find(&paths_mid_hook, "cr-mid", "F1").unwrap();
                follow_ups::decide(
                    &paths_mid_hook,
                    &saved_report,
                    &saved_fu,
                    follow_ups::Action::Discard,
                    None,
                )
                .unwrap();
                return Ok(json!({
                    "findings": [{ "key": "F1", "holds": "yes", "cause": "new_path", "intent": "none" }]
                })
                .to_string());
            }
            if prompt.starts_with("You are doing one focused pass") {
                return Ok(json!({
                    "filters": [], "outputs": [],
                    "findings": [focused_item("Mid-shadow leak", "src/new.rs", 1)]
                })
                .to_string());
            }
            if prompt.starts_with("Two reviewers reviewed") {
                return Ok(json!({ "pairs": [] }).to_string());
            }
            if prompt.starts_with("You are deciding which review findings") {
                return Ok(json!({
                    "findings": [{ "key": "F1", "holds": "yes", "cause": "before", "intent": "none" }]
                })
                .to_string());
            }
            if prompt.starts_with("You are helping order") {
                return Ok(json!({ "findings": [] }).to_string());
            }
            Ok(review(json!([])).to_string())
        });
        let ctx_mid = AgentContext {
            config: &config,
            resolver: &resolver,
            secrets: None,
            runner: &runner_mid,
        };
        let _ = run_review(
            &ctx_mid,
            &paths_mid,
            repo.path(),
            &ReviewRequest { id: Some("cr-mid"), full: true, ..Default::default() },
        )
        .unwrap();
        let summary_mid = second_opinion::summarize(&paths_mid.change_review_second_opinion_file());
        assert_eq!(summary_mid.owner_decisions_matched, 1);
        assert_eq!(summary_mid.candidates[0].owner_action, Some(OwnerAction::Discard));

        // Case 2: First review -> re-review carries the Follow-up -> owner decides using the
        // re-review's report ID -> logged against the originating first review's candidate.
        let runner_carry = RecordingRunner::new(|inv, _cwd, _timeout| {
            let prompt = inv.stdin.as_deref().unwrap_or("");
            if is_route_prompt(inv) {
                return Ok(json!({
                    "findings": [{ "key": "F1", "holds": "yes", "cause": "new_path", "intent": "none" }]
                })
                .to_string());
            }
            if prompt.starts_with("You are doing one focused pass") {
                return Ok(json!({
                    "filters": [], "outputs": [],
                    "findings": [focused_item("Carried leak", "src/new.rs", 1)]
                })
                .to_string());
            }
            if prompt.starts_with("Two reviewers reviewed") {
                return Ok(json!({ "pairs": [] }).to_string());
            }
            if prompt.starts_with("You are deciding which review findings") {
                return Ok(json!({
                    "findings": [{ "key": "F1", "holds": "yes", "cause": "before", "intent": "none" }]
                })
                .to_string());
            }
            if prompt.starts_with("You are helping order")
                || prompt.starts_with("You are checking whether an edit")
            {
                return Ok(json!({ "findings": [] }).to_string());
            }
            Ok(review(json!([])).to_string())
        });
        let ctx_carry = AgentContext {
            config: &config,
            resolver: &resolver,
            secrets: None,
            runner: &runner_carry,
        };
        let first = run_review(
            &ctx_carry,
            &paths,
            repo.path(),
            &ReviewRequest { id: Some("cr-orig"), full: false, ..Default::default() },
        )
        .unwrap();
        assert_eq!(first.in_tier(Tier::FollowUp).count(), 1);

        // Edit an unrelated file and run a re-review so the Follow-up is carried into `cr-rerev`.
        let lib = std::fs::read_to_string(repo.path().join("src/lib.rs")).unwrap();
        std::fs::write(repo.path().join("src/lib.rs"), lib.replace("line 5\n", "line five\n"))
            .unwrap();
        let second = run_review(
            &ctx_carry,
            &paths,
            repo.path(),
            &ReviewRequest { id: Some("cr-rerev"), full: false, ..Default::default() },
        )
        .unwrap();
        assert!(second.round.as_ref().unwrap().is_rereview());
        let carried_fu = second.in_tier(Tier::FollowUp).next().unwrap().clone();
        assert_eq!(carried_fu.carried.as_ref().unwrap().review, "cr-orig");

        // Owner decides via the re-review's report (`cr-rerev`), matching `cr-orig`'s tracked candidate.
        follow_ups::decide(
            &paths,
            &second,
            &carried_fu,
            follow_ups::Action::Ticket,
            Some("TEM-42"),
        )
        .unwrap();
        let summary_carry = second_opinion::summarize(&paths.change_review_second_opinion_file());
        assert_eq!(summary_carry.owner_decisions_matched, 1);
        assert_eq!(summary_carry.candidates[0].review_id, "cr-orig");
        assert_eq!(summary_carry.candidates[0].owner_action, Some(OwnerAction::Ticket));
    }
}

/// Runs what it is given through an inner runner, and keeps each invocation.
struct Kept<'a>(&'a dyn CommandRunner, std::sync::Mutex<Vec<AgentInvocation>>);

impl CommandRunner for Kept<'_> {
    fn run(
        &self,
        invocation: &AgentInvocation,
        cwd: &Path,
        timeout: Duration,
    ) -> Result<String, String> {
        self.1.lock().unwrap().push(invocation.clone());
        self.0.run(invocation, cwd, timeout)
    }
}

impl Kept<'_> {
    fn take(&self) -> Vec<AgentInvocation> {
        std::mem::take(&mut *self.1.lock().unwrap())
    }
}

/// Codex is told once each to leave the user's memories and its session
/// history alone, and still reads its prompt from standard input.
fn assert_impersonal(invocation: &AgentInvocation) {
    let command = &invocation.command;
    assert_eq!(invocation.agent, ReviewAgentKind::Codex);
    assert_eq!(command.iter().filter(|arg| *arg == "--ephemeral").count(), 1, "{command:?}");
    let off = command.windows(2).filter(|two| *two == ["-c", "features.memories=false"]);
    assert_eq!(off.count(), 1, "{command:?}");
    assert_eq!(command.iter().filter(|arg| *arg == "-").count(), 1, "{command:?}");
    assert_eq!(command.last().map(String::as_str), Some("-"), "{command:?}");
}

#[test]
fn codex_uses_neither_memories_nor_session_history_in_a_review_or_a_replay() {
    let agents = Agents::new();
    let found = review(json!([
        finding("Number lost", 20, "wrong_result", "normal_use"),
        finding("Asked for", 20, "wrong_result", "normal_use"),
    ]));
    // Alone, Codex does every stage.
    agents.install("codex", &found, &NO_PAIRS(), 0);
    agents.checks(
        "codex",
        &json!({ "findings": [
            { "key": "F1", "holds": "yes", "cause": "change", "intent": "none", "why": "It holds." },
            { "key": "F2", "holds": "yes", "cause": "change", "intent": "stated",
              "quote": "Spell out the numbers.", "source": "request", "why": "It was asked for." },
        ] }),
    );
    let kept = Kept(&agents, std::sync::Mutex::new(Vec::new()));
    let context = AgentContext {
        config: &agents.config,
        resolver: &agents.resolver,
        secrets: None,
        runner: &kept,
    };
    let repo = repository();
    let request =
        ReviewRequest { request: Some("Spell out the numbers."), full: true, ..Default::default() };
    let paths = Paths::new(agents.dir.path().join("data"));
    let report = run_review(&context, &paths, repo.path(), &request).unwrap();

    let ran = kept.take();
    for (stage, prompt) in [
        ("focused pass", "You are doing one focused pass"),
        ("pairing", "Two reviewers reviewed"),
        ("check", "You are deciding which review findings"),
        ("reading question", "You are helping decide which review findings"),
        ("harm question", "You are helping order"),
    ] {
        assert!(
            ran.iter().any(|run| run.stdin.as_deref().unwrap().starts_with(prompt)),
            "no {stage}"
        );
    }
    // Those five, and the two reviewers.
    assert!(ran.len() >= 7, "{}", ran.len());
    ran.iter().for_each(assert_impersonal);

    let scope = ChangeScope::collect(repo.path(), Path::new("git"), None).unwrap();
    let findings: Vec<&Finding> = report.findings.iter().filter(|f| f.check.is_some()).collect();
    let settings = settings::for_agent(ReviewAgentKind::Codex, settings::Stage::Check);
    replay::check(&context, &scope, None, &findings, ReviewAgentKind::Codex, &settings);
    let replayed = kept.take();
    assert_eq!(replayed.len(), 1);
    assert_impersonal(&replayed[0]);
    // A replay runs what the review ran.
    let checked = ran
        .iter()
        .find(|run| run.stdin.as_deref().unwrap().starts_with("You are deciding which"))
        .unwrap();
    assert_eq!(replayed[0].command, checked.command);

    assert_impersonal(&settings::second_opinion_invocation(&context, "PROMPT").unwrap());
}

#[test]
fn run_review_records_exact_harm_stage_and_replays_open_location_follow_up_unanswered_and_renumbered()
 {
    let agents = Agents::new();
    // Claude reports:
    // - "Fix bug" (line 20, corroborated with Codex -> pre-sort F1, stays Fix)
    // - "Open scope bug" (line 20 -> pre-sort F2, becomes open-reading Ask)
    // - "Stated intent bug" (line 20 -> pre-sort F3, Ask via stated intent, unanswered in harm)
    // - "Pre-existing from diff" (line 20 -> pre-sort F4, FollowUp via cause=before)
    // - "Out of scope bug" (line 35 -> withheld OutOfScope by rules -> may_be_follow_up ->
    //   checked in to_follow -> checker says cause=change -> location-based Ask!)
    // - "Tiny nit" (line 20, style -> withheld Nit, never checked)
    let claude = review(json!([
        finding("Fix bug", 20, "data_loss", "normal_use"),
        finding("Open scope bug", 20, "wrong_result", "normal_use"),
        finding("Stated intent bug", 20, "wrong_result", "normal_use"),
        finding("Pre-existing from diff", 20, "wrong_result", "normal_use"),
        finding("Out of scope bug", 35, "wrong_result", "normal_use"),
        finding("Tiny nit", 20, "style", "normal_use"),
    ]));
    let codex = review(json!([finding("Fix bug", 20, "data_loss", "normal_use")]));
    agents.install("claude", &claude, &json!({ "pairs": [{ "a": "A1", "b": "B1" }] }), 0);
    agents.install("codex", &codex, &NO_PAIRS(), 0);

    // Pre-sort order from `decide::decide`:
    //   F1: Fix bug (corroborated, Blocker)
    //   F2: Open scope bug (Major, Fix)
    //   F3: Stated intent bug (Major, Fix)
    //   F4: Pre-existing from diff (Major, Fix)
    //   F5: Out of scope bug (Major, Withheld OutOfScope -> to_follow)
    //   F6: Tiny nit (Nit, Withheld Nit)
    agents.checks(
        "claude",
        &json!({ "findings": [
            { "key": "F1", "holds": "yes", "cause": "change", "intent": "none", "why": "fix bug holds" },
            { "key": "F2", "holds": "yes", "cause": "change", "intent": "none", "why": "open scope holds" },
            { "key": "F3", "holds": "yes", "cause": "change", "intent": "stated",
              "quote": "Spell out the numbers.", "source": "request", "why": "stated intent holds" },
            { "key": "F4", "holds": "yes", "cause": "before", "intent": "none", "why": "older issue" },
            { "key": "F5", "holds": "yes", "cause": "change", "intent": "none", "why": "location-based ask" }
        ] }),
    );
    agents.readings(
        "claude",
        &json!({ "findings": [
            { "key": "F1", "reading": "one", "why": "plain defect" },
            { "key": "F2", "reading": "open", "quote": "Spell out the numbers.",
              "source": "request", "other_reading": "only line 20 was requested" }
        ] }),
    );
    // Harm receives F2, F3, F4, F5 in pre-sort order.
    // - F2 (open reading) -> limited
    // - F3 (stated intent) -> OMITTED (unanswered!)
    // - F4 (follow-up) -> serious
    // - F5 (location-based Ask) -> serious (causes F5 to sort FIRST under Ask, becoming final F2!)
    agents.harms(
        "claude",
        &json!({ "findings": [
            { "key": "F2", "harm": "limited", "because": "Minor inconvenience." },
            { "key": "F4", "harm": "serious", "because": "Corrupts persisted state." },
            { "key": "F5", "harm": "serious", "because": "Bypasses validation on caller path." }
        ] }),
    );

    let repo = repository();
    let request = ReviewRequest { request: Some("Spell out the numbers."), ..Default::default() };
    let report = agents.review(repo.path(), &request).unwrap();

    // Confirm final renumbered tiers and IDs:
    //   F1: Fix ("Fix bug")
    //   F2: Ask serious ("Out of scope bug", pre-sort F5!)
    //   F3: Ask limited ("Open scope bug", pre-sort F2!)
    //   F4: Ask unrated ("Stated intent bug", pre-sort F3!)
    //   F5: FollowUp serious ("Pre-existing from diff", pre-sort F4!)
    //   F6: Withheld Nit ("Tiny nit")
    let by_title = |title: &str| {
        report
            .findings
            .iter()
            .find(|f| f.title == title)
            .unwrap_or_else(|| panic!("missing {title}"))
    };
    assert_eq!(by_title("Fix bug").id, "F1");
    assert_eq!(by_title("Fix bug").tier, Tier::Fix);
    assert_eq!(by_title("Out of scope bug").id, "F2");
    assert_eq!(by_title("Out of scope bug").tier, Tier::Ask);
    assert_eq!(by_title("Open scope bug").id, "F3");
    assert_eq!(by_title("Open scope bug").tier, Tier::Ask);
    assert_eq!(by_title("Stated intent bug").id, "F4");
    assert_eq!(by_title("Stated intent bug").tier, Tier::Ask);
    assert_eq!(by_title("Stated intent bug").check.as_ref().unwrap().harm, Harm::Unrated);
    assert_eq!(by_title("Pre-existing from diff").id, "F5");
    assert_eq!(by_title("Pre-existing from diff").tier, Tier::FollowUp);

    // Exact recorded harmStage metadata preserves pre-sort keys, order, batch,
    // missing answer status, and final IDs without duplicating source text.
    let record = report.harm_stage.as_ref().expect("new report records harmStage");
    assert_eq!(record.batch_size, Some(CHECK_BATCH));
    assert!(record.failed_batches.is_empty());
    assert_eq!(
        record.inputs,
        vec![
            HarmInputRecord {
                input_key: "F2".into(),
                finding_id: "F3".into(),
                batch: 0,
                answered: true
            },
            HarmInputRecord {
                input_key: "F3".into(),
                finding_id: "F4".into(),
                batch: 0,
                answered: false
            },
            HarmInputRecord {
                input_key: "F4".into(),
                finding_id: "F5".into(),
                batch: 0,
                answered: true
            },
            HarmInputRecord {
                input_key: "F5".into(),
                finding_id: "F2".into(),
                batch: 0,
                answered: true
            },
        ]
    );
    let record_json = serde_json::to_string(record).unwrap();
    assert!(!record_json.contains("Open scope bug"));
    assert!(!record_json.contains("line twenty"));
    assert!(!record_json.contains("Spell out the numbers"));

    // Production Markdown page is identical with or without harm_stage metadata.
    let mut legacy_report = report.clone();
    legacy_report.harm_stage = None;
    assert_eq!(page::report_markdown(&report), page::report_markdown(&legacy_report));

    // Exact replay plan + offline mock replay maps pre-sort answers back to final IDs.
    let exact_plan = replay::harm_plan(&report);
    assert_eq!(exact_plan.mode, replay::HarmReplayMode::Exact);
    assert!(exact_plan.mismatches.is_empty(), "{:?}", exact_plan.mismatches);
    let scope = ChangeScope::collect(repo.path(), Path::new("git"), None).unwrap();
    let context = AgentContext {
        config: &agents.config,
        resolver: &agents.resolver,
        secrets: None,
        runner: &agents,
    };
    let runs = replay::harm_for_plan(
        &context,
        &scope,
        &exact_plan,
        ReviewAgentKind::Claude,
        &settings::RunSettings::default(),
    );
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].asked, vec!["F2", "F3", "F4", "F5"]);
    assert_eq!(runs[0].finding_ids, vec!["F3", "F4", "F5", "F2"]);
    let replayed = replay::harms(&runs);
    assert_eq!(replayed.get("F3"), Some(&Harm::Limited));
    assert_eq!(replayed.get("F4"), None);
    assert_eq!(replayed.get("F5"), Some(&Harm::Serious));
    assert_eq!(replayed.get("F2"), Some(&Harm::Serious));

    // Legacy reconstruction on the same report without harmStage recovers all 4
    // weighed findings (including open reading, unanswered Ask, location-based Ask,
    // and Follow-up) and excludes Fix and Nit.
    let legacy_plan = replay::harm_plan(&legacy_report);
    assert_eq!(legacy_plan.mode, replay::HarmReplayMode::Reconstructed);
    assert!(legacy_plan.mismatches.is_empty(), "{:?}", legacy_plan.mismatches);
    assert_eq!(legacy_plan.finding_ids(), vec!["F2", "F3", "F4", "F5"]);
}

#[test]
fn rereview_harm_stage_excludes_carried_findings_and_tracks_new_finding_final_id() {
    let agents = Agents::new();
    let repo = repository();

    // Round 1: one stated-intent Ask (line 20) and one Follow-up (line 20).
    let round1_findings = review(json!([
        finding("Carried ask", 20, "wrong_result", "normal_use"),
        finding("Carried follow-up", 20, "wrong_result", "normal_use"),
    ]));
    agents.install("claude", &round1_findings, &NO_PAIRS(), 0);
    agents.install("codex", &review(json!([])), &NO_PAIRS(), 0);
    agents.checks(
        "claude",
        &json!({ "findings": [
            { "key": "F1", "holds": "yes", "cause": "change", "intent": "stated",
              "quote": "Spell out the numbers.", "source": "request", "why": "round 1 ask" },
            { "key": "F2", "holds": "yes", "cause": "before", "intent": "none", "why": "round 1 fu" }
        ] }),
    );
    agents.harms(
        "claude",
        &json!({ "findings": [
            { "key": "F1", "harm": "serious", "because": "Serious round 1 ask." },
            { "key": "F2", "harm": "limited", "because": "Limited round 1 fu." }
        ] }),
    );
    let request = ReviewRequest { request: Some("Spell out the numbers."), ..Default::default() };
    let first = agents.review_again(repo.path(), &request).unwrap();
    assert_eq!(first.harm_stage.as_ref().unwrap().inputs.len(), 2);

    // Edit line 5 (keeping line 20's carried findings still_present) and add a
    // new open-reading Ask finding on line 5 in round 2.
    let lib = std::fs::read_to_string(repo.path().join("src/lib.rs")).unwrap();
    std::fs::write(repo.path().join("src/lib.rs"), lib.replace("line 5\n", "line five\n")).unwrap();
    let round2_findings = review(json!([finding("New edit ask", 5, "wrong_result", "normal_use")]));
    agents.install("claude", &round2_findings, &NO_PAIRS(), 0);
    agents.standings(
        "claude",
        &json!({ "findings": [
            { "key": "F1", "standing": "still_present", "why": "still there" }
        ] }),
    );
    agents.checks(
        "claude",
        &json!({ "findings": [
            { "key": "F1", "holds": "yes", "cause": "change", "intent": "none",
              "since_review": "edit", "why": "new edit issue" }
        ] }),
    );
    agents.readings(
        "claude",
        &json!({ "findings": [
            { "key": "F1", "reading": "open", "quote": "Spell out the numbers.",
              "source": "request", "other_reading": "line 5 is optional" }
        ] }),
    );
    agents.harms(
        "claude",
        &json!({ "findings": [
            { "key": "F1", "harm": "limited", "because": "Limited new ask." }
        ] }),
    );

    let second = agents.review_again(repo.path(), &request).unwrap();
    assert!(second.round.as_ref().unwrap().is_rereview());
    // Carried serious Ask sorts ahead of the new limited Ask, so the new finding
    // is renumbered from pre-sort F1 to final F2.
    let new_finding = second.findings.iter().find(|f| f.title == "New edit ask").unwrap();
    assert_eq!(new_finding.id, "F2");
    assert!(new_finding.carried.is_none());

    let record = second.harm_stage.as_ref().unwrap();
    assert_eq!(
        record.inputs,
        vec![HarmInputRecord {
            input_key: "F1".into(),
            finding_id: "F2".into(),
            batch: 0,
            answered: true,
        }]
    );
    let exact_plan = replay::harm_plan(&second);
    assert_eq!(exact_plan.mode, replay::HarmReplayMode::Exact);
    assert!(exact_plan.mismatches.is_empty(), "{:?}", exact_plan.mismatches);
    assert_eq!(exact_plan.finding_ids(), vec!["F2"]);

    // Legacy reconstruction on the same re-review report also excludes carried
    // items and selects only the new Ask finding.
    let mut legacy_second = second.clone();
    legacy_second.harm_stage = None;
    let legacy_plan = replay::harm_plan(&legacy_second);
    assert_eq!(legacy_plan.mode, replay::HarmReplayMode::Reconstructed);
    assert!(legacy_plan.mismatches.is_empty(), "{:?}", legacy_plan.mismatches);
    assert_eq!(legacy_plan.finding_ids(), vec!["F2"]);
}

#[test]
fn opt_in_eval_pair_capture_preserves_identity_across_renumbering_and_leaves_live_reports_identical()
 {
    let agents = Agents::new();
    let repo = repository();

    // Two pairs with identical displayed titles/lines and opposite grounded sides.
    // Non-lead private scenario text must stay strictly in the isolated capture file.
    let claude = review(json!([
        {
            "title": "Shared defect title", "file": "src/lib.rs", "line": 20,
            "caused_by_file": "src/lib.rs", "caused_by_line": 20,
            "failure_scenario": "PRIVATE_CLAUDE_SLOT0_UNGROUNDED",
            "consequence": "wrong_result", "trigger": "normal_use", "origin": "introduced",
            "evidence": "not in file A0", "rule": "", "security": false
        },
        {
            "title": "Shared defect title", "file": "src/lib.rs", "line": 20,
            "caused_by_file": "src/lib.rs", "caused_by_line": 20,
            "failure_scenario": "Grounded Claude lead scenario slot 1.",
            "consequence": "wrong_result", "trigger": "normal_use", "origin": "introduced",
            "evidence": "line twenty", "rule": "", "security": false
        }
    ]));
    let codex = review(json!([
        {
            "title": "Shared defect title", "file": "src/lib.rs", "line": 20,
            "caused_by_file": "src/lib.rs", "caused_by_line": 20,
            "failure_scenario": "Grounded Codex lead scenario slot 0.",
            "consequence": "wrong_result", "trigger": "normal_use", "origin": "introduced",
            "evidence": "line twenty", "rule": "", "security": false
        },
        {
            "title": "Shared defect title", "file": "src/lib.rs", "line": 20,
            "caused_by_file": "src/lib.rs", "caused_by_line": 20,
            "failure_scenario": "PRIVATE_CODEX_SLOT1_UNGROUNDED",
            "consequence": "wrong_result", "trigger": "normal_use", "origin": "introduced",
            "evidence": "not in file B1", "rule": "", "security": false
        }
    ]));
    let pairs = json!({
        "pairs": [
            { "a": "A99", "b": "B1" },
            { "a": "A1", "b": "B1" },
            { "a": "A1", "b": "B2" },
            { "a": "A2", "b": "B2" }
        ]
    });
    agents.install("claude", &claude, &pairs, 0);
    agents.install("codex", &codex, &NO_PAIRS(), 0);
    // Settlement moves pre-sort F1 -> Ask (new_path) and keeps pre-sort F2 -> Fix (change),
    // renumbering pre-sort F2 to final F1 and pre-sort F1 to final F2.
    agents.checks(
        "claude",
        &json!({ "findings": [
            { "key": "F1", "holds": "yes", "cause": "new_path", "intent": "none", "why": "older path" },
            { "key": "F2", "holds": "yes", "cause": "change", "intent": "none", "why": "new bug" }
        ] }),
    );
    agents.readings("claude", &json!({ "findings": [{ "key": "F2", "reading": "one" }] }));
    agents.harms(
        "claude",
        &json!({ "findings": [{ "key": "F1", "harm": "limited", "because": "Limited impact." }] }),
    );

    // 1. Default run (eval_capture = None): no capture written.
    let eval_dir = tempfile::tempdir().unwrap();
    let stock_request = ReviewRequest {
        base: Some("main"),
        id: Some("cr-stock-pair-test"),
        full: true,
        ..Default::default()
    };
    assert!(stock_request.eval_capture.is_none());
    let stock = agents.review(repo.path(), &stock_request).unwrap();
    assert!(!eval_dir.path().join("captures").exists());

    // 2. Opt-in dev capture run: identical live report + isolated private capture file.
    let capture_request = ReviewRequest {
        base: Some("main"),
        id: Some("cr-captured-pair-test"),
        full: true,
        eval_capture: Some(EvalCaptureConfig {
            eval_dir: eval_dir.path().to_path_buf(),
            split: "dev".to_owned(),
            case_id: "syn-pair-001".to_owned(),
            repeat: 2,
        }),
        ..Default::default()
    };
    let captured_report = agents.review(repo.path(), &capture_request).unwrap();

    // Live findings, reviewers, notes, and harm_stage are byte-identical to stock.
    assert_eq!(stock.findings, captured_report.findings);
    assert_eq!(
        serde_json::to_vec(&stock.findings).unwrap(),
        serde_json::to_vec(&captured_report.findings).unwrap()
    );
    assert_eq!(stock.reviewers, captured_report.reviewers);
    assert_eq!(stock.notes, captured_report.notes);
    assert_eq!(stock.harm_stage, captured_report.harm_stage);

    // Normal saved report on disk never includes non-lead private scenario text.
    let saved_report_text = std::fs::read_to_string(
        agents.dir.path().join("data/change-reviews/cr-captured-pair-test.json"),
    )
    .unwrap();
    assert!(!saved_report_text.contains("PRIVATE_CLAUDE_SLOT0_UNGROUNDED"));
    assert!(!saved_report_text.contains("PRIVATE_CODEX_SLOT1_UNGROUNDED"));
    assert!(!saved_report_text.contains("acceptedPairs"));

    // Isolated capture file exists with mode 0600 inside a 0700 directory.
    let captures_dir = eval_dir.path().join("captures");
    let capture_path = captures_dir.join("syn-pair-001.2.json");
    assert_eq!(std::fs::metadata(&captures_dir).unwrap().permissions().mode() & 0o777, 0o700);
    assert_eq!(std::fs::metadata(&capture_path).unwrap().permissions().mode() & 0o777, 0o600);

    let capture: EvalPairCapture =
        serde_json::from_slice(&std::fs::read(&capture_path).unwrap()).unwrap();
    assert_eq!(capture.schema_version, eval_capture::PAIR_CAPTURE_SCHEMA_VERSION);
    assert_eq!(capture.case_id, "syn-pair-001");
    assert_eq!(capture.repeat, 2);
    assert_eq!(capture.split, "dev");
    assert_eq!(capture.report_id, "cr-captured-pair-test");
    assert_eq!(capture.pairing_mode, "model");
    assert_eq!(capture.reviewer_finding_counts, [2, 2]);
    assert_eq!(capture.accepted_pairs.len(), 2);

    // Pair 0 (A0/B0): Codex (reviewer 1) won lead because Claude (reviewer 0) was ungrounded.
    // Pre-sort F1 moved to Ask -> renumbered to final F2.
    let p0 = &capture.accepted_pairs[0];
    assert_eq!((p0.slot_a, p0.slot_b, p0.lead_reviewer), (0, 0, 1));
    assert_eq!((p0.side_a.grounded, p0.side_b.grounded), (false, true));
    assert_eq!(p0.side_a.failure_scenario, "PRIVATE_CLAUDE_SLOT0_UNGROUNDED");
    assert_eq!(p0.side_b.failure_scenario, "Grounded Codex lead scenario slot 0.");
    assert_eq!(
        (p0.pre_sort_id.as_str(), p0.finding_id.as_str(), p0.final_tier.as_str()),
        ("F1", "F2", "ask")
    );

    // Pair 1 (A1/B1): Claude (reviewer 0) won lead because Codex (reviewer 1) was ungrounded.
    // Pre-sort F2 stayed Fix -> renumbered to final F1.
    let p1 = &capture.accepted_pairs[1];
    assert_eq!((p1.slot_a, p1.slot_b, p1.lead_reviewer), (1, 1, 0));
    assert_eq!((p1.side_a.grounded, p1.side_b.grounded), (true, false));
    assert_eq!(p1.side_a.failure_scenario, "Grounded Claude lead scenario slot 1.");
    assert_eq!(p1.side_b.failure_scenario, "PRIVATE_CODEX_SLOT1_UNGROUNDED");
    assert_eq!(
        (p1.pre_sort_id.as_str(), p1.finding_id.as_str(), p1.final_tier.as_str()),
        ("F2", "F1", "fix")
    );
}

#[test]
fn eval_pair_capture_fails_closed_before_running_reviewers_on_invalid_scope() {
    let agents = Agents::new();
    let repo = repository();
    let eval_dir = tempfile::tempdir().unwrap();

    // No agents installed at all: fail-closed validation must reject immediately
    // before attempting to launch reviewers or create capture files.
    let heldout = ReviewRequest {
        base: Some("main"),
        full: true,
        eval_capture: Some(EvalCaptureConfig {
            eval_dir: eval_dir.path().to_path_buf(),
            split: "heldout".to_owned(),
            case_id: "case-held".to_owned(),
            repeat: 1,
        }),
        ..Default::default()
    };
    let err = agents.review_again(repo.path(), &heldout).unwrap_err();
    assert!(err.contains("heldout"), "{err}");
    assert!(!eval_dir.path().join("captures").exists());

    // Non-full review (re-review) fails closed.
    let non_full = ReviewRequest {
        base: Some("main"),
        full: false,
        eval_capture: Some(EvalCaptureConfig {
            eval_dir: eval_dir.path().to_path_buf(),
            split: "dev".to_owned(),
            case_id: "case-dev".to_owned(),
            repeat: 1,
        }),
        ..Default::default()
    };
    let err = agents.review_again(repo.path(), &non_full).unwrap_err();
    assert!(err.contains("full review"), "{err}");

    // Capture inside Tempest data dir or worktree fails closed.
    let in_data = ReviewRequest {
        base: Some("main"),
        full: true,
        eval_capture: Some(EvalCaptureConfig {
            eval_dir: agents.dir.path().join("data"),
            split: "dev".to_owned(),
            case_id: "case-dev".to_owned(),
            repeat: 1,
        }),
        ..Default::default()
    };
    let err = agents.review_again(repo.path(), &in_data).unwrap_err();
    assert!(err.contains("data directory"), "{err}");

    let in_worktree = ReviewRequest {
        base: Some("main"),
        full: true,
        eval_capture: Some(EvalCaptureConfig {
            eval_dir: repo.path().to_path_buf(),
            split: "dev".to_owned(),
            case_id: "case-dev".to_owned(),
            repeat: 1,
        }),
        ..Default::default()
    };
    let err = agents.review_again(repo.path(), &in_worktree).unwrap_err();
    assert!(err.contains("worktree"), "{err}");
}

#[test]
fn eval_pair_capture_preserves_unchanged_secondary_only_sources_and_keeps_live_snapshots_unchanged()
{
    let agents = Agents::new();
    let repo = repository();
    let repo_root = std::fs::canonicalize(repo.path()).unwrap();

    // Seed unchanged tracked files on main before the branch change:
    // - src/unchanged_fix_secondary.rs: cited ONLY by non-lead of a Fix pair
    // - src/unchanged_ask_secondary.rs: cited ONLY by non-lead of an Ask pair
    // - src/unchanged_followup_secondary.rs: cited ONLY by non-lead of a FollowUp pair
    // - src/withheld_only.rs: cited ONLY by a Withheld accepted pair
    // - src/same_file.rs: changed in the branch alongside src/lib.rs
    let fix_sec_orig = "pub fn unchanged_fix_caller() -> usize { 42 }\n";
    let ask_sec_orig = "pub fn unchanged_ask_caller() -> bool { true }\n";
    let follow_sec_orig = "pub fn unchanged_followup_caller() -> &'static str { \"old\" }\n";
    let withheld_only_orig = "pub fn withheld_only_helper() {}\n";

    std::fs::write(repo_root.join("src/unchanged_fix_secondary.rs"), fix_sec_orig).unwrap();
    std::fs::write(repo_root.join("src/unchanged_ask_secondary.rs"), ask_sec_orig).unwrap();
    std::fs::write(repo_root.join("src/unchanged_followup_secondary.rs"), follow_sec_orig).unwrap();
    std::fs::write(repo_root.join("src/withheld_only.rs"), withheld_only_orig).unwrap();
    std::fs::write(repo_root.join("src/same_file.rs"), "pub fn same_file() -> usize { 1 }\n")
        .unwrap();
    super::scope::tests::sh(
        &repo_root,
        "git stash push -q -- src/lib.rs && git checkout -q main && git add src/unchanged_fix_secondary.rs src/unchanged_ask_secondary.rs src/unchanged_followup_secondary.rs src/withheld_only.rs src/same_file.rs && git commit -q -m 'base unchanged files' && git checkout -q - && git merge -q --no-edit main && git stash pop -q",
    );
    std::fs::write(repo_root.join("src/same_file.rs"), "pub fn same_file() -> usize { 2 }\n")
        .unwrap();
    super::scope::tests::sh(&repo_root, "git add src/same_file.rs && git commit -q -m 'edit same'");

    // Claude (reviewer 0) reports the unchanged secondary files (ungrounded or non-lead),
    // Codex (reviewer 1) reports the changed files (grounded lead).
    let claude = review(json!([
        {
            "title": "Different-file Fix defect",
            "file": "src/unchanged_fix_secondary.rs", "line": 1,
            "caused_by_file": "src/lib.rs", "caused_by_line": 20,
            "failure_scenario": "PRIVATE_SECONDARY_FIX_SCENARIO",
            "consequence": "wrong_result", "trigger": "normal_use", "origin": "introduced",
            "evidence": "not in file A0", "rule": "", "security": false
        },
        {
            "title": "Same-file Fix defect",
            "file": "src/same_file.rs", "line": 1,
            "caused_by_file": "src/same_file.rs", "caused_by_line": 1,
            "failure_scenario": "Claude same-file scenario.",
            "consequence": "wrong_result", "trigger": "normal_use", "origin": "introduced",
            "evidence": "same_file() -> usize { 2 }", "rule": "", "security": false
        },
        {
            "title": "Different-file Ask defect",
            "file": "src/unchanged_ask_secondary.rs", "line": 1,
            "caused_by_file": "src/lib.rs", "caused_by_line": 20,
            "failure_scenario": "PRIVATE_SECONDARY_ASK_SCENARIO",
            "consequence": "wrong_result", "trigger": "normal_use", "origin": "introduced",
            "evidence": "not in file A2", "rule": "", "security": false
        },
        {
            "title": "Different-file FollowUp defect",
            "file": "src/unchanged_followup_secondary.rs", "line": 1,
            "caused_by_file": "src/lib.rs", "caused_by_line": 20,
            "failure_scenario": "PRIVATE_SECONDARY_FOLLOWUP_SCENARIO",
            "consequence": "wrong_result", "trigger": "normal_use", "origin": "introduced",
            "evidence": "not in file A3", "rule": "", "security": false
        },
        {
            "title": "Withheld minor nit",
            "file": "src/withheld_only.rs", "line": 1,
            "caused_by_file": "src/lib.rs", "caused_by_line": 20,
            "failure_scenario": "Minor nit in withheld-only file.",
            "consequence": "style", "trigger": "normal_use", "origin": "introduced",
            "evidence": "withheld_only_helper", "rule": "", "security": false
        }
    ]));
    let codex = review(json!([
        {
            "title": "Different-file Fix defect",
            "file": "src/lib.rs", "line": 20,
            "caused_by_file": "src/lib.rs", "caused_by_line": 20,
            "failure_scenario": "Lead Codex Fix scenario.",
            "consequence": "wrong_result", "trigger": "normal_use", "origin": "introduced",
            "evidence": "line twenty", "rule": "", "security": false
        },
        {
            "title": "Same-file Fix defect",
            "file": "src/same_file.rs", "line": 1,
            "caused_by_file": "src/same_file.rs", "caused_by_line": 1,
            "failure_scenario": "Codex same-file scenario.",
            "consequence": "wrong_result", "trigger": "normal_use", "origin": "introduced",
            "evidence": "same_file() -> usize { 2 }", "rule": "", "security": false
        },
        {
            "title": "Different-file Ask defect",
            "file": "src/lib.rs", "line": 20,
            "caused_by_file": "src/lib.rs", "caused_by_line": 20,
            "failure_scenario": "Lead Codex Ask scenario.",
            "consequence": "wrong_result", "trigger": "normal_use", "origin": "introduced",
            "evidence": "line twenty", "rule": "", "security": false
        },
        {
            "title": "Different-file FollowUp defect",
            "file": "src/lib.rs", "line": 20,
            "caused_by_file": "src/lib.rs", "caused_by_line": 20,
            "failure_scenario": "Lead Codex FollowUp scenario.",
            "consequence": "wrong_result", "trigger": "normal_use", "origin": "introduced",
            "evidence": "line twenty", "rule": "", "security": false
        },
        {
            "title": "Withheld minor nit",
            "file": "src/withheld_only.rs", "line": 1,
            "caused_by_file": "src/lib.rs", "caused_by_line": 20,
            "failure_scenario": "Codex minor nit in withheld-only file.",
            "consequence": "style", "trigger": "normal_use", "origin": "introduced",
            "evidence": "withheld_only_helper", "rule": "", "security": false
        }
    ]));
    let pairs = json!({
        "pairs": [
            { "a": "A1", "b": "B1" },
            { "a": "A2", "b": "B2" },
            { "a": "A3", "b": "B3" },
            { "a": "A4", "b": "B4" },
            { "a": "A5", "b": "B5" }
        ]
    });
    agents.install("claude", &claude, &pairs, 0);
    agents.install("codex", &codex, &NO_PAIRS(), 0);
    agents.checks(
        "claude",
        &json!({ "findings": [
            { "key": "F1", "holds": "yes", "cause": "change", "intent": "none", "why": "fix diff-file" },
            { "key": "F2", "holds": "yes", "cause": "change", "intent": "none", "why": "fix same-file" },
            { "key": "F3", "holds": "yes", "cause": "new_path", "intent": "none", "why": "ask diff-file" },
            { "key": "F4", "holds": "yes", "cause": "before", "intent": "none", "why": "followup diff-file" }
        ] }),
    );
    agents.readings(
        "claude",
        &json!({ "findings": [
            { "key": "F1", "reading": "one" },
            { "key": "F2", "reading": "one" }
        ] }),
    );
    agents.harms(
        "claude",
        &json!({ "findings": [
            { "key": "F3", "harm": "limited", "because": "Limited." },
            { "key": "F4", "harm": "limited", "because": "Limited." }
        ] }),
    );

    let paths = Paths::new(agents.dir.path().join("data"));

    // 1. Ordinary/live review (eval_capture = None): unchanged secondary-only files
    // and withheld-only files MUST NOT be added to the live snapshot.
    let stock = agents
        .review(
            &repo_root,
            &ReviewRequest {
                base: Some("main"),
                id: Some("cr-live-snapshot-unchanged"),
                full: true,
                ..Default::default()
            },
        )
        .unwrap();
    let live_snap = snapshot::load_snapshot(&paths, &stock.id).unwrap();
    assert!(live_snap.files.contains_key("src/lib.rs"));
    assert!(live_snap.files.contains_key("src/same_file.rs"));
    assert!(!live_snap.files.contains_key("src/unchanged_fix_secondary.rs"));
    assert!(!live_snap.files.contains_key("src/unchanged_ask_secondary.rs"));
    assert!(!live_snap.files.contains_key("src/unchanged_followup_secondary.rs"));
    assert!(!live_snap.files.contains_key("src/withheld_only.rs"));

    // 2. Opt-in dev capture review: mutate an unchanged secondary file on disk
    // MID-REVIEW to prove augmentation reads exact review-start Git bytes, never live disk.
    let eval_dir = tempfile::tempdir().unwrap();
    let mutated_path = repo_root.join("src/unchanged_fix_secondary.rs");
    let mutate_mid_review = |stage: &str| {
        if stage == "Reviewing" {
            let _ = std::fs::write(&mutated_path, "LIVE_POST_EDIT_MUST_NOT_BE_ARCHIVED\n");
        }
    };
    let captured_report = agents
        .review(
            &repo_root,
            &ReviewRequest {
                base: Some("main"),
                id: Some("cr-dev-capture-secondary"),
                full: true,
                on_stage: Some(&mutate_mid_review),
                eval_capture: Some(EvalCaptureConfig {
                    eval_dir: eval_dir.path().to_path_buf(),
                    split: "dev".to_owned(),
                    case_id: "syn-secondary-001".to_owned(),
                    repeat: 1,
                }),
                ..Default::default()
            },
        )
        .unwrap();

    // Live findings, ranking, notes, and harm_stage remain byte-identical to stock.
    assert_eq!(stock.findings, captured_report.findings);
    assert_eq!(stock.notes, captured_report.notes);
    assert_eq!(stock.harm_stage, captured_report.harm_stage);

    let snap_path =
        agents.dir.path().join("data/change-reviews/cr-dev-capture-secondary.snapshot.json");
    assert_eq!(std::fs::metadata(&snap_path).unwrap().permissions().mode() & 0o777, 0o600);
    let dev_snap = snapshot::load_snapshot(&paths, &captured_report.id).unwrap();

    // Visible accepted pair sources preserved for ALL visible tiers (Fix, Ask, FollowUp)
    // using exact review-start bytes (not the mid-review live disk edit!).
    assert_eq!(dev_snap.files.get("src/unchanged_fix_secondary.rs").unwrap().content, fix_sec_orig);
    assert!(!dev_snap.files.get("src/unchanged_fix_secondary.rs").unwrap().truncated);
    assert_eq!(dev_snap.files.get("src/unchanged_ask_secondary.rs").unwrap().content, ask_sec_orig);
    assert_eq!(
        dev_snap.files.get("src/unchanged_followup_secondary.rs").unwrap().content,
        follow_sec_orig
    );
    assert!(dev_snap.files.contains_key("src/lib.rs"));
    assert!(dev_snap.files.contains_key("src/same_file.rs"));

    // Withheld-only path MUST NOT be archived into the snapshot.
    assert!(!dev_snap.files.contains_key("src/withheld_only.rs"));
}

#[test]
fn eval_pair_capture_snapshot_enforces_safeguards_failures_and_budgets() {
    use std::collections::BTreeMap;

    let repo = repository();
    let repo_root = std::fs::canonicalize(repo.path()).unwrap();

    // Seed clean-filtered, binary (NUL past 8 KiB), invalid UTF-8, symlink, executable,
    // normal unchanged, oversized (>512 KiB), and withheld-only files.
    std::fs::write(repo_root.join(".gitattributes"), "filtered.cfg filter=redact\n").unwrap();
    std::fs::write(repo_root.join(".gitignore"), ".env.local\n").unwrap();
    std::fs::write(repo_root.join("filtered.cfg"), "SECRET=raw-plaintext\n").unwrap();
    std::fs::write(repo_root.join(".env.local"), "PRIVATE_TOKEN=never-archive\n").unwrap();
    std::fs::write(repo_root.join("untracked_live.rs"), "LIVE_UNTRACKED_BYTES\n").unwrap();
    let mut late_nul = vec![b'a'; 9_000];
    late_nul.push(0);
    std::fs::write(repo_root.join("late_nul.txt"), &late_nul).unwrap();
    std::fs::write(repo_root.join("bad_utf8.txt"), [0x61, 0xff, 0xfe, 0x0a]).unwrap();
    std::fs::write(repo_root.join("unchanged_ok.rs"), "pub fn ok() -> usize { 7 }\n").unwrap();
    std::fs::write(repo_root.join("exec_helper.sh"), "#!/bin/sh\necho ok\n").unwrap();
    std::fs::set_permissions(
        repo_root.join("exec_helper.sh"),
        std::fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    std::fs::write(repo_root.join("shared_withheld_and_fix.rs"), "pub fn shared() {}\n").unwrap();
    std::fs::write(repo_root.join("withheld_only.rs"), "pub fn withheld_only() {}\n").unwrap();
    // Oversized text file (> MAX_FILE_BYTES = 512 KiB) with a multi-byte UTF-8 boundary.
    let mut oversized = "x".repeat(snapshot::MAX_FILE_BYTES - 1);
    oversized.push('é'); // 2-byte UTF-8 char straddling MAX_FILE_BYTES boundary
    oversized.push_str("tail\n");
    std::fs::write(repo_root.join("oversized.rs"), &oversized).unwrap();
    // Binary blob whose NUL byte lands right on the lookahead byte (MAX_FILE_BYTES + 1).
    let mut lookahead_nul = vec![b'a'; snapshot::MAX_FILE_BYTES];
    lookahead_nul.push(0);
    std::fs::write(repo_root.join("lookahead_nul.bin"), &lookahead_nul).unwrap();
    std::os::unix::fs::symlink("unchanged_ok.rs", repo_root.join("link_to_ok.rs")).unwrap();

    super::scope::tests::sh(
        &repo_root,
        "git add .gitattributes .gitignore filtered.cfg late_nul.txt bad_utf8.txt unchanged_ok.rs exec_helper.sh shared_withheld_and_fix.rs withheld_only.rs oversized.rs lookahead_nul.bin link_to_ok.rs && git commit -q -m 'safeguard fixtures'",
    );
    let git_out = |args: &[&str]| -> String {
        let out =
            std::process::Command::new("git").args(args).current_dir(&repo_root).output().unwrap();
        assert!(out.status.success());
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    };
    let hist_commit = git_out(&["rev-parse", "HEAD"]);
    let hist_tree = git_out(&["rev-parse", "HEAD^{tree}"]);
    let base_commit = git_out(&["rev-parse", "main"]);

    let make_side = |reviewer: usize, slot: usize, file: &str| CapturedPairSide {
        reviewer,
        agent: if reviewer == 0 { "Claude" } else { "Codex" }.to_owned(),
        slot,
        grounded: true,
        shown: true,
        severity: "major".to_owned(),
        focused: false,
        file: file.to_owned(),
        line: 1,
        title: "CANARY_SECRET_TITLE".to_owned(),
        failure_scenario: "CANARY_SECRET_SCENARIO".to_owned(),
    };
    let make_pair = |idx: usize, tier: &str, file_a: &str, file_b: &str| CapturedPair {
        slot_a: idx,
        slot_b: idx,
        lead_reviewer: 0,
        lead_agent: "Claude".to_owned(),
        pre_sort_id: format!("F{}", idx + 1),
        finding_id: format!("F{}", idx + 1),
        final_tier: tier.to_owned(),
        side_a: make_side(0, idx, file_a),
        side_b: make_side(1, idx, file_b),
    };
    let make_capture = |split: &str, pairs: Vec<CapturedPair>| EvalPairCapture {
        schema_version: eval_capture::PAIR_CAPTURE_SCHEMA_VERSION,
        case_id: "syn-safeguards".to_owned(),
        repeat: 1,
        split: split.to_owned(),
        report_id: "cr-safeguard-1".to_owned(),
        base: base_commit.clone(),
        head: hist_commit.clone(),
        reviewers: ["Claude".to_owned(), "Codex".to_owned()],
        pairing_mode: "model".to_owned(),
        reviewer_finding_counts: [pairs.len(), pairs.len()],
        accepted_pairs: pairs,
    };
    let make_snapshot = || snapshot::ReviewSnapshot {
        review_id: "cr-safeguard-1".to_owned(),
        worktree: repo_root.to_string_lossy().into_owned(),
        base: base_commit.clone(),
        head: hist_commit.clone(),
        diff_text: String::new(),
        diff_truncated: false,
        files: BTreeMap::from([(
            "src/lib.rs".to_owned(),
            snapshot::SnapshotFile { content: "changed\n".to_owned(), truncated: false },
        )]),
    };

    // 1. Fail closed on non-dev split, wrong schema, mismatched IDs/SHAs, bad tier,
    //    missing reviewedTree, arbitrary refs (HEAD/main), and non-tree OIDs (commit SHA).
    let valid_pairs = vec![make_pair(0, "fix", "src/lib.rs", "unchanged_ok.rs")];
    for bad_split in ["heldout", "legacy", "prod", ""] {
        let mut snap = make_snapshot();
        let err = snapshot::augment_snapshot_for_eval_capture(
            &repo_root,
            Some(&hist_tree),
            &make_capture(bad_split, valid_pairs.clone()),
            &mut snap,
        )
        .unwrap_err();
        assert!(!err.contains("CANARY_SECRET"), "{err}");
        assert!(!snap.files.contains_key("unchanged_ok.rs"));
    }
    {
        let mut cap = make_capture("dev", valid_pairs.clone());
        cap.schema_version = 99;
        let mut snap = make_snapshot();
        assert!(
            snapshot::augment_snapshot_for_eval_capture(
                &repo_root,
                Some(&hist_tree),
                &cap,
                &mut snap
            )
            .is_err()
        );
    }
    {
        let mut cap = make_capture("dev", valid_pairs.clone());
        cap.report_id = "cr-other".to_owned();
        let mut snap = make_snapshot();
        assert!(
            snapshot::augment_snapshot_for_eval_capture(
                &repo_root,
                Some(&hist_tree),
                &cap,
                &mut snap
            )
            .is_err()
        );
    }
    {
        let mut cap = make_capture("dev", valid_pairs.clone());
        cap.head = "deadbeef".to_owned();
        let mut snap = make_snapshot();
        assert!(
            snapshot::augment_snapshot_for_eval_capture(
                &repo_root,
                Some(&hist_tree),
                &cap,
                &mut snap
            )
            .is_err()
        );
    }
    {
        let cap =
            make_capture("dev", vec![make_pair(0, "bogus_tier", "src/lib.rs", "unchanged_ok.rs")]);
        let mut snap = make_snapshot();
        assert!(
            snapshot::augment_snapshot_for_eval_capture(
                &repo_root,
                Some(&hist_tree),
                &cap,
                &mut snap
            )
            .is_err()
        );
    }
    // Missing reviewedTree (None) MUST fail closed (no snapshot.head fallback!).
    {
        let cap = make_capture("dev", valid_pairs.clone());
        let mut snap = make_snapshot();
        let err = snapshot::augment_snapshot_for_eval_capture(&repo_root, None, &cap, &mut snap)
            .unwrap_err();
        assert!(err.contains("reviewedTree"), "{err}");
        assert!(!snap.files.contains_key("unchanged_ok.rs"));
    }
    // Arbitrary refs (HEAD, main, HEAD^{tree}), commit OIDs, and missing OIDs MUST fail closed!
    for bad_tree in [
        "",
        "HEAD",
        "main",
        "HEAD^{tree}",
        "--option",
        hist_commit.as_str(),
        "0000000000000000000000000000000000000000",
    ] {
        let cap = make_capture("dev", valid_pairs.clone());
        let mut snap = make_snapshot();
        assert!(
            snapshot::augment_snapshot_for_eval_capture(
                &repo_root,
                Some(bad_tree),
                &cap,
                &mut snap
            )
            .is_err(),
            "bad_tree={bad_tree:?}"
        );
        assert!(!snap.files.contains_key("unchanged_ok.rs"));
    }

    // 2. Conflicting live working-copy bytes AND conflicting working-copy .gitattributes
    //    (remove .gitattributes and overwrite unchanged_ok.rs on a newer commit AND in dirty
    //    working tree): augment_snapshot_for_eval_capture(Some(&hist_tree)) MUST still read
    //    exact hist_tree bytes and enforce hist_tree's .gitattributes!
    std::fs::remove_file(repo_root.join(".gitattributes")).unwrap();
    std::fs::write(repo_root.join("unchanged_ok.rs"), "LIVE_EDITED_NEWER_COMMIT\n").unwrap();
    super::scope::tests::sh(&repo_root, "git add -A && git commit -q -m 'live newer commit'");
    // Also add conflicting dirty working-copy .gitattributes marking unchanged_ok.rs as filtered:
    // because we strictly query --source <hist_tree>, live working-copy attributes must NOT interfere!
    std::fs::write(repo_root.join(".gitattributes"), "unchanged_ok.rs filter=redact\n").unwrap();
    std::fs::write(repo_root.join("unchanged_ok.rs"), "LIVE_DIRTY_WORKING_COPY\n").unwrap();

    let safeguard_pairs = vec![
        make_pair(0, "fix", "src/lib.rs", "unchanged_ok.rs"),
        make_pair(1, "fix", "src/lib.rs", "exec_helper.sh"),
        make_pair(2, "fix", "src/lib.rs", "filtered.cfg"),
        make_pair(3, "fix", "src/lib.rs", "late_nul.txt"),
        make_pair(4, "fix", "src/lib.rs", "bad_utf8.txt"),
        make_pair(5, "fix", "src/lib.rs", "link_to_ok.rs"),
        make_pair(6, "fix", "src/lib.rs", "src"),
        make_pair(7, "fix", "src/lib.rs", "untracked_live.rs"),
        make_pair(8, "fix", "src/lib.rs", ".env.local"),
        make_pair(9, "fix", "src/lib.rs", "../escape.rs"),
        make_pair(10, "fix", "src/lib.rs", "/etc/passwd"),
        make_pair(11, "fix", "src/lib.rs", ".git/config"),
        make_pair(12, "fix", "src/lib.rs", "sub/.GIT/HEAD"),
        make_pair(13, "fix", "src/lib.rs", "src\\backslash.rs"),
        make_pair(14, "fix", "src/lib.rs", "oversized.rs"),
        make_pair(15, "fix", "src/lib.rs", "lookahead_nul.bin"),
        make_pair(16, "withheld", "src/lib.rs", "withheld_only.rs"),
        make_pair(17, "withheld", "src/lib.rs", "shared_withheld_and_fix.rs"),
        make_pair(18, "ask", "src/lib.rs", "shared_withheld_and_fix.rs"),
    ];
    let cap = make_capture("dev", safeguard_pairs);
    let mut snap = make_snapshot();
    snapshot::augment_snapshot_for_eval_capture(&repo_root, Some(&hist_tree), &cap, &mut snap)
        .unwrap();

    // Valid regular/executable/shared files preserved with exact hist_tree bytes.
    assert_eq!(snap.files.get("unchanged_ok.rs").unwrap().content, "pub fn ok() -> usize { 7 }\n");
    assert!(!snap.files.get("unchanged_ok.rs").unwrap().truncated);
    assert_eq!(snap.files.get("exec_helper.sh").unwrap().content, "#!/bin/sh\necho ok\n");
    assert_eq!(
        snap.files.get("shared_withheld_and_fix.rs").unwrap().content,
        "pub fn shared() {}\n"
    );

    // Oversized file capped cleanly at UTF-8 boundary <= MAX_FILE_BYTES with truncated=true.
    let over = snap.files.get("oversized.rs").unwrap();
    assert!(over.truncated);
    assert_eq!(over.content.len(), snapshot::MAX_FILE_BYTES - 1);

    // All unsafe, clean-filtered, binary, symlink, directory, untracked, gitignored,
    // and withheld-only paths MUST NOT be present.
    for forbidden in [
        "filtered.cfg",
        "late_nul.txt",
        "lookahead_nul.bin",
        "bad_utf8.txt",
        "link_to_ok.rs",
        "src",
        "untracked_live.rs",
        ".env.local",
        "../escape.rs",
        "/etc/passwd",
        ".git/config",
        "sub/.GIT/HEAD",
        "src\\backslash.rs",
        "withheld_only.rs",
    ] {
        assert!(!snap.files.contains_key(forbidden), "forbidden path archived: {forbidden}");
    }

    // 3. Total byte budget (MAX_TOTAL_FILE_BYTES = 4 MiB) is never exceeded.
    let mut near_cap = make_snapshot();
    near_cap.files.insert(
        "filler.txt".to_owned(),
        snapshot::SnapshotFile {
            content: "a".repeat(snapshot::MAX_TOTAL_FILE_BYTES - 16),
            truncated: false,
        },
    );
    let budget_cap = make_capture(
        "dev",
        vec![
            make_pair(0, "fix", "src/lib.rs", "exec_helper.sh"),
            make_pair(1, "fix", "src/lib.rs", "unchanged_ok.rs"),
        ],
    );
    snapshot::augment_snapshot_for_eval_capture(
        &repo_root,
        Some(&hist_tree),
        &budget_cap,
        &mut near_cap,
    )
    .unwrap();
    let total_bytes: usize = near_cap.files.values().map(|f| f.content.len()).sum();
    assert!(total_bytes <= snapshot::MAX_TOTAL_FILE_BYTES, "total_bytes={total_bytes}");
    // exec_helper.sh (sorted before unchanged_ok.rs) hits remaining 8-byte cap -> truncated=true;
    // unchanged_ok.rs hits exhausted budget -> omitted.
    let exec_trunc = near_cap.files.get("exec_helper.sh").unwrap();
    assert!(exec_trunc.truncated);
    assert!(!near_cap.files.contains_key("unchanged_ok.rs"));

    // 4. Configured git executable is honored by augment_snapshot_for_eval_capture_with_git.
    let missing_git = repo_root.join("nonexistent-git-binary");
    let mut git_snap = make_snapshot();
    assert!(
        snapshot::augment_snapshot_for_eval_capture_with_git(
            &repo_root,
            &missing_git,
            Some(&hist_tree),
            &make_capture("dev", valid_pairs),
            &mut git_snap,
        )
        .is_err()
    );
    assert!(!git_snap.files.contains_key("unchanged_ok.rs"));

    // 5. Pre-existing snapshot entries (e.g. inserted earlier by finding augmentation from HEAD)
    //    for visible paired paths MUST still pass reviewedTree filter and regular-blob checks:
    //    clean-filtered, symlinked, and deleted/missing entries are scrubbed while valid entries stay.
    let mut pre_snap = make_snapshot();
    pre_snap.files.insert(
        "filtered.cfg".to_owned(),
        snapshot::SnapshotFile { content: "SECRET=from-head\n".to_owned(), truncated: false },
    );
    pre_snap.files.insert(
        "link_to_ok.rs".to_owned(),
        snapshot::SnapshotFile { content: "unchanged_ok.rs".to_owned(), truncated: false },
    );
    pre_snap.files.insert(
        "deleted_in_reviewed_tree.rs".to_owned(),
        snapshot::SnapshotFile { content: "stale HEAD bytes\n".to_owned(), truncated: false },
    );
    let pre_cap = make_capture(
        "dev",
        vec![
            make_pair(0, "fix", "src/lib.rs", "filtered.cfg"),
            make_pair(1, "fix", "src/lib.rs", "link_to_ok.rs"),
            make_pair(2, "fix", "src/lib.rs", "deleted_in_reviewed_tree.rs"),
            make_pair(3, "fix", "src/lib.rs", "unchanged_ok.rs"),
        ],
    );
    snapshot::augment_snapshot_for_eval_capture(
        &repo_root,
        Some(&hist_tree),
        &pre_cap,
        &mut pre_snap,
    )
    .unwrap();
    assert!(pre_snap.files.contains_key("src/lib.rs"));
    assert_eq!(
        pre_snap.files.get("unchanged_ok.rs").unwrap().content,
        "pub fn ok() -> usize { 7 }\n"
    );
    assert!(!pre_snap.files.contains_key("filtered.cfg"));
    assert!(!pre_snap.files.contains_key("link_to_ok.rs"));
    assert!(!pre_snap.files.contains_key("deleted_in_reviewed_tree.rs"));
}

#[test]
fn local_omlx_hybrid_routes_check_and_harm_sequentially_and_keeps_paid_stages_intact() {
    use crate::config::{ChangeReviewBackend, ChangeReviewLocalOmlxConfig};
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
    use std::sync::{Arc, Mutex};

    let repo = repository();
    let mut agents = Agents::new();

    // 10 findings (> CHECK_BATCH = 8) so Stage::Check spans 2 batches and proves
    // sequential execution (concurrency = 1).
    let claude_findings: Vec<Value> = (0..10)
        .map(|i| finding(&format!("Defect {i}"), 20, "wrong_result", "normal_use"))
        .collect();
    let codex_findings = vec![finding("Defect 0", 20, "wrong_result", "normal_use")];

    agents.install(
        "claude",
        &json!({ "summary": "Claude reviewed.", "findings": claude_findings }),
        &json!({ "pairs": [{ "a": "A1", "b": "B1" }] }),
        0,
    );
    agents.install(
        "codex",
        &json!({ "summary": "Codex reviewed.", "findings": codex_findings }),
        &json!({ "pairs": [] }),
        0,
    );
    // Paid check/harm replies intentionally distinct so we can prove whether paid or local ran.
    agents.checks(
        "claude",
        &json!({
            "findings": (1..=10).map(|i| json!({
                "key": format!("F{i}"), "holds": "yes", "cause": "change", "intent": "none",
                "quote": "", "source": "", "hand_off": "fix", "why": "PAID_CHECK_SENTINEL"
            })).collect::<Vec<_>>()
        }),
    );
    agents.readings(
        "claude",
        &json!({
            "findings": (1..=10).map(|i| json!({
                "key": format!("F{i}"), "reading": "one", "quote": "", "source": "",
                "other_reading": "", "why": "PAID_READING_SENTINEL"
            })).collect::<Vec<_>>()
        }),
    );
    agents.harms(
        "claude",
        &json!({
            "findings": [{
                "key": "F2", "harm": "limited", "reach": "unusual",
                "because": "PAID_HARM_SENTINEL"
            }]
        }),
    );
    agents.focused("codex", &json!({ "filters": [], "outputs": [], "findings": [] }));

    // Fake local oMLX server that serves /v1/models/status and /v1/chat/completions,
    // tracks concurrent requests, exercises a Stage::Check tool turn + post-tool user
    // synthesis turn, and serves Stage::Harm directly with reasoning_effort="off".
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let in_flight = Arc::new(AtomicUsize::new(0));
    let max_in_flight = Arc::new(AtomicUsize::new(0));
    let request_log: Arc<Mutex<Vec<(String, Value)>>> = Arc::new(Mutex::new(Vec::new()));
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let in_flight_bg = in_flight.clone();
    let max_in_flight_bg = max_in_flight.clone();
    let log_bg = request_log.clone();
    let stop_bg = stop.clone();

    let server_handle = std::thread::spawn(move || {
        let _ = listener.set_nonblocking(true);
        while !stop_bg.load(AtomicOrdering::Relaxed) {
            let Ok((mut stream, _)) = listener.accept() else {
                std::thread::sleep(Duration::from_millis(5));
                continue;
            };
            let current = in_flight_bg.fetch_add(1, AtomicOrdering::SeqCst) + 1;
            max_in_flight_bg.fetch_max(current, AtomicOrdering::SeqCst);

            let _ = stream.set_nonblocking(false);
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            let mut buf = Vec::new();
            let mut chunk = [0u8; 4096];
            let mut header_end = None;
            let mut content_length = 0usize;
            while let Ok(n) = stream.read(&mut chunk) {
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&chunk[..n]);
                if header_end.is_none()
                    && let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
                {
                    header_end = Some(pos + 4);
                    let headers = String::from_utf8_lossy(&buf[..pos]);
                    for line in headers.lines() {
                        if let Some((k, v)) = line.split_once(':')
                            && k.trim().eq_ignore_ascii_case("content-length")
                        {
                            content_length = v.trim().parse().unwrap_or(0);
                        }
                    }
                }
                if let Some(end) = header_end
                    && buf.len() >= end + content_length
                {
                    break;
                }
            }
            let head_str = String::from_utf8_lossy(&buf[..header_end.unwrap_or(buf.len())]);
            let first_line = head_str.lines().next().unwrap_or("").to_owned();
            let req_body = header_end
                .and_then(|end| serde_json::from_slice::<Value>(&buf[end..]).ok())
                .unwrap_or(Value::Null);
            log_bg.lock().unwrap().push((first_line.clone(), req_body.clone()));

            let resp_body = if first_line.starts_with("GET /v1/models/status") {
                json!({
                    "models": [{ "id": "Qwen4-35B-A3B-8bit", "status": "loaded" }]
                })
                .to_string()
            } else if req_body.get("tools").is_some() {
                // Stage::Check tool turn: request one tool call on turn 1, then stop on turn 2.
                let msgs = req_body["messages"].as_array().unwrap();
                if msgs.len() == 1 {
                    json!({
                        "choices": [{
                            "message": {
                                "role": "assistant",
                                "content": null,
                                "tool_calls": [{
                                    "id": "call_read_1",
                                    "type": "function",
                                    "function": {
                                        "name": "read_file",
                                        "arguments": "{\"path\":\"base/src/lib.rs\",\"start_line\":19,\"end_line\":21}"
                                    }
                                }]
                            }
                        }]
                    })
                    .to_string()
                } else {
                    json!({
                        "choices": [{
                            "message": {
                                "role": "assistant",
                                "content": "Finished inspecting base and head."
                            }
                        }]
                    })
                    .to_string()
                }
            } else if req_body["response_format"]["json_schema"]["name"] == "change_review_check" {
                let keys =
                    req_body["response_format"]["json_schema"]["schema"]["properties"]["findings"]
                        ["items"]["properties"]["key"]["enum"]
                        .as_array()
                        .unwrap();
                let entries: Vec<Value> = keys
                    .iter()
                    .map(|k| {
                        let key = k.as_str().unwrap();
                        let cause = if key == "F2" { "new_path" } else { "change" };
                        let hand_off = if key == "F2" { "ask" } else { "fix" };
                        json!({
                            "key": key,
                            "holds": "yes",
                            "cause": cause,
                            "intent": "none",
                            "quote": "",
                            "source": "",
                            "hand_off": hand_off,
                            "why": "LOCAL_OMLX_CHECK_SENTINEL"
                        })
                    })
                    .collect();
                json!({
                    "choices": [{
                        "message": {
                            "role": "assistant",
                            "content": json!({ "findings": entries }).to_string()
                        }
                    }]
                })
                .to_string()
            } else {
                // Stage::Harm direct call.
                let keys =
                    req_body["response_format"]["json_schema"]["schema"]["properties"]["findings"]
                        ["items"]["properties"]["key"]["enum"]
                        .as_array()
                        .unwrap();
                let entries: Vec<Value> = keys
                    .iter()
                    .map(|k| {
                        json!({
                            "key": k.as_str().unwrap(),
                            "harm": "serious",
                            "reach": "ordinary",
                            "because": "LOCAL_OMLX_HARM_SENTINEL"
                        })
                    })
                    .collect();
                json!({
                    "choices": [{
                        "message": {
                            "role": "assistant",
                            "content": json!({ "findings": entries }).to_string()
                        }
                    }]
                })
                .to_string()
            };

            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                resp_body.len(),
                resp_body
            );
            let _ = stream.write_all(resp.as_bytes());
            let _ = stream.flush();
            in_flight_bg.fetch_sub(1, AtomicOrdering::SeqCst);
        }
    });

    let endpoint = format!("http://{addr}");
    agents.config.set_change_review_backend(ChangeReviewBackend::LocalOmlx);
    agents.config.change_review_local_omlx = ChangeReviewLocalOmlxConfig {
        endpoint: Some(endpoint.clone()),
        model: Some("Qwen4-35B-A3B-8bit".into()),
    }
    .normalized();

    let report = agents
        .review(repo.path(), &ReviewRequest { request: Some("Keep line 20"), ..Default::default() })
        .unwrap();

    // Paid Discovery, Focused pass, Stage::Pair, and Stage::Reading all ran on paid agents.
    assert!(!agents.read("claude.prompt").is_empty(), "Discovery Claude must run");
    assert!(!agents.read("codex.prompt").is_empty(), "Discovery Codex must run");
    assert!(!agents.read("codex.focused-prompt").is_empty(), "Focused pass must run on Codex");
    assert!(!agents.read("claude.pairing-prompt").is_empty(), "Stage::Pair must stay paid");
    assert!(!agents.read("claude.reading-prompt").is_empty(), "Stage::Reading must stay paid");
    // Stage::Check did NOT hit paid Claude!
    assert!(agents.read("claude.check-prompt").is_empty(), "Stage::Check must run on local oMLX");

    // Local oMLX executed Stage::Check (2 batches sequentially) and Stage::Harm.
    assert_eq!(max_in_flight.load(AtomicOrdering::SeqCst), 1, "local stages must run sequentially");
    assert_eq!(report.checker.as_deref(), Some("oMLX (Qwen4-35B-A3B-8bit)"));
    let stages = report.stages.as_ref().expect("stages provenance must be recorded");
    let check_stage = stages.check.as_ref().expect("check stage provenance");
    assert_eq!(check_stage.backend, "local_omlx");
    assert_eq!(check_stage.provider, "oMLX");
    assert_eq!(check_stage.model.as_deref(), Some("Qwen4-35B-A3B-8bit"));
    assert_eq!(check_stage.effort.as_deref(), Some("low"));
    assert_eq!(check_stage.endpoint.as_deref(), Some(endpoint.as_str()));
    assert_eq!(check_stage.fallback_reason, None);

    let harm_stage = stages.harm.as_ref().expect("harm stage provenance");
    assert_eq!(harm_stage.backend, "local_omlx");
    assert_eq!(harm_stage.provider, "oMLX");
    assert_eq!(harm_stage.model.as_deref(), Some("Qwen4-35B-A3B-8bit"));
    assert_eq!(harm_stage.effort.as_deref(), Some("off"));

    // Findings carry local check and local harm answers (not paid sentinels).
    assert!(
        report
            .findings
            .iter()
            .any(|f| { f.check.as_ref().is_some_and(|c| c.why == "LOCAL_OMLX_CHECK_SENTINEL") })
    );
    let ask_finding = report.in_tier(Tier::Ask).next().expect("F2 new_path goes to Ask");
    assert_eq!(ask_finding.check.as_ref().unwrap().harm, Harm::Serious);
    assert_eq!(ask_finding.check.as_ref().unwrap().harm_why, "LOCAL_OMLX_HARM_SENTINEL");

    // Inspect local HTTP traffic: preflight + 2 check batches (tool, stop, synth) + 1 harm call.
    let local_calls_before_paid = {
        let log = request_log.lock().unwrap();
        assert!(log[0].0.starts_with("GET /v1/models/status"));
        let harm_calls: Vec<&Value> = log
            .iter()
            .filter(|(_, body)| {
                body["response_format"]["json_schema"]["name"] == "change_review_harm"
            })
            .map(|(_, body)| body)
            .collect();
        assert_eq!(harm_calls.len(), 1);
        assert_eq!(harm_calls[0]["reasoning_effort"], "off");
        assert_eq!(harm_calls[0]["thinking_budget"], 0);
        assert_eq!(harm_calls[0]["temperature"], 0.0);
        assert!(harm_calls[0].get("tools").is_none());
        log.len()
    };

    // Switching back to Paid restores exact paid pipeline with zero local oMLX calls.
    agents.config.set_change_review_backend(ChangeReviewBackend::Paid);
    let paid_report = agents
        .review(repo.path(), &ReviewRequest { request: Some("Keep line 20"), ..Default::default() })
        .unwrap();
    assert_eq!(
        request_log.lock().unwrap().len(),
        local_calls_before_paid,
        "switching back to Paid must make zero oMLX requests"
    );
    assert!(!agents.read("claude.check-prompt").is_empty(), "Paid Stage::Check must run");
    assert_eq!(paid_report.checker.as_deref(), Some("Claude"));
    let paid_stages = paid_report.stages.as_ref().unwrap();
    assert_eq!(paid_stages.check.as_ref().unwrap().backend, "paid");
    assert_eq!(paid_stages.check.as_ref().unwrap().fallback_reason, None);
    assert!(paid_report.notes.iter().all(|n| !n.contains("oMLX")));

    stop.store(true, AtomicOrdering::Relaxed);
    let _ = server_handle.join();
}

#[test]
fn local_omlx_preflight_unavailable_or_missing_model_falls_back_cleanly_to_paid() {
    use crate::config::{ChangeReviewBackend, ChangeReviewLocalOmlxConfig};
    use std::io::{Read, Write};
    use std::net::TcpListener;

    let repo = repository();
    let mut agents = Agents::new();
    agents.install(
        "claude",
        &json!({ "summary": "Claude reviewed.", "findings": [finding("Bug A", 20, "wrong_result", "normal_use")] }),
        &json!({ "pairs": [] }),
        0,
    );
    agents.checks(
        "claude",
        &json!({
            "findings": [{
                "key": "F1", "holds": "yes", "cause": "new_path", "intent": "none",
                "quote": "", "source": "", "hand_off": "ask", "why": "Checked by paid fallback."
            }]
        }),
    );
    agents.harms(
        "claude",
        &json!({
            "findings": [{
                "key": "F1", "harm": "serious", "reach": "ordinary",
                "because": "Paid fallback harm."
            }]
        }),
    );

    // Case 1: Port closed (oMLX unreachable).
    let closed_port = {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    };
    agents.config.set_change_review_backend(ChangeReviewBackend::LocalOmlx);
    agents.config.change_review_local_omlx = ChangeReviewLocalOmlxConfig {
        endpoint: Some(format!("http://127.0.0.1:{closed_port}")),
        model: Some("Qwen4-35B-A3B-8bit".into()),
    }
    .normalized();

    let report = agents.review(repo.path(), &ReviewRequest::default()).unwrap();
    // Findings were NOT dropped: paid fallback checked and ordered them.
    assert_eq!(report.in_tier(Tier::Ask).count(), 1);
    assert_eq!(report.checker.as_deref(), Some("Claude"));
    assert!(
        report.notes.iter().any(|n| n.contains("Local oMLX") && n.contains("fell back to paid")),
        "expected visible fallback note: {:?}",
        report.notes
    );
    let stages = report.stages.as_ref().unwrap();
    assert_eq!(stages.check.as_ref().unwrap().backend, "paid");
    assert!(stages.check.as_ref().unwrap().fallback_reason.is_some());
    assert_eq!(stages.harm.as_ref().unwrap().backend, "paid");
    assert!(stages.harm.as_ref().unwrap().fallback_reason.is_some());

    // Case 2: Server reachable, but configured model is missing from /v1/models/status.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = std::thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            let mut buf = [0u8; 2048];
            let _ = stream.read(&mut buf);
            let body = r#"{"models":[{"id":"other-model","status":"loaded"}]}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(resp.as_bytes());
        }
    });
    agents.config.change_review_local_omlx = ChangeReviewLocalOmlxConfig {
        endpoint: Some(format!("http://{addr}")),
        model: Some("Qwen4-35B-A3B-8bit".into()),
    }
    .normalized();

    let missing_model_report = agents.review(repo.path(), &ReviewRequest::default()).unwrap();
    let _ = handle.join();
    assert_eq!(missing_model_report.in_tier(Tier::Ask).count(), 1);
    assert!(
        missing_model_report
            .notes
            .iter()
            .any(|n| n.contains("Qwen4-35B-A3B-8bit") && n.contains("fell back to paid")),
        "expected missing-model fallback note: {:?}",
        missing_model_report.notes
    );
    assert!(
        missing_model_report
            .stages
            .as_ref()
            .unwrap()
            .check
            .as_ref()
            .unwrap()
            .fallback_reason
            .is_some()
    );
}

#[test]
fn local_omlx_rereview_routes_standing_checks_locally_and_uses_keychain_api_key() {
    use crate::config::{ChangeReviewBackend, ChangeReviewLocalOmlxConfig};
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
    use std::sync::{Arc, Mutex as StdMutex};

    let repo = repository();
    let mut agents = Agents::new();
    // Round 1 (paid): produces one open Fix finding on src/lib.rs line 20.
    agents.install(
        "claude",
        &json!({ "summary": "R1.", "findings": [finding("Broken line 20", 20, "wrong_result", "normal_use")] }),
        &json!({ "pairs": [] }),
        0,
    );
    agents.install(
        "codex",
        &json!({ "summary": "R1 codex.", "findings": [] }),
        &json!({ "pairs": [] }),
        0,
    );
    agents.checks(
        "claude",
        &json!({
            "findings": [{
                "key": "F1", "holds": "yes", "cause": "change", "intent": "none",
                "quote": "", "source": "", "hand_off": "fix", "why": "Confirmed."
            }]
        }),
    );
    agents.readings(
        "claude",
        &json!({
            "findings": [{
                "key": "F1", "reading": "one", "quote": "", "source": "", "other_reading": "", "why": "Clear."
            }]
        }),
    );
    let r1 = agents.review_again(repo.path(), &ReviewRequest::default()).unwrap();
    assert_eq!(r1.in_tier(Tier::Fix).count(), 1);

    // Edit src/lib.rs to fix line 20, then run round 2 with LocalOmlx and NO new reviewer findings.
    let lib_path = repo.path().join("src/lib.rs");
    let before = std::fs::read_to_string(&lib_path).unwrap();
    std::fs::write(&lib_path, before.replace("line twenty\n", "line 20 fixed\n")).unwrap();
    agents.install(
        "claude",
        &json!({ "summary": "R2 clean.", "findings": [] }),
        &json!({ "pairs": [] }),
        0,
    );

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    listener.set_nonblocking(true).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = stop.clone();
    let auth_headers = Arc::new(StdMutex::new(Vec::<String>::new()));
    let auth_bg = auth_headers.clone();

    let handle = std::thread::spawn(move || {
        while !stop_bg.load(AtomicOrdering::Relaxed) {
            let Ok((mut stream, _)) = listener.accept() else {
                std::thread::sleep(Duration::from_millis(5));
                continue;
            };
            let _ = stream.set_nonblocking(false);
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            let mut buf = Vec::new();
            let mut chunk = [0u8; 4096];
            let mut header_end = None;
            let mut content_length = 0usize;
            while let Ok(n) = stream.read(&mut chunk) {
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&chunk[..n]);
                if header_end.is_none()
                    && let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
                {
                    header_end = Some(pos + 4);
                    let headers = String::from_utf8_lossy(&buf[..pos]);
                    for line in headers.lines() {
                        if let Some((k, v)) = line.split_once(':') {
                            if k.trim().eq_ignore_ascii_case("content-length") {
                                content_length = v.trim().parse().unwrap_or(0);
                            } else if k.trim().eq_ignore_ascii_case("authorization") {
                                auth_bg.lock().unwrap().push(v.trim().to_owned());
                            }
                        }
                    }
                }
                if let Some(end) = header_end
                    && buf.len() >= end + content_length
                {
                    break;
                }
            }
            let head_str = String::from_utf8_lossy(&buf[..header_end.unwrap_or(buf.len())]);
            let first_line = head_str.lines().next().unwrap_or("");
            let req_body: Value = header_end
                .and_then(|end| serde_json::from_slice(&buf[end..]).ok())
                .unwrap_or(Value::Null);

            let resp_body = if first_line.starts_with("GET /v1/models/status") {
                json!({ "models": [{ "id": "Qwen4-35B-A3B-8bit", "status": "loaded" }] })
                    .to_string()
            } else if req_body.get("tools").is_some() {
                json!({
                    "choices": [{ "message": { "role": "assistant", "content": "Checked head." } }]
                })
                .to_string()
            } else {
                // Standing synthesis turn (with head/ prefix in source to verify normalization).
                assert_eq!(
                    req_body["response_format"]["json_schema"]["name"],
                    "change_review_standing"
                );
                json!({
                    "choices": [{
                        "message": {
                            "role": "assistant",
                            "content": json!({
                                "findings": [{
                                    "key": "F1",
                                    "standing": "resolved",
                                    "quote": "line 20 fixed",
                                    "source": "head/src/lib.rs:20",
                                    "why": "Line 20 is now fixed."
                                }]
                            }).to_string()
                        }
                    }]
                })
                .to_string()
            };
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                resp_body.len(),
                resp_body
            );
            let _ = stream.write_all(resp.as_bytes());
            let _ = stream.flush();
        }
    });

    agents.config.set_change_review_backend(ChangeReviewBackend::LocalOmlx);
    agents.config.change_review_local_omlx = ChangeReviewLocalOmlxConfig {
        endpoint: Some(format!("http://{addr}")),
        model: Some("Qwen4-35B-A3B-8bit".into()),
    }
    .normalized();

    let r2 = agents
        .review_with_single_secret(
            repo.path(),
            &ReviewRequest::default(),
            "OMLX_API_KEY",
            "kc-secret-token-42",
        )
        .unwrap();
    stop.store(true, AtomicOrdering::Relaxed);
    let _ = handle.join();

    // Paid standing check must NOT have run!
    assert!(
        agents.read("claude.standing-prompt").is_empty(),
        "standing check must run on local oMLX, not paid Claude"
    );
    // Keychain secret was sent via Authorization header.
    let headers = auth_headers.lock().unwrap();
    assert!(headers.len() >= 2 && headers.iter().all(|h| h == "Bearer kc-secret-token-42"));
    // Earlier finding was resolved via local oMLX standing check, and provenance is recorded.
    assert_eq!(r2.round.as_ref().unwrap().resolved, 1);
    assert_eq!(r2.checker.as_deref(), Some("oMLX (Qwen4-35B-A3B-8bit)"));
    let standing_stage = r2
        .stages
        .as_ref()
        .and_then(|s| s.standing.as_ref())
        .expect("standing stage provenance must be recorded");
    assert_eq!(standing_stage.backend, "local_omlx");
    assert_eq!(standing_stage.provider, "oMLX");
    assert_eq!(standing_stage.fallback_reason, None);
    assert!(
        page::stages_text(&r2)
            .unwrap()
            .contains("Standing: oMLX (Qwen4-35B-A3B-8bit) [local oMLX]")
    );
}

#[test]
fn local_omlx_partial_batch_failure_retries_only_failed_batches_on_paid_for_check_and_harm() {
    use crate::config::{ChangeReviewBackend, ChangeReviewLocalOmlxConfig};
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering as AtomicOrdering};

    let repo = repository();
    let mut agents = Agents::new();
    // 10 corroborated findings -> 2 batches of 8 + 2 in both Stage::Check and Stage::Harm.
    let findings: Vec<Value> = (1..=10)
        .map(|i| finding(&format!("Issue {i}"), 20, "wrong_result", "normal_use"))
        .collect();
    let pairs: Vec<Value> =
        (1..=10).map(|i| json!({ "a": format!("A{i}"), "b": format!("B{i}") })).collect();
    agents.install(
        "claude",
        &json!({ "summary": "Ten findings.", "findings": findings }),
        &json!({ "pairs": pairs }),
        0,
    );
    agents.install(
        "codex",
        &json!({ "summary": "Ten findings.", "findings": findings }),
        &json!({ "pairs": pairs }),
        0,
    );
    // Paid fallback answers for batch 2 (F9 and F10).
    agents.checks(
        "claude",
        &json!({
            "findings": [
                {"key": "F9", "holds": "yes", "cause": "new_path", "intent": "none", "quote": "", "source": "", "hand_off": "ask", "why": "PAID_PARTIAL_CHECK_F9"},
                {"key": "F10", "holds": "yes", "cause": "new_path", "intent": "none", "quote": "", "source": "", "hand_off": "ask", "why": "PAID_PARTIAL_CHECK_F10"}
            ]
        }),
    );
    agents.harms(
        "claude",
        &json!({
            "findings": [
                {"key": "F9", "harm": "serious", "reach": "ordinary", "because": "PAID_PARTIAL_HARM_F9"},
                {"key": "F10", "harm": "limited", "reach": "ordinary", "because": "PAID_PARTIAL_HARM_F10"}
            ]
        }),
    );

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    listener.set_nonblocking(true).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = stop.clone();
    let check_batch_num = Arc::new(AtomicUsize::new(0));
    let harm_batch_num = Arc::new(AtomicUsize::new(0));
    let cb_bg = check_batch_num.clone();
    let hb_bg = harm_batch_num.clone();

    let handle = std::thread::spawn(move || {
        while !stop_bg.load(AtomicOrdering::Relaxed) {
            let Ok((mut stream, _)) = listener.accept() else {
                std::thread::sleep(Duration::from_millis(5));
                continue;
            };
            let _ = stream.set_nonblocking(false);
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            let mut buf = Vec::new();
            let mut chunk = [0u8; 4096];
            let mut header_end = None;
            let mut content_length = 0usize;
            while let Ok(n) = stream.read(&mut chunk) {
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&chunk[..n]);
                if header_end.is_none()
                    && let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
                {
                    header_end = Some(pos + 4);
                    let headers = String::from_utf8_lossy(&buf[..pos]);
                    for line in headers.lines() {
                        if let Some((k, v)) = line.split_once(':')
                            && k.trim().eq_ignore_ascii_case("content-length")
                        {
                            content_length = v.trim().parse().unwrap_or(0);
                        }
                    }
                }
                if let Some(end) = header_end
                    && buf.len() >= end + content_length
                {
                    break;
                }
            }
            let head_str = String::from_utf8_lossy(&buf[..header_end.unwrap_or(buf.len())]);
            let first_line = head_str.lines().next().unwrap_or("");
            let req_body: Value = header_end
                .and_then(|end| serde_json::from_slice(&buf[end..]).ok())
                .unwrap_or(Value::Null);

            let (status, resp_body) = if first_line.starts_with("GET /v1/models/status") {
                (
                    "200 OK",
                    json!({ "models": [{ "id": "Qwen4-35B-A3B-8bit", "status": "loaded" }] })
                        .to_string(),
                )
            } else if req_body.get("tools").is_some() {
                let n = cb_bg.fetch_add(1, AtomicOrdering::SeqCst);
                if n == 1 {
                    // Fail batch 2 of Stage::Check!
                    ("500 Internal Server Error", r#"{"error":"OOM on batch 2"}"#.to_owned())
                } else {
                    (
                        "200 OK",
                        json!({
                            "choices": [{ "message": { "role": "assistant", "content": "Ready." } }]
                        })
                        .to_string(),
                    )
                }
            } else if req_body["response_format"]["json_schema"]["name"] == "change_review_check" {
                let keys =
                    req_body["response_format"]["json_schema"]["schema"]["properties"]["findings"]
                        ["items"]["properties"]["key"]["enum"]
                        .as_array()
                        .unwrap();
                let entries: Vec<Value> = keys
                    .iter()
                    .map(|k| {
                        json!({
                            "key": k.as_str().unwrap(),
                            "holds": "yes",
                            "cause": "new_path",
                            "intent": "none",
                            "quote": "",
                            "source": "",
                            "hand_off": "ask",
                            "why": "LOCAL_CHECK_BATCH1"
                        })
                    })
                    .collect();
                (
                    "200 OK",
                    json!({
                        "choices": [{ "message": { "role": "assistant", "content": json!({ "findings": entries }).to_string() } }]
                    })
                    .to_string(),
                )
            } else {
                // Stage::Harm: succeed on batch 1, fail on batch 2!
                let n = hb_bg.fetch_add(1, AtomicOrdering::SeqCst);
                if n == 1 {
                    ("500 Internal Server Error", r#"{"error":"OOM on harm batch 2"}"#.to_owned())
                } else {
                    let keys = req_body["response_format"]["json_schema"]["schema"]["properties"]
                        ["findings"]["items"]["properties"]["key"]["enum"]
                        .as_array()
                        .unwrap();
                    let entries: Vec<Value> = keys
                        .iter()
                        .map(|k| {
                            json!({
                                "key": k.as_str().unwrap(),
                                "harm": "limited",
                                "reach": "ordinary",
                                "because": "LOCAL_HARM_BATCH1"
                            })
                        })
                        .collect();
                    (
                        "200 OK",
                        json!({
                            "choices": [{ "message": { "role": "assistant", "content": json!({ "findings": entries }).to_string() } }]
                        })
                        .to_string(),
                    )
                }
            };

            let resp = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                resp_body.len(),
                resp_body
            );
            let _ = stream.write_all(resp.as_bytes());
            let _ = stream.flush();
        }
    });

    agents.config.set_change_review_backend(ChangeReviewBackend::LocalOmlx);
    agents.config.change_review_local_omlx = ChangeReviewLocalOmlxConfig {
        endpoint: Some(format!("http://{addr}")),
        model: Some("Qwen4-35B-A3B-8bit".into()),
    }
    .normalized();

    let report = agents.review(repo.path(), &ReviewRequest::default()).unwrap();
    stop.store(true, AtomicOrdering::Relaxed);
    let _ = handle.join();

    // All 10 findings were checked and moved to Ask (8 locally + 2 via paid retry).
    assert_eq!(report.in_tier(Tier::Ask).count(), 10);
    // F6: mixed local + paid retry answers attribute both providers in report.checker.
    assert_eq!(report.checker.as_deref(), Some("oMLX (Qwen4-35B-A3B-8bit) + Claude"));
    assert!(
        report
            .findings
            .iter()
            .any(|f| f.check.as_ref().is_some_and(|c| c.why == "LOCAL_CHECK_BATCH1"))
    );
    assert!(
        report
            .findings
            .iter()
            .any(|f| f.check.as_ref().is_some_and(|c| c.why == "PAID_PARTIAL_CHECK_F9"))
    );
    assert!(
        report
            .findings
            .iter()
            .any(|f| f.check.as_ref().is_some_and(|c| c.harm_why == "PAID_PARTIAL_HARM_F9"))
    );
    assert!(
        report
            .notes
            .iter()
            .any(|n| n.contains("1 of 2 Stage::Check batch(es)") && n.contains("retried")),
        "expected partial Check fallback note: {:?}",
        report.notes
    );
    assert!(
        report
            .notes
            .iter()
            .any(|n| n.contains("1 of 2 Stage::Harm batch(es)") && n.contains("retried")),
        "expected partial Harm fallback note: {:?}",
        report.notes
    );
    let stages = report.stages.as_ref().unwrap();
    assert!(stages.check.as_ref().unwrap().fallback_reason.is_some());
    assert!(stages.harm.as_ref().unwrap().fallback_reason.is_some());
    assert!(page::stages_text(&report).unwrap().contains("[local oMLX + paid fallback]"));
}

#[test]
fn local_omlx_migrates_legacy_config_api_key_into_secret_store_and_scrubs_config() {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};

    let repo = repository();
    let mut agents = Agents::new();
    let claude = review(json!([finding("Number lost", 20, "wrong_result", "normal_use")]));
    agents.install("claude", &claude, &json!({ "pairs": [{ "a": "A1", "b": "B1" }] }), 0);
    agents.install("codex", &claude, &NO_PAIRS(), 0);

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    listener.set_nonblocking(true).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = stop.clone();
    let auth_headers = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let auth_bg = auth_headers.clone();

    let handle = std::thread::spawn(move || {
        while !stop_bg.load(AtomicOrdering::Relaxed) {
            let Ok((mut stream, _)) = listener.accept() else {
                std::thread::sleep(Duration::from_millis(5));
                continue;
            };
            let _ = stream.set_nonblocking(false);
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            let mut buf = Vec::new();
            let mut chunk = [0u8; 4096];
            let mut header_end = None;
            let mut content_length = 0usize;
            while let Ok(n) = stream.read(&mut chunk) {
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&chunk[..n]);
                if header_end.is_none()
                    && let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
                {
                    header_end = Some(pos + 4);
                    let headers = String::from_utf8_lossy(&buf[..pos]);
                    for line in headers.lines() {
                        if let Some((k, v)) = line.split_once(':') {
                            if k.trim().eq_ignore_ascii_case("content-length") {
                                content_length = v.trim().parse().unwrap_or(0);
                            } else if k.trim().eq_ignore_ascii_case("authorization") {
                                auth_bg.lock().unwrap().push(v.trim().to_owned());
                            }
                        }
                    }
                }
                if let Some(end) = header_end
                    && buf.len() >= end + content_length
                {
                    break;
                }
            }
            let head_str = String::from_utf8_lossy(&buf[..header_end.unwrap_or(buf.len())]);
            let first_line = head_str.lines().next().unwrap_or("");
            let req_body: Value = header_end
                .and_then(|end| serde_json::from_slice(&buf[end..]).ok())
                .unwrap_or(Value::Null);

            let resp_body = if first_line.starts_with("GET /v1/models/status") {
                json!({ "models": [{ "id": "Qwen4-35B-A3B-8bit", "status": "loaded" }] })
                    .to_string()
            } else if req_body.get("tools").is_some() {
                json!({ "choices": [{ "message": { "role": "assistant", "content": "Ready." } }] })
                    .to_string()
            } else if req_body["response_format"]["json_schema"]["name"] == "change_review_check" {
                json!({
                    "choices": [{
                        "message": {
                            "role": "assistant",
                            "content": json!({
                                "findings": [{
                                    "key": "F1", "holds": "yes", "cause": "new_path",
                                    "intent": "none", "quote": "", "source": "",
                                    "hand_off": "ask", "why": "Checked with migrated key."
                                }]
                            }).to_string()
                        }
                    }]
                })
                .to_string()
            } else {
                json!({
                    "choices": [{
                        "message": {
                            "role": "assistant",
                            "content": json!({
                                "findings": [{
                                    "key": "F1", "harm": "limited", "reach": "ordinary",
                                    "because": "Harm checked with migrated key."
                                }]
                            }).to_string()
                        }
                    }]
                })
                .to_string()
            };

            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                resp_body.len(),
                resp_body
            );
            let _ = stream.write_all(resp.as_bytes());
            let _ = stream.flush();
        }
    });

    // Write a legacy config.json containing plaintext `changeReviewLocalOmlx.apiKey`.
    let paths = Paths::new(agents.dir.path().join("data"));
    std::fs::create_dir_all(paths.config_file().parent().unwrap()).unwrap();
    std::fs::write(
        paths.config_file(),
        serde_json::to_string_pretty(&json!({
            "changeReviewBackend": "localOmlx",
            "changeReviewLocalOmlx": {
                "endpoint": format!("http://{addr}"),
                "model": "Qwen4-35B-A3B-8bit",
                "apiKey": "legacy-plaintext-key-99"
            }
        }))
        .unwrap(),
    )
    .unwrap();
    agents.config = AppConfig::load(&paths);
    assert_eq!(
        agents.config.change_review_backend(),
        crate::config::ChangeReviewBackend::LocalOmlx
    );
    assert_eq!(
        agents.config.legacy_change_review_local_omlx_api_key.as_deref(),
        Some("legacy-plaintext-key-99")
    );

    let store = crate::pr::understanding::StaticSecretStore::empty("OMLX_API_KEY");
    let context = AgentContext {
        config: &agents.config,
        resolver: &agents.resolver,
        secrets: Some(&store),
        runner: &agents,
    };
    let report = run_review(
        &context,
        &paths,
        repo.path(),
        &ReviewRequest { full: true, ..Default::default() },
    )
    .unwrap();
    stop.store(true, AtomicOrdering::Relaxed);
    let _ = handle.join();

    // 1. Key was migrated into the secret store.
    assert_eq!(store.stored().as_deref(), Some("legacy-plaintext-key-99"));
    // 2. Key was sent on oMLX requests.
    let headers = auth_headers.lock().unwrap();
    assert!(headers.len() >= 3 && headers.iter().all(|h| h == "Bearer legacy-plaintext-key-99"));
    // 3. Plaintext apiKey was scrubbed from config.json on disk.
    let on_disk = std::fs::read_to_string(paths.config_file()).unwrap();
    assert!(
        !on_disk.contains("legacy-plaintext-key-99") && !on_disk.contains("apiKey"),
        "expected legacy apiKey to be scrubbed from config.json: {on_disk}"
    );
    // 4. Local oMLX ran cleanly.
    assert_eq!(report.checker.as_deref(), Some("oMLX (Qwen4-35B-A3B-8bit)"));

    // F2/F5: when Keychain ALREADY holds OMLX_API_KEY, local_omlx_client_from_config
    // still scrubs a stale plaintext apiKey from config.json without overwriting Keychain.
    std::fs::write(
        paths.config_file(),
        serde_json::to_string_pretty(&json!({
            "changeReviewBackend": "localOmlx",
            "changeReviewLocalOmlx": {
                "endpoint": format!("http://{addr}"),
                "model": "Qwen4-35B-A3B-8bit",
                "apiKey": "stale-plaintext-key"
            }
        }))
        .unwrap(),
    )
    .unwrap();
    let cfg_stale = AppConfig::load(&paths);
    let existing_store =
        crate::pr::understanding::StaticSecretStore::new("OMLX_API_KEY", "existing-kc-key");
    let ctx_existing = AgentContext {
        config: &cfg_stale,
        resolver: &agents.resolver,
        secrets: Some(&existing_store),
        runner: &agents,
    };
    let _ = local_omlx_client_from_config(&ctx_existing, &paths, None).unwrap();
    assert_eq!(existing_store.stored().as_deref(), Some("existing-kc-key"));
    let scrubbed_again = std::fs::read_to_string(paths.config_file()).unwrap();
    assert!(!scrubbed_again.contains("stale-plaintext-key") && !scrubbed_again.contains("apiKey"));

    // F4: an ephemeral no-op store (like SSH HostKeys) must NOT scrub config.json.
    std::fs::write(
        paths.config_file(),
        serde_json::to_string_pretty(&json!({
            "changeReviewBackend": "localOmlx",
            "changeReviewLocalOmlx": {
                "endpoint": format!("http://{addr}"),
                "model": "Qwen4-35B-A3B-8bit",
                "apiKey": "host-only-legacy-key"
            }
        }))
        .unwrap(),
    )
    .unwrap();
    let cfg_host = AppConfig::load(&paths);
    let noop_store = crate::pr::understanding::StaticSecretStore::ephemeral_noop("OMLX_API_KEY");
    let ctx_host = AgentContext {
        config: &cfg_host,
        resolver: &agents.resolver,
        secrets: Some(&noop_store),
        runner: &agents,
    };
    let _ = local_omlx_client_from_config(&ctx_host, &paths, None).unwrap();
    assert_eq!(noop_store.stored(), None);
    let preserved_host = std::fs::read_to_string(paths.config_file()).unwrap();
    assert!(preserved_host.contains("host-only-legacy-key"));

    // F10: a transient Keychain read error must NOT overwrite Keychain or scrub config.json.
    let failing_store =
        crate::pr::understanding::StaticSecretStore::failing_get("OMLX_API_KEY", "current-kc-key");
    let ctx_fail = AgentContext {
        config: &cfg_host,
        resolver: &agents.resolver,
        secrets: Some(&failing_store),
        runner: &agents,
    };
    let _ = local_omlx_client_from_config(&ctx_fail, &paths, None).unwrap();
    assert_eq!(failing_store.stored().as_deref(), Some("current-kc-key"));
    let preserved_fail = std::fs::read_to_string(paths.config_file()).unwrap();
    assert!(preserved_fail.contains("host-only-legacy-key"));

    // F6 & F1/F4: if config.json became damaged on disk after load, scrubbing
    // must neither overwrite the damaged file with defaults nor redirect the
    // authenticated client to default port 8989.
    let damaged = r#"{"theme":"custom","worktreeRoot":"/work","#;
    std::fs::write(paths.config_file(), damaged).unwrap();
    let damaged_client = local_omlx_client_from_config(&ctx_existing, &paths, None).unwrap();
    assert_eq!(std::fs::read_to_string(paths.config_file()).unwrap(), damaged);
    assert_eq!(damaged_client.endpoint(), format!("http://{addr}"));

    // F14: even a Paid Change Review migrates a legacy plaintext apiKey into
    // Keychain and scrubs config.json on disk.
    let paid_paths = Paths::new(agents.dir.path().join("data-paid-migrate"));
    std::fs::create_dir_all(paid_paths.config_file().parent().unwrap()).unwrap();
    std::fs::write(
        paid_paths.config_file(),
        serde_json::to_string_pretty(&json!({
            "changeReviewBackend": "paid",
            "changeReviewLocalOmlx": {
                "endpoint": "http://127.0.0.1:8989",
                "apiKey": "paid-review-migrates-me"
            }
        }))
        .unwrap(),
    )
    .unwrap();
    let paid_cfg = AppConfig::load(&paid_paths);
    let paid_store = crate::pr::understanding::StaticSecretStore::empty("OMLX_API_KEY");
    let ctx_paid = AgentContext {
        config: &paid_cfg,
        resolver: &agents.resolver,
        secrets: Some(&paid_store),
        runner: &agents,
    };
    let _ = run_review(
        &ctx_paid,
        &paid_paths,
        repo.path(),
        &ReviewRequest { full: true, ..Default::default() },
    )
    .unwrap();
    assert_eq!(paid_store.stored().as_deref(), Some("paid-review-migrates-me"));
    let paid_on_disk = std::fs::read_to_string(paid_paths.config_file()).unwrap();
    assert!(
        !paid_on_disk.contains("paid-review-migrates-me") && !paid_on_disk.contains("apiKey"),
        "expected paid review to scrub legacy apiKey: {paid_on_disk}"
    );

    // F1: if config.json on disk is replaced with a newer legacy key before the
    // review acquires the config lock, the review migrates the fresher key from
    // disk rather than migrating the stale snapshot key and erasing the newer one.
    let race_paths = Paths::new(agents.dir.path().join("data-race-migrate"));
    std::fs::create_dir_all(race_paths.config_file().parent().unwrap()).unwrap();
    std::fs::write(
        race_paths.config_file(),
        serde_json::to_string_pretty(&json!({
            "changeReviewBackend": "paid",
            "changeReviewLocalOmlx": {
                "endpoint": "http://127.0.0.1:8989",
                "apiKey": "old-snapshot-key"
            }
        }))
        .unwrap(),
    )
    .unwrap();
    let stale_cfg = AppConfig::load(&race_paths);
    std::fs::write(
        race_paths.config_file(),
        serde_json::to_string_pretty(&json!({
            "changeReviewBackend": "paid",
            "changeReviewLocalOmlx": {
                "endpoint": "http://127.0.0.1:8989",
                "apiKey": "fresh-disk-replacement-key"
            }
        }))
        .unwrap(),
    )
    .unwrap();
    let race_store = crate::pr::understanding::StaticSecretStore::empty("OMLX_API_KEY");
    let ctx_race = AgentContext {
        config: &stale_cfg,
        resolver: &agents.resolver,
        secrets: Some(&race_store),
        runner: &agents,
    };
    let _ = run_review(
        &ctx_race,
        &race_paths,
        repo.path(),
        &ReviewRequest { full: true, ..Default::default() },
    )
    .unwrap();
    assert_eq!(race_store.stored().as_deref(), Some("fresh-disk-replacement-key"));
    let race_on_disk = std::fs::read_to_string(race_paths.config_file()).unwrap();
    assert!(
        !race_on_disk.contains("fresh-disk-replacement-key") && !race_on_disk.contains("apiKey")
    );

    // F1 (round 2): when config.json on disk switches BOTH endpoint (A -> B)
    // and legacy key (key_A -> key_B) before local_omlx_client_from_config runs,
    // the built client uses endpoint B with key_B rather than sending key_B to A.
    let ep_race_paths = Paths::new(agents.dir.path().join("data-ep-race"));
    std::fs::create_dir_all(ep_race_paths.config_file().parent().unwrap()).unwrap();
    std::fs::write(
        ep_race_paths.config_file(),
        serde_json::to_string_pretty(&json!({
            "changeReviewBackend": "localOmlx",
            "changeReviewLocalOmlx": {
                "endpoint": "http://127.0.0.1:18111",
                "apiKey": "key-for-a"
            }
        }))
        .unwrap(),
    )
    .unwrap();
    let cfg_a = AppConfig::load(&ep_race_paths);
    std::fs::write(
        ep_race_paths.config_file(),
        serde_json::to_string_pretty(&json!({
            "changeReviewBackend": "localOmlx",
            "changeReviewLocalOmlx": {
                "endpoint": "http://127.0.0.1:18222",
                "apiKey": "key-for-b"
            }
        }))
        .unwrap(),
    )
    .unwrap();
    let ep_race_store = crate::pr::understanding::StaticSecretStore::empty("OMLX_API_KEY");
    let ctx_ep_race = AgentContext {
        config: &cfg_a,
        resolver: &agents.resolver,
        secrets: Some(&ep_race_store),
        runner: &agents,
    };
    let client_b = local_omlx_client_from_config(&ctx_ep_race, &ep_race_paths, None).unwrap();
    assert_eq!(client_b.endpoint(), "http://127.0.0.1:18222");
    assert_eq!(ep_race_store.stored().as_deref(), Some("key-for-b"));

    // F11: even a Change Review that is already cancelled at entry still
    // migrates and scrubs a legacy plaintext apiKey before returning cancelled.
    let cancel_paths = Paths::new(agents.dir.path().join("data-cancelled-migrate"));
    std::fs::create_dir_all(cancel_paths.config_file().parent().unwrap()).unwrap();
    std::fs::write(
        cancel_paths.config_file(),
        serde_json::to_string_pretty(&json!({
            "changeReviewBackend": "localOmlx",
            "changeReviewLocalOmlx": {
                "endpoint": "http://127.0.0.1:8989",
                "apiKey": "cancelled-review-migrates-me"
            }
        }))
        .unwrap(),
    )
    .unwrap();
    let cancel_cfg = AppConfig::load(&cancel_paths);
    let cancel_store = crate::pr::understanding::StaticSecretStore::empty("OMLX_API_KEY");
    let ctx_cancel = AgentContext {
        config: &cancel_cfg,
        resolver: &agents.resolver,
        secrets: Some(&cancel_store),
        runner: &agents,
    };
    let cancel_flag = std::sync::atomic::AtomicBool::new(true);
    let cancel_err = run_review(
        &ctx_cancel,
        &cancel_paths,
        repo.path(),
        &ReviewRequest { full: true, cancel: Some(&cancel_flag), ..Default::default() },
    )
    .unwrap_err();
    assert!(cancel_err.contains("cancelled"), "{cancel_err}");
    assert_eq!(cancel_store.stored().as_deref(), Some("cancelled-review-migrates-me"));
    let cancel_on_disk = std::fs::read_to_string(cancel_paths.config_file()).unwrap();
    assert!(
        !cancel_on_disk.contains("cancelled-review-migrates-me")
            && !cancel_on_disk.contains("apiKey")
    );

    // F10/F12: full `run_review` sequence where in-memory context holds
    // (endpoint A, key A) and disk changes to (endpoint B, key B) BEFORE entry
    // migration runs: entry migration stores key B + scrubs disk, and later
    // local preflight must contact endpoint B (never sending key B to A).
    let listener_a = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr_a = listener_a.local_addr().unwrap();
    listener_a.set_nonblocking(true).unwrap();
    let listener_b = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr_b = listener_b.local_addr().unwrap();
    listener_b.set_nonblocking(true).unwrap();
    let stop_ab = Arc::new(AtomicBool::new(false));
    let a_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let b_auths = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));

    let stop_a = stop_ab.clone();
    let a_hits_bg = a_hits.clone();
    let handle_a = std::thread::spawn(move || {
        while !stop_a.load(AtomicOrdering::Relaxed) {
            if let Ok((mut s, _)) = listener_a.accept() {
                a_hits_bg.fetch_add(1, AtomicOrdering::SeqCst);
                let _ = s.write_all(b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}");
            } else {
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    });

    let stop_b = stop_ab.clone();
    let b_auths_bg = b_auths.clone();
    let handle_b = std::thread::spawn(move || {
        while !stop_b.load(AtomicOrdering::Relaxed) {
            let Ok((mut stream, _)) = listener_b.accept() else {
                std::thread::sleep(Duration::from_millis(5));
                continue;
            };
            let _ = stream.set_nonblocking(false);
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            let mut buf = Vec::new();
            let mut chunk = [0u8; 4096];
            let mut header_end = None;
            let mut content_length = 0usize;
            while let Ok(n) = stream.read(&mut chunk) {
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&chunk[..n]);
                if header_end.is_none()
                    && let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
                {
                    header_end = Some(pos + 4);
                    let headers = String::from_utf8_lossy(&buf[..pos]);
                    for line in headers.lines() {
                        if let Some((k, v)) = line.split_once(':') {
                            if k.trim().eq_ignore_ascii_case("content-length") {
                                content_length = v.trim().parse().unwrap_or(0);
                            } else if k.trim().eq_ignore_ascii_case("authorization") {
                                b_auths_bg.lock().unwrap().push(v.trim().to_owned());
                            }
                        }
                    }
                }
                if let Some(end) = header_end
                    && buf.len() >= end + content_length
                {
                    break;
                }
            }
            let head_str = String::from_utf8_lossy(&buf[..header_end.unwrap_or(buf.len())]);
            let first_line = head_str.lines().next().unwrap_or("");
            let req_body: Value = header_end
                .and_then(|end| serde_json::from_slice(&buf[end..]).ok())
                .unwrap_or(Value::Null);
            let resp_body = if first_line.starts_with("GET /v1/models/status") {
                json!({ "models": [{ "id": "Qwen4-35B-A3B-8bit", "status": "loaded" }] })
                    .to_string()
            } else if req_body.get("tools").is_some() {
                json!({ "choices": [{ "message": { "role": "assistant", "content": "Ready." } }] })
                    .to_string()
            } else if req_body["response_format"]["json_schema"]["name"] == "change_review_check" {
                json!({
                    "choices": [{
                        "message": {
                            "role": "assistant",
                            "content": json!({
                                "findings": [{
                                    "key": "F1", "holds": "yes", "cause": "new_path",
                                    "intent": "none", "quote": "", "source": "",
                                    "hand_off": "ask", "why": "Checked on endpoint B."
                                }]
                            }).to_string()
                        }
                    }]
                })
                .to_string()
            } else {
                json!({
                    "choices": [{
                        "message": {
                            "role": "assistant",
                            "content": json!({
                                "findings": [{
                                    "key": "F1", "harm": "limited", "reach": "ordinary",
                                    "because": "Harm checked on endpoint B."
                                }]
                            }).to_string()
                        }
                    }]
                })
                .to_string()
            };
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                resp_body.len(),
                resp_body
            );
            let _ = stream.write_all(resp.as_bytes());
            let _ = stream.flush();
        }
    });

    let ab_paths = Paths::new(agents.dir.path().join("data-ab-full-review"));
    std::fs::create_dir_all(ab_paths.config_file().parent().unwrap()).unwrap();
    std::fs::write(
        ab_paths.config_file(),
        serde_json::to_string_pretty(&json!({
            "changeReviewBackend": "localOmlx",
            "changeReviewLocalOmlx": {
                "endpoint": format!("http://{addr_a}"),
                "model": "Qwen4-35B-A3B-8bit",
                "apiKey": "key-for-endpoint-a"
            }
        }))
        .unwrap(),
    )
    .unwrap();
    let cfg_mem_a = AppConfig::load(&ab_paths);
    // Before `run_review` starts, disk switches to endpoint B + key B.
    std::fs::write(
        ab_paths.config_file(),
        serde_json::to_string_pretty(&json!({
            "changeReviewBackend": "localOmlx",
            "changeReviewLocalOmlx": {
                "endpoint": format!("http://{addr_b}"),
                "model": "Qwen4-35B-A3B-8bit",
                "apiKey": "key-for-endpoint-b"
            }
        }))
        .unwrap(),
    )
    .unwrap();
    let ab_store = crate::pr::understanding::StaticSecretStore::empty("OMLX_API_KEY");
    let ctx_ab = AgentContext {
        config: &cfg_mem_a,
        resolver: &agents.resolver,
        secrets: Some(&ab_store),
        runner: &agents,
    };
    let report_ab = run_review(
        &ctx_ab,
        &ab_paths,
        repo.path(),
        &ReviewRequest { full: true, ..Default::default() },
    )
    .unwrap();
    stop_ab.store(true, AtomicOrdering::Relaxed);
    let _ = handle_a.join();
    let _ = handle_b.join();

    assert_eq!(a_hits.load(AtomicOrdering::SeqCst), 0, "endpoint A must never receive key B");
    let b_seen = b_auths.lock().unwrap();
    assert!(
        b_seen.len() >= 3 && b_seen.iter().all(|h| h == "Bearer key-for-endpoint-b"),
        "expected endpoint B to receive key B: {:?}",
        *b_seen
    );
    assert_eq!(ab_store.stored().as_deref(), Some("key-for-endpoint-b"));
    assert_eq!(report_ab.checker.as_deref(), Some("oMLX (Qwen4-35B-A3B-8bit)"));

    // F3: when preflight fails with a model ID that embeds the bearer key,
    // the fallback note must redact the key from both the model ID and reason.
    let listener_c = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr_c = listener_c.local_addr().unwrap();
    listener_c.set_nonblocking(true).unwrap();
    let stop_c = Arc::new(AtomicBool::new(false));
    let stop_c_bg = stop_c.clone();
    let handle_c = std::thread::spawn(move || {
        while !stop_c_bg.load(AtomicOrdering::Relaxed) {
            if let Ok((mut stream, _)) = listener_c.accept() {
                let _ = stream.set_nonblocking(false);
                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf);
                let body = r#"{"models":[]}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
            } else {
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    });
    let c_paths = Paths::new(agents.dir.path().join("data-c-redacted-note"));
    std::fs::create_dir_all(c_paths.config_file().parent().unwrap()).unwrap();
    std::fs::write(
        c_paths.config_file(),
        serde_json::to_string_pretty(&json!({
            "changeReviewBackend": "localOmlx",
            "changeReviewLocalOmlx": {
                "endpoint": format!("http://{addr_c}"),
                "model": "Qwen4",
                "apiKey": "demo-token"
            }
        }))
        .unwrap(),
    )
    .unwrap();
    let cfg_mem_c = AppConfig::load(&c_paths);
    // Disk updates model to embed the synthetic key before review entry migration.
    std::fs::write(
        c_paths.config_file(),
        serde_json::to_string_pretty(&json!({
            "changeReviewBackend": "localOmlx",
            "changeReviewLocalOmlx": {
                "endpoint": format!("http://{addr_c}"),
                "model": "Qwen4-demo-token",
                "apiKey": "demo-token"
            }
        }))
        .unwrap(),
    )
    .unwrap();
    let c_store = crate::pr::understanding::StaticSecretStore::empty("OMLX_API_KEY");
    let ctx_c = AgentContext {
        config: &cfg_mem_c,
        resolver: &agents.resolver,
        secrets: Some(&c_store),
        runner: &agents,
    };
    let report_c = run_review(
        &ctx_c,
        &c_paths,
        repo.path(),
        &ReviewRequest { full: true, ..Default::default() },
    )
    .unwrap();
    stop_c.store(true, AtomicOrdering::Relaxed);
    let _ = handle_c.join();
    assert!(
        report_c.notes.iter().any(|n| n.contains("Local oMLX (") && n.contains("fell back")),
        "expected fallback note in {:?}",
        report_c.notes
    );
    assert!(
        report_c.notes.iter().all(|n| !n.contains("demo-token")),
        "fallback note must redact bearer key from model ID and reason: {:?}",
        report_c.notes
    );

    // F10: if Keychain read fails so the legacy config key is un-scrubbed and
    // the client holds no key (or a different key), preflight failure still
    // redacts the legacy key from fallback notes and stage metadata.
    let listener_f10 = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr_f10 = listener_f10.local_addr().unwrap();
    listener_f10.set_nonblocking(true).unwrap();
    let stop_f10 = Arc::new(AtomicBool::new(false));
    let stop_f10_bg = stop_f10.clone();
    let handle_f10 = std::thread::spawn(move || {
        while !stop_f10_bg.load(AtomicOrdering::Relaxed) {
            if let Ok((mut stream, _)) = listener_f10.accept() {
                let _ = stream.set_nonblocking(false);
                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf);
                let body = r#"{"models":[]}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
            } else {
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    });
    let f10_paths = Paths::new(agents.dir.path().join("data-f10-locked-keychain"));
    std::fs::create_dir_all(f10_paths.config_file().parent().unwrap()).unwrap();
    std::fs::write(
        f10_paths.config_file(),
        serde_json::to_string_pretty(&json!({
            "changeReviewBackend": "localOmlx",
            "changeReviewLocalOmlx": {
                "endpoint": format!("http://{addr_f10}"),
                "model": "Qwen4-locked-legacy-secret",
                "apiKey": "locked-legacy-secret"
            }
        }))
        .unwrap(),
    )
    .unwrap();
    let cfg_f10 = AppConfig::load(&f10_paths);
    let f10_store = crate::pr::understanding::StaticSecretStore::failing_get(
        "OMLX_API_KEY",
        "existing-kc-secret",
    );
    let ctx_f10 = AgentContext {
        config: &cfg_f10,
        resolver: &agents.resolver,
        secrets: Some(&f10_store),
        runner: &agents,
    };
    let report_f10 = run_review(
        &ctx_f10,
        &f10_paths,
        repo.path(),
        &ReviewRequest { full: true, ..Default::default() },
    )
    .unwrap();
    stop_f10.store(true, AtomicOrdering::Relaxed);
    let _ = handle_f10.join();
    assert!(
        report_f10.notes.iter().all(|n| !n.contains("locked-legacy-secret")),
        "fallback note must redact un-scrubbed legacy key even when Keychain fails: {:?}",
        report_f10.notes
    );
    let f10_reason = report_f10
        .stages
        .as_ref()
        .and_then(|s| s.check.as_ref())
        .and_then(|c| c.fallback_reason.as_deref())
        .unwrap_or("");
    assert!(
        !f10_reason.contains("locked-legacy-secret"),
        "stage fallback_reason must not leak legacy key: {f10_reason}"
    );

    // F11/F12: HTTP 401 with a bearer key that is a substring of the preflight
    // URL must be redacted from both `report.notes` and stage `fallback_reason`.
    let listener_401 = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr_401 = listener_401.local_addr().unwrap();
    listener_401.set_nonblocking(true).unwrap();
    let stop_401 = Arc::new(AtomicBool::new(false));
    let stop_401_bg = stop_401.clone();
    let handle_401 = std::thread::spawn(move || {
        while !stop_401_bg.load(AtomicOrdering::Relaxed) {
            if let Ok((mut stream, _)) = listener_401.accept() {
                let _ = stream.set_nonblocking(false);
                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf);
                let _ = stream.write_all(
                    b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
                let _ = stream.flush();
            } else {
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    });
    let f12_paths = Paths::new(agents.dir.path().join("data-f12-401-url-key"));
    std::fs::create_dir_all(f12_paths.config_file().parent().unwrap()).unwrap();
    std::fs::write(
        f12_paths.config_file(),
        serde_json::to_string_pretty(&json!({
            "changeReviewBackend": "localOmlx",
            "changeReviewLocalOmlx": {
                "endpoint": format!("http://{addr_401}"),
                "model": "Qwen4-35B-A3B-8bit"
            }
        }))
        .unwrap(),
    )
    .unwrap();
    let cfg_f12 = AppConfig::load(&f12_paths);
    let f12_store =
        crate::pr::understanding::StaticSecretStore::new("OMLX_API_KEY", "models/status");
    let ctx_f12 = AgentContext {
        config: &cfg_f12,
        resolver: &agents.resolver,
        secrets: Some(&f12_store),
        runner: &agents,
    };
    let report_f12 = run_review(
        &ctx_f12,
        &f12_paths,
        repo.path(),
        &ReviewRequest { full: true, ..Default::default() },
    )
    .unwrap();
    stop_401.store(true, AtomicOrdering::Relaxed);
    let _ = handle_401.join();
    assert!(
        report_f12.notes.iter().all(|n| !n.contains("models/status")),
        "401 fallback note must redact URL-substring bearer key: {:?}",
        report_f12.notes
    );
    let f12_check_reason = report_f12
        .stages
        .as_ref()
        .and_then(|s| s.check.as_ref())
        .and_then(|c| c.fallback_reason.as_deref())
        .unwrap_or("");
    assert!(
        !f12_check_reason.contains("models/status") && f12_check_reason.contains("[REDACTED]"),
        "stage fallback_reason must redact URL-substring bearer key: {f12_check_reason}"
    );

    // F3 & F5/F8: (1) if another process already switched disk to endpoint B and
    // scrubbed `apiKey` while Keychain holds key B, entry migration retains the
    // valid disk snapshot for endpoint B rather than pairing key B with stale
    // in-memory endpoint A; (2) reusing `EntryOmlxSnapshot` keeps key A paired
    // with endpoint A even if Keychain rotates to key B before preflight.
    let f3_paths = Paths::new(agents.dir.path().join("data-f3-already-scrubbed"));
    std::fs::create_dir_all(f3_paths.config_file().parent().unwrap()).unwrap();
    std::fs::write(
        f3_paths.config_file(),
        serde_json::to_string_pretty(&json!({
            "changeReviewBackend": "localOmlx",
            "changeReviewLocalOmlx": {
                "endpoint": "http://127.0.0.1:18311",
                "model": "Qwen4-35B-A3B-8bit",
                "apiKey": "key-a"
            }
        }))
        .unwrap(),
    )
    .unwrap();
    let cfg_f3_stale_a = AppConfig::load(&f3_paths);
    // Another process updates disk to endpoint B and scrubs apiKey after migrating key-b.
    std::fs::write(
        f3_paths.config_file(),
        serde_json::to_string_pretty(&json!({
            "changeReviewBackend": "localOmlx",
            "changeReviewLocalOmlx": {
                "endpoint": "http://127.0.0.1:18322",
                "model": "Qwen4-35B-A3B-8bit"
            }
        }))
        .unwrap(),
    )
    .unwrap();
    let f3_store = crate::pr::understanding::StaticSecretStore::new("OMLX_API_KEY", "key-b");
    let ctx_f3 = AgentContext {
        config: &cfg_f3_stale_a,
        resolver: &agents.resolver,
        secrets: Some(&f3_store),
        runner: &agents,
    };
    let (f3_key, f3_cfg) = maybe_migrate_and_scrub_legacy_omlx_api_key(&ctx_f3, &f3_paths);
    assert_eq!(f3_key.as_deref(), Some("key-b"));
    assert_eq!(
        f3_cfg.as_ref().map(|c| c.change_review_local_omlx_endpoint()),
        Some("http://127.0.0.1:18322".to_owned()),
        "already-scrubbed valid disk snapshot must be retained instead of falling back to stale A"
    );

    // F5/F8: entry snapshot freezes (key-b, endpoint B); rotating Keychain to
    // key-c later must not send key-c to endpoint B.
    let entry_snapshot = EntryOmlxSnapshot { key: f3_key, config: f3_cfg.unwrap() };
    let f5_rotated_store =
        crate::pr::understanding::StaticSecretStore::new("OMLX_API_KEY", "key-c");
    let ctx_f5 = AgentContext {
        config: &cfg_f3_stale_a,
        resolver: &agents.resolver,
        secrets: Some(&f5_rotated_store),
        runner: &agents,
    };
    let (client_f5, _) =
        local_omlx_client_from_config_with_key(&ctx_f5, &f3_paths, Some(&entry_snapshot)).unwrap();
    assert_eq!(client_f5.endpoint(), "http://127.0.0.1:18322");
    assert_eq!(client_f5.redact("header key-b and key-c"), "header [REDACTED] and key-c");
}

#[test]
fn successful_review_and_checker_replies_redact_keys() {
    let repo = repository();

    let claude_key = "sk-claude-secret-9001";
    let quoted_key = r#"sk-"q\b"#;
    let codex_key = "sk-codex-secret-7777";

    let secrets = crate::pr::understanding::StaticSecretMap::new([
        ("ANTHROPIC_API_KEY", claude_key),
        ("QUOTED_KEY", quoted_key),
        ("OPENAI_API_KEY", codex_key),
    ]);

    let mut agents = Agents::new();
    agents.config.claude_env_var_names =
        Some(vec!["ANTHROPIC_API_KEY".into(), "QUOTED_KEY".into()]);
    agents.config.codex_env_var_names = Some(vec!["OPENAI_API_KEY".into()]);

    // Reviewer 1 (Claude) succeeds while echoing exact, ANSI-colored, and JSON-escaped keys.
    agents.install(
        "claude",
        &json!({
            "summary": "Checked diff with sk-claude-\x1b[31msecret-9001 and {\"k\":\"sk-\\\"q\\\\b\"}",
            "findings": [{
                "title": format!("Leak of {claude_key}"),
                "file": "src/lib.rs",
                "line": 20,
                "caused_by_file": "src/lib.rs",
                "caused_by_line": 20,
                "failure_scenario": format!("Prints {quoted_key} to stdout"),
                "consequence": "wrong_result",
                "trigger": "normal_use",
                "origin": "introduced",
                "evidence": format!("line twenty // {claude_key}"),
                "rule": format!("never print {quoted_key}")
            }]
        }),
        &json!({ "pairs": [] }),
        0,
    );
    // Reviewer 2 (Codex) exits 0 with an error envelope naming its key.
    agents.install(
        "codex",
        &json!({
            "type": "result",
            "is_error": true,
            "result": "Auth rejected for sk-codex-\x1b[31msecret-7777"
        }),
        &json!({ "pairs": [] }),
        0,
    );
    // Focused pass succeeds while echoing Codex's key.
    agents.focused(
        "codex",
        &json!({
            "findings": [{
                "title": format!("Filter bypass {codex_key}"),
                "file": "src/lib.rs",
                "line": 20,
                "input": format!("input {codex_key}"),
                "trace": format!("reaches sink with {codex_key}"),
                "consequence": format!("leaks {codex_key}")
            }]
        }),
    );
    // Checker stages succeed while echoing Claude's keys in check, reading, and harm replies.
    agents.checks(
        "claude",
        &json!({
            "findings": [
                {
                    "key": "F1",
                    "holds": "yes",
                    "cause": "change",
                    "intent": "stated",
                    "quote": format!("line twenty // {claude_key}"),
                    "source": "src/lib.rs:20",
                    "why": format!("Verified with {claude_key}")
                },
                {
                    "key": "F2",
                    "holds": "yes",
                    "cause": "change",
                    "intent": "none",
                    "why": format!("Confirmed with {quoted_key}")
                }
            ]
        }),
    );
    agents.readings(
        "claude",
        &json!({
            "findings": [
                {
                    "key": "F1",
                    "reading": "open",
                    "quote": "Replace line 20 with words",
                    "source": "request",
                    "other_reading": format!("Under another reading of {quoted_key}")
                },
                {
                    "key": "F2",
                    "reading": "open",
                    "quote": "Replace line 20 with words",
                    "source": "request",
                    "other_reading": format!("Under another reading of {quoted_key}")
                }
            ]
        }),
    );
    agents.harms(
        "claude",
        &json!({
            "findings": [
                {
                    "key": "F1",
                    "harm": "serious",
                    "because": format!("Could expose {claude_key}")
                },
                {
                    "key": "F2",
                    "harm": "serious",
                    "because": format!("Could expose {claude_key}")
                }
            ]
        }),
    );

    let data = Paths::new(agents.dir.path().join("data-redact"));
    let context = AgentContext {
        config: &agents.config,
        resolver: &agents.resolver,
        secrets: Some(&secrets),
        runner: &agents,
    };
    let report = run_review(
        &context,
        &data,
        repo.path(),
        &ReviewRequest {
            full: true,
            request: Some("Replace line 20 with words"),
            ..Default::default()
        },
    )
    .unwrap();

    let saved = std::fs::read_to_string(
        data.root().join("change-reviews").join(format!("{}.json", report.id)),
    )
    .unwrap();
    for secret in [claude_key, "secret-9001", quoted_key, r#"sk-\"q\\b"#, codex_key, "secret-7777"]
    {
        assert!(!saved.contains(secret), "saved report leaked {secret:?}:\n{saved}");
    }
    assert!(report.reviewers[0].summary.contains("[REDACTED]"));
    assert_eq!(
        report.reviewers[1].error.as_deref(),
        Some("The agent reported an error: Auth rejected for [REDACTED]")
    );
    assert!(report.findings.iter().any(|f| f.title.contains("[REDACTED]")));
    assert!(report.findings.iter().any(|f| f.failure_scenario.contains("[REDACTED]")));
    assert!(
        report
            .findings
            .iter()
            .any(|f| { f.check.as_ref().is_some_and(|c| c.why.contains("[REDACTED]")) })
    );
    assert!(
        report
            .findings
            .iter()
            .any(|f| { f.check.as_ref().is_some_and(|c| c.other_reading.contains("[REDACTED]")) })
    );
    assert!(
        report
            .findings
            .iter()
            .any(|f| { f.check.as_ref().is_some_and(|c| c.harm_why.contains("[REDACTED]")) })
    );
}

#[test]
fn ask_checker_and_shell_env_redact_exit_zero_errors_and_standings() {
    struct StaticRunner(String);
    impl CommandRunner for StaticRunner {
        fn run(&self, _: &AgentInvocation, _: &Path, _: Duration) -> Result<String, String> {
            Ok(self.0.clone())
        }
    }

    let agents = Agents::new();
    agents.install("claude", &json!({ "findings": [] }), &json!({ "pairs": [] }), 0);

    let store = crate::pr::understanding::StaticSecretStore::new(
        "ANTHROPIC_API_KEY",
        "sk-checker-secret-55",
    );
    let mut config = agents.config.clone();
    config.claude_env_var_names = Some(vec!["ANTHROPIC_API_KEY".into()]);

    // Checker exits 0 with an `is_error: true` envelope containing an ANSI-colored key.
    let err_envelope = json!({
        "type": "result",
        "is_error": true,
        "result": "Checker refused sk-checker-\x1b[31msecret-55"
    })
    .to_string();
    let err_runner = StaticRunner(err_envelope);
    let ctx = AgentContext {
        config: &config,
        resolver: &agents.resolver,
        secrets: Some(&store),
        runner: &err_runner,
    };
    let results = ask_checker(
        &ctx,
        ReviewAgentKind::Claude,
        settings::Stage::Check,
        agents.dir.path(),
        &["prompt".to_owned()],
        parse_checks,
        &|| {},
    );
    let err = results[0].as_ref().unwrap_err();
    assert!(!err.contains("sk-checker") && !err.contains("secret-55"), "{err}");
    assert_eq!(err, "The agent reported an error: Checker refused [REDACTED]");

    // Standing check reply with key in `why` and `quote`.
    let standing_reply = json!({
        "findings": [{
            "key": "F1",
            "standing": "still_present",
            "quote": "sk-checker-secret-55",
            "source": "src/a.rs:1",
            "why": "Still leaks sk-checker-secret-55"
        }]
    })
    .to_string();
    let ok_runner = StaticRunner(standing_reply);
    let ctx_ok = AgentContext {
        config: &config,
        resolver: &agents.resolver,
        secrets: Some(&store),
        runner: &ok_runner,
    };
    let standings = ask_checker(
        &ctx_ok,
        ReviewAgentKind::Claude,
        settings::Stage::Check,
        agents.dir.path(),
        &["prompt".to_owned()],
        rereview::parse_standings,
        &|| {},
    );
    let answer = &standings[0].as_ref().unwrap()[0];
    assert_eq!(answer.quote, "[REDACTED]");
    assert_eq!(answer.why, "Still leaks [REDACTED]");

    // Shell-inherited secret (in `invocation.env`, NOT in `given`) is cleaned from both
    // successful `run_reviewer` replies and exit-0 error envelopes.
    let mut env = BTreeMap::new();
    env.insert("OPENAI_API_KEY".into(), "sk-shell-host-key-88".into());
    let inv = AgentInvocation {
        agent: ReviewAgentKind::Codex,
        command: vec!["codex".into()],
        env,
        given: Vec::new(),
        stdin: None,
    };
    let ok_shell_runner = StaticRunner(
        json!({
            "summary": "Saw sk-shell-host-key-88",
            "findings": []
        })
        .to_string(),
    );
    let parsed = run_reviewer(&ok_shell_runner, &inv, agents.dir.path(), parse_review).unwrap();
    assert_eq!(parsed.summary, "Saw [REDACTED]");

    let err_shell_runner = StaticRunner(
        json!({
            "type": "result",
            "is_error": true,
            "result": "Bad key sk-shell-host-key-88"
        })
        .to_string(),
    );
    let err_shell =
        run_reviewer(&err_shell_runner, &inv, agents.dir.path(), parse_review).unwrap_err();
    assert_eq!(err_shell, "The agent reported an error: Bad key [REDACTED]");

    // Regression F1: a configured Keychain value matching an enum word (`change`)
    // must not alter a checker's decoded verdict, while prose is still cleaned.
    let mut enum_env = BTreeMap::new();
    enum_env.insert("CUSTOM_SETTING".into(), "change".into());
    let enum_inv = AgentInvocation {
        agent: ReviewAgentKind::Claude,
        command: vec!["claude".into()],
        env: enum_env,
        given: vec!["CUSTOM_SETTING".into()],
        stdin: None,
    };
    let checked = enum_inv
        .parse_reply(
            &json!({
                "findings": [{
                    "key": "F1",
                    "holds": "yes",
                    "cause": "change",
                    "intent": "none",
                    "why": "The change caused it."
                }]
            })
            .to_string(),
            parse_checks,
        )
        .unwrap();
    assert_eq!(checked["F1"].cause, Cause::Change);
    assert_eq!(checked["F1"].why, "The [REDACTED] caused it.");

    // Regression F4: a numeric credential returned as a JSON number (or inside
    // a JSON object member name) in a `lenient_text` field is still redacted
    // after deserialization.
    let mut num_env = BTreeMap::new();
    num_env.insert("SERVICE_PIN_TOKEN".into(), "482731".into());
    let num_inv = AgentInvocation {
        agent: ReviewAgentKind::Codex,
        command: vec!["codex".into()],
        env: num_env,
        given: Vec::new(),
        stdin: None,
    };
    let num_summary_runner = StaticRunner(r#"{"summary": 482731, "findings": []}"#.to_owned());
    let num_review =
        run_reviewer(&num_summary_runner, &num_inv, agents.dir.path(), parse_review).unwrap();
    assert_eq!(num_review.summary, "[REDACTED]");

    let obj_summary_runner =
        StaticRunner(r#"{"summary": {"482731": true}, "findings": []}"#.to_owned());
    let obj_review =
        run_reviewer(&obj_summary_runner, &num_inv, agents.dir.path(), parse_review).unwrap();
    assert!(!obj_review.summary.contains("482731"), "{}", obj_review.summary);
    assert!(obj_review.summary.contains("[REDACTED]"), "{}", obj_review.summary);
}

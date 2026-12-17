//! Whole reviews, with shell scripts standing in for the agents.

use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use serde_json::{Value, json};

use super::scope::tests::repository;
use super::*;
use crate::config::{AppConfig, PathResolver};
use crate::pr::understanding::ProcessRunner;

struct Agents {
    dir: tempfile::TempDir,
    resolver: PathResolver,
    config: AppConfig,
}

impl Agents {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("bin")).unwrap();
        let search = crate::config::stand_in_search_path(&dir.path().join("bin"), &["git"]);
        Agents {
            resolver: PathResolver::with_search_path(search),
            config: AppConfig::default(),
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
        let script = format!(
            "#!/bin/sh\n\
             prompt=$(cat)\n\
             case \"$prompt\" in\n\
             'Two reviewers reviewed'*) printf '%s' \"$prompt\" > '{root}/{name}.pairing-prompt'; cat '{root}/{name}.pairing' ;;\n\
             'You are doing one focused pass'*) printf '%s' \"$prompt\" > '{root}/{name}.focused-prompt'; cat '{root}/{name}.focused' ;;\n\
             'You are deciding which review findings'*) printf '%s' \"$prompt\" >> '{root}/{name}.check-prompt'; if [ -f '{root}/{name}.check-when' ] && printf '%s' \"$prompt\" | grep -qF -- \"$(cat '{root}/{name}.check-when')\"; then cat '{root}/{name}.check-other'; else cat '{root}/{name}.check'; fi ;;\n\
             'You are helping order'*) cat '{root}/{name}.harm' ;;\n\
             'You are checking whether an edit'*) printf '%s' \"$prompt\" >> '{root}/{name}.standing-prompt'; cat '{root}/{name}.standing' ;;\n\
             'You are helping decide which review findings'*) printf '%s' \"$prompt\" > '{root}/{name}.reading-prompt'; if [ -f '{root}/{name}.reading-when' ] && printf '%s' \"$prompt\" | grep -qF -- \"$(cat '{root}/{name}.reading-when')\"; then cat '{root}/{name}.reading-other'; else cat '{root}/{name}.reading'; fi ;;\n\
             *) printf '%s' \"$prompt\" > '{root}/{name}.prompt'; cat '{root}/{name}.review' ;;\n\
             esac\n\
             exit {code}\n"
        );
        let path = self.dir.path().join("bin").join(name);
        std::fs::write(&path, script).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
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
            runner: &ProcessRunner,
        };
        run_review(&context, &Paths::new(self.dir.path().join("data")), worktree, request)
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
        request: None,
        invoked_by: None,
        reviewed_tree: None,
        round: None,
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

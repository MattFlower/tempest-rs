//! The workbench driven through the whole PR Review view, against a
//! stand-in `gh` (see `pr_review_view::tests::FakeGh`), a scratch data
//! folder and a stand-in agent.

use std::cell::RefCell;
use std::path::Path;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gpui_kit::{Entity, Modifiers, TestAppContext, VisualTestContext};
use tempest_core::config::Paths;
use tempest_core::pr::review::{DiffSide, Local, LocalRepo};
use tempest_core::pr::review_state;
use tempest_core::pr::understanding::{
    self, AgentInvocation, AnchoredNote, ChapterFile, CommandRunner, CritiqueFinding, GuideChapter,
    IntentMap, OrientationBrief, PostPass, QuizQuestion, ReviewAgentKind, ReviewGuideV1,
    VerificationSummary,
};
use tempest_core::types::VcsType;

use super::super::tests::{FakeGh, eventually};
use super::super::{InlineComposer, Page, PrReviewView};
use super::SidebarMode;
use crate::pr_review_guide::PostPassTab;
use crate::pr_review_panels::AskStatus;

/// The head commit `FakeGh` serves.
const HEAD: &str = "0123456789abcdef0123";

/// Two files: the one `FakeGh` serves, and one more for the guide's second
/// chapter.
const TWO_FILE_DIFF: &str = "diff --git a/src/a.rs b/src/a.rs\n\
--- a/src/a.rs\n\
+++ b/src/a.rs\n\
@@ -1,3 +1,3 @@\n\
\x20one\n\
-two\n\
+TWO\n\
\x20three\n\
diff --git a/src/b.rs b/src/b.rs\n\
--- a/src/b.rs\n\
+++ b/src/b.rs\n\
@@ -4,3 +4,3 @@\n\
\x20four\n\
-five\n\
+FIVE\n\
\x20six\n";

/// An agent that always answers the same.
struct CannedAgent {
    reply: String,
    prompts: Mutex<Vec<String>>,
}

impl CommandRunner for CannedAgent {
    fn run(
        &self,
        invocation: &AgentInvocation,
        _cwd: &Path,
        _timeout: Duration,
    ) -> Result<String, String> {
        let prompt = invocation.stdin.clone().unwrap_or_default();
        self.prompts.lock().unwrap().push(prompt);
        Ok(self.reply.clone())
    }
}

fn guide() -> ReviewGuideV1 {
    ReviewGuideV1 {
        schema_version: understanding::GUIDE_SCHEMA_VERSION,
        owner: "o".into(),
        repo: "r".into(),
        number: 7,
        head_oid: HEAD.into(),
        base_ref: "main".into(),
        generated_at_ms: 1,
        agent_used: "claude".into(),
        orientation: OrientationBrief {
            one_liner: "Shout the second and fifth lines".into(),
            narrow_background: "The lines are constants.".into(),
            ..Default::default()
        },
        intent_map: IntentMap { claims: Vec::new(), unexplained_files: vec!["src/b.rs".into()] },
        chapters: vec![
            GuideChapter {
                id: "c1".into(),
                title: "Uppercase two".into(),
                summary: "Renames the constant.".into(),
                on_critical_path: true,
                files: vec![ChapterFile { path: "src/a.rs".into(), ..Default::default() }],
                notes: vec![AnchoredNote {
                    path: "src/a.rs".into(),
                    line: 2,
                    side: DiffSide::Right,
                    body: "Uppercased on purpose".into(),
                    grounded: true,
                    ..Default::default()
                }],
                ..Default::default()
            },
            GuideChapter {
                id: "c2".into(),
                title: "Uppercase five".into(),
                files: vec![ChapterFile { path: "src/b.rs".into(), ..Default::default() }],
                ..Default::default()
            },
        ],
        diagram: None,
        post_pass: PostPass {
            critique: vec![CritiqueFinding {
                title: "Case change breaks callers".into(),
                path: "src/a.rs".into(),
                line: 2,
                explanation: "Anything matching on `two` stops matching.".into(),
                grounded: true,
                ..Default::default()
            }],
            quiz: vec![
                QuizQuestion {
                    id: "q1".into(),
                    question: "What does line 2 become?".into(),
                    options: vec!["two".into(), "TWO".into()],
                    correct_index: 1,
                    cite_path: "src/a.rs".into(),
                    cite_line: 2,
                    grounded: true,
                    ..Default::default()
                },
                QuizQuestion {
                    id: "q2".into(),
                    question: "Which file changes five?".into(),
                    options: vec!["src/b.rs".into(), "src/a.rs".into()],
                    correct_index: 0,
                    cite_path: "src/b.rs".into(),
                    cite_line: 5,
                    grounded: true,
                    ..Default::default()
                },
            ],
        },
        verification: VerificationSummary {
            grounded_claims: 3,
            ungrounded_claims: 1,
            ..Default::default()
        },
        interdiff_update: None,
    }
}

/// A PR Review view with a scratch data folder holding a cached guide.
fn open_view<'a>(
    cx: &'a mut TestAppContext,
    gh: &FakeGh,
    paths: &Paths,
    runner: Option<Arc<CannedAgent>>,
) -> (Entity<PrReviewView>, &'a mut VisualTestContext) {
    cx.update(gpui_kit::init);
    understanding::save_cached_guide(paths, &guide()).unwrap();
    let (tools, paths) = (gh.tools.clone(), paths.clone());
    let gh_path = gh.dir.path().join("gh").to_string_lossy().into_owned();
    let (view, cx) = cx.add_window_view(move |window, cx| {
        let mut config = tempest_core::config::AppConfig {
            // Any executable stands for the agent's CLI; the runner answers.
            claude_path: Some(gh_path),
            ..Default::default()
        };
        config.set_review_telemetry_enabled(true);
        let mut view =
            PrReviewView::new(tools, Vec::new(), window, cx).with_paths(paths).with_config(config);
        if let Some(runner) = runner {
            view.agent_runner = runner;
        }
        view.workbench.guide_agent = Some(ReviewAgentKind::Claude);
        view
    });
    (view, cx)
}

fn click(cx: &mut VisualTestContext, selector: &'static str) {
    let at = cx.debug_bounds(selector).unwrap_or_else(|| panic!("{selector} is drawn")).center();
    cx.simulate_click(at, Modifiers::default());
    cx.run_until_parked();
}

fn telemetry(paths: &Paths) -> String {
    std::fs::read_to_string(paths.review_telemetry_file()).unwrap_or_default()
}

#[gpui_kit::test]
fn a_cached_guide_guides_the_review_with_a_brief_and_notes(cx: &mut TestAppContext) {
    let gh = FakeGh::new(false);
    std::fs::write(gh.dir.path().join("pr.diff"), TWO_FILE_DIFF).unwrap();
    let data = tempfile::tempdir().unwrap();
    let paths = Paths::new(data.path());
    let (view, cx) = open_view(cx, &gh, &paths, None);

    view.update(cx, |view, cx| view.open_changes(("o".into(), "r".into(), 7), cx));
    eventually(cx, "the diff and the cached guide load", |cx| {
        view.read_with(cx, |view, _| {
            matches!(view.diff, Some(Ok(_))) && view.workbench.loaded_guide().is_some()
        })
    });

    // Built for this head: the sidebar is guided, the first chapter chosen.
    view.read_with(cx, |view, _| {
        assert_eq!(view.workbench.sidebar_mode, SidebarMode::Guided);
        assert_eq!(view.workbench.selected_chapter.as_deref(), Some("c1"));
        assert!(!view.workbench.post_pass_open, "the critique is held back");
    });
    assert!(cx.debug_bounds("review-sidebar-guided").is_some());
    assert!(cx.debug_bounds("review-chapter-0").is_some());
    assert!(cx.debug_bounds("review-chapter-1").is_some());
    assert!(cx.debug_bounds("guide-chapter-c1").is_some(), "chapter header above the diff");

    // The note sits on its line; `n` hides and shows the notes.
    assert!(cx.debug_bounds("guide-note-c1-0").is_some());
    assert!(cx.debug_bounds("review-toggle-notes").is_some());
    view.update_in(cx, |view, window, cx| view.focus.focus(window, cx));
    cx.simulate_keystrokes("n");
    cx.run_until_parked();
    assert!(cx.debug_bounds("guide-note-c1-0").is_none());
    view.read_with(cx, |view, _| assert!(!view.workbench.show_notes));
    cx.simulate_keystrokes("n");
    cx.run_until_parked();
    assert!(cx.debug_bounds("guide-note-c1-0").is_some());

    // Choosing the second chapter opens its file.
    click(cx, "review-chapter-1");
    view.read_with(cx, |view, _| {
        assert_eq!(view.workbench.selected_chapter.as_deref(), Some("c2"));
        assert_eq!(view.diff.as_ref().unwrap().as_ref().unwrap().selected, 1);
    });

    // The Summary leads with the brief, which names the unexplained file;
    // its chip goes to that file in the diff.
    view.update(cx, |view, cx| {
        view.select_diff_file(0, cx);
        view.show_page(Page::Summary, cx);
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds("guide-brief").is_some());
    view.read_with(cx, |view, _| {
        let guide = view.workbench.loaded_guide().unwrap();
        assert_eq!(guide.intent_map.unexplained_files, ["src/b.rs"]);
        assert_eq!(guide.verification.grounded_claims, 3);
    });
    click(cx, "guide-unexplained-0");
    view.read_with(cx, |view, _| {
        assert!(view.page == Page::Changes);
        assert_eq!(view.diff.as_ref().unwrap().as_ref().unwrap().selected, 1);
    });

    // All Files leaves the chapters.
    click(cx, "review-sidebar-all");
    assert!(cx.debug_bounds("review-chapter-0").is_none());
    assert!(cx.debug_bounds("guide-chapter-c1").is_none());
}

#[gpui_kit::test]
fn asking_about_a_line_pins_the_answer_and_drafts_a_comment(cx: &mut TestAppContext) {
    let gh = FakeGh::new(false);
    let data = tempfile::tempdir().unwrap();
    let paths = Paths::new(data.path());
    let runner = Arc::new(CannedAgent {
        reply: r#"{"answer_markdown": "Because it is a constant.", "citations": [{"path": "src/a.rs", "line": 2, "label": "the line"}]}"#.into(),
        prompts: Mutex::default(),
    });
    let (view, cx) = open_view(cx, &gh, &paths, Some(runner.clone()));
    view.update(cx, |view, cx| view.open_changes(("o".into(), "r".into(), 7), cx));
    eventually(cx, "detail, diff and threads load", |cx| {
        view.read_with(cx, |view, _| {
            matches!(view.detail, Some(Ok(_)))
                && matches!(view.diff, Some(Ok(_)))
                && matches!(view.threads, Some(Ok(_)))
        })
    });

    // `?` beside the added line opens the drawer on it.
    click(cx, "review-ask-3-RIGHT");
    assert!(cx.debug_bounds("review-ask-drawer").is_some());
    view.read_with(cx, |view, _| {
        let target = view.workbench.ask_target.as_ref().unwrap();
        assert_eq!(target.file_path, "src/a.rs");
        assert_eq!(target.start_line, Some(2));
        assert!(target.hunk_hash.is_some());
        assert!(target.snippet.contains("+TWO"), "{}", target.snippet);
    });
    view.update_in(cx, |view, window, cx| {
        view.ask_input.update(cx, |input, cx| input.set_value("Why uppercase?", window, cx));
    });
    click(cx, "ask-submit");
    eventually(cx, "the agent answers", |cx| {
        view.read_with(cx, |view, _| matches!(view.workbench.ask_status, AskStatus::Answered(_)))
    });
    let prompt = runner.prompts.lock().unwrap().join("\n");
    assert!(prompt.contains("Why uppercase?") && prompt.contains("+TWO"), "{prompt}");
    assert!(cx.debug_bounds("ask-citation-0").is_some());

    // Pinned beside the code, and kept on disk.
    click(cx, "ask-pin");
    assert!(cx.debug_bounds("review-pinned-notes").is_some());
    eventually(cx, "the pinned note is saved", |_| {
        let state = review_state::load_state(&paths, "o", "r", 7);
        state.pinned_notes.len() == 1
            && state.pinned_notes[0].line == Some(2)
            && state.pinned_notes[0].question == "Why uppercase?"
            && state.pinned_notes[0].answer == "Because it is a constant."
            && state.pinned_notes[0].hunk_hash.is_some()
    });

    // Drafted as a review comment on the line, left for the reviewer to send.
    click(cx, "ask-draft-comment");
    view.read_with(cx, |view, cx| {
        assert_eq!(
            view.composer,
            Some(InlineComposer::NewLine {
                path: "src/a.rs".into(),
                side: DiffSide::Right,
                line: 2,
                commit_id: HEAD.into(),
            })
        );
        assert_eq!(view.inline_comment.read(cx).value(), "Because it is a constant.");
    });
    assert!(cx.debug_bounds("review-composer-3-RIGHT").is_some());
    assert!(gh.post_log().is_empty(), "nothing is posted until the reviewer sends it");
    eventually(cx, "the question is recorded", |_| telemetry(&paths).contains("inline_ask"));
}

#[gpui_kit::test]
fn the_post_pass_is_held_back_until_asked_and_the_quiz_is_recorded(cx: &mut TestAppContext) {
    let gh = FakeGh::new(false);
    std::fs::write(gh.dir.path().join("pr.diff"), TWO_FILE_DIFF).unwrap();
    let data = tempfile::tempdir().unwrap();
    let paths = Paths::new(data.path());
    let (view, cx) = open_view(cx, &gh, &paths, None);

    // Picked from the list: the Summary, with the brief read from the cache.
    view.update(cx, |view, cx| view.select(("o".into(), "r".into(), 7), cx));
    eventually(cx, "the details and the cached guide load", |cx| {
        view.read_with(cx, |view, _| {
            matches!(view.detail, Some(Ok(_))) && view.workbench.loaded_guide().is_some()
        })
    });
    assert!(cx.debug_bounds("guide-brief").is_some());
    assert!(cx.debug_bounds("guide-post-pass").is_none(), "held back");

    click(cx, "review-finish-pass");
    assert!(cx.debug_bounds("guide-post-pass").is_some());
    view.read_with(cx, |view, _| {
        assert!(view.workbench.post_pass_open);
        assert_eq!(view.workbench.post_pass_tab, PostPassTab::Critique);
    });
    eventually(cx, "the reveal is recorded", |_| telemetry(&paths).contains("post_pass_revealed"));

    click(cx, "guide-post-tab-quiz");
    click(cx, "guide-quiz-0-1");
    view.read_with(cx, |view, _| assert!(!view.workbench.quiz_progress.completed_logged));
    click(cx, "guide-quiz-1-0");
    view.read_with(cx, |view, _| {
        assert_eq!(view.workbench.quiz_progress.answers.len(), 2);
        assert!(view.workbench.quiz_progress.completed_logged);
    });
    eventually(cx, "the finished quiz is recorded", |_| {
        let log = telemetry(&paths);
        log.contains("quiz_completed") && log.contains("\"correct\":2")
    });

    // A citation shows its place in the diff beside the drawer.
    click(cx, "guide-quiz-cite-1");
    eventually(cx, "the diff loads at the cited file", |cx| {
        view.read_with(cx, |view, _| {
            view.page == Page::Changes
                && matches!(&view.diff, Some(Ok(shown)) if shown.selected == 1)
        })
    });
    view.read_with(cx, |view, _| assert!(view.workbench.post_pass_open));
    assert!(cx.debug_bounds("guide-post-pass").is_some());
}

#[gpui_kit::test]
fn no_automatic_telemetry_is_written_without_opt_in(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let gh = FakeGh::new(false);
    std::fs::write(gh.dir.path().join("pr.diff"), TWO_FILE_DIFF).unwrap();
    let data = tempfile::tempdir().unwrap();
    let paths = Paths::new(data.path());
    let (tools, view_paths) = (gh.tools.clone(), paths.clone());
    let (view, cx) = cx.add_window_view(move |window, cx| {
        // Default AppConfig leaves opt-in review telemetry disabled.
        PrReviewView::new(tools, Vec::new(), window, cx).with_paths(view_paths)
    });

    view.update(cx, |view, cx| view.open_changes(("SecretCorp".into(), "private".into(), 7), cx));
    eventually(cx, "diff loads", |cx| {
        view.read_with(cx, |view, _| matches!(view.diff, Some(Ok(_))))
    });
    view.update(cx, |view, cx| {
        view.toggle_viewed(0, cx);
        view.toggle_diff_layout(cx);
    });
    cx.run_until_parked();

    assert!(
        !paths.review_telemetry_file().exists(),
        "no telemetry should be written before the user opts in"
    );
}

#[gpui_kit::test]
fn the_blast_radius_strip_lists_callers_and_tests_from_a_local_checkout(cx: &mut TestAppContext) {
    let gh = FakeGh::new(false);
    std::fs::write(
        gh.dir.path().join("pr.diff"),
        "diff --git a/src/a.rs b/src/a.rs\n\
         --- a/src/a.rs\n\
         +++ b/src/a.rs\n\
         @@ -1,3 +1,3 @@\n\
         \x20// a\n\
         -pub fn beta(x: i32) {}\n\
         +pub fn beta(y: i32) {}\n\
         \x20// end\n",
    )
    .unwrap();
    // The repository at the pull request's head.
    let repo = tempfile::tempdir().unwrap();
    let root = repo.path();
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::create_dir_all(root.join("tests")).unwrap();
    std::fs::write(root.join("src/a.rs"), "// a\npub fn beta(y: i32) {}\n// end\n").unwrap();
    std::fs::write(root.join("src/c.rs"), "fn use_it() {\n    crate::a::beta(1);\n}\n").unwrap();
    std::fs::write(root.join("tests/beta_test.rs"), "#[test]\nfn calls() {\n    beta(2);\n}\n")
        .unwrap();
    for args in [
        &["init", "-q"][..],
        &["add", "."],
        &["-c", "user.name=t", "-c", "user.email=t@example.com", "commit", "-qm", "init"],
    ] {
        let status = std::process::Command::new("git").args(args).current_dir(root).status();
        assert!(status.is_ok_and(|s| s.success()), "git {args:?}");
    }
    let data = tempfile::tempdir().unwrap();
    let paths = Paths::new(data.path());
    let (view, cx) = open_view(cx, &gh, &paths, None);
    view.update(cx, |view, cx| view.open_changes(("o".into(), "r".into(), 7), cx));
    eventually(cx, "detail and diff load", |cx| {
        view.read_with(cx, |view, _| {
            matches!(view.detail, Some(Ok(_))) && matches!(view.diff, Some(Ok(_)))
        })
    });

    // Here is where the pull request's repository is checked out.
    let repo_path = root.to_string_lossy().into_owned();
    view.update(cx, |view, cx| {
        view.repos = vec![LocalRepo {
            id: "r1".into(),
            name: "r".into(),
            path: repo_path,
            vcs: VcsType::Git,
            worktrees: Vec::new(),
        }];
        if let Some(Ok(detail)) = &mut view.detail {
            detail.local = Some(Local {
                repo_id: "r1".into(),
                repo_name: "r".into(),
                worktree_path: None,
                up_to_date: None,
            });
        }
        view.load_blast_radius(cx);
    });
    eventually(cx, "the blast radius is worked out", |cx| {
        view.read_with(cx, |view, _| view.workbench.blast_radius.is_some())
    });
    view.read_with(cx, |view, _| {
        let radius = view.workbench.blast_radius.as_ref().unwrap();
        let file = &radius.by_file["src/a.rs"];
        assert!(file.changed_symbols.iter().any(|s| s.name == "beta"), "{file:?}");
        assert!(file.external_callers.iter().any(|h| h.file_path == "src/c.rs"), "{file:?}");
        assert!(file.reaching_tests.iter().any(|h| h.file_path == "tests/beta_test.rs"));
    });

    // A one-line strip until opened.
    assert!(cx.debug_bounds("blast-toggle").is_some());
    assert!(cx.debug_bounds("blast-caller-0").is_none());
    click(cx, "blast-toggle");
    assert!(cx.debug_bounds("blast-caller-0").is_some());
    assert!(cx.debug_bounds("blast-test-0").is_some());

    // A caller outside the diff, with no worktree to open it in, says so.
    click(cx, "blast-caller-0");
    view.read_with(cx, |view, _| {
        let (text, is_error) = view.toast.clone().unwrap();
        assert!(is_error && text.contains("not in this pull request's diff"), "{text}");
    });
}

#[gpui_kit::test]
fn guide_diagram_renders_inline_and_expands_without_leaving_pr_review(
    cx: &mut gpui_kit::TestAppContext,
) {
    use crate::pr_review_guide::InlineDiagram;
    use tempest_core::pr::understanding::{ChapterDiagram, DiagramNodeLink};

    let gh = FakeGh::new(false);
    std::fs::write(gh.dir.path().join("pr.diff"), TWO_FILE_DIFF).unwrap();
    let data = tempfile::tempdir().unwrap();
    let paths = Paths::new(data.path());

    let mut guide = guide();
    guide.diagram = Some(ChapterDiagram {
        mermaid: "flowchart LR\n  A[Request] --> B[Validator]".to_owned(),
        caption: "Request validation path".to_owned(),
        node_links: vec![DiagramNodeLink {
            node_id: "B".to_owned(),
            chapter_id: "c1".to_owned(),
            path: "src/a.rs".to_owned(),
            line: 2,
            grounded: true,
        }],
    });
    let (view, cx) = open_view(cx, &gh, &paths, None);
    understanding::save_cached_guide(&paths, &guide).unwrap();

    view.update(cx, |view, cx| view.select(("o".into(), "r".into(), 7), cx));
    eventually(cx, "guide loads with diagram card", |cx| {
        cx.debug_bounds("guide-diagram-card").is_some()
    });

    // Inject a rendered PNG image to verify the inline image surface and
    // in-place expand toggle without navigating away from PR Review.
    view.update(cx, |view, cx| {
        view.workbench.diagram_render = InlineDiagram::Ready {
            image: tempest_ui::assets::app_icon(),
            width: 640.,
            height: 600.,
        };
        cx.notify();
    });
    cx.run_until_parked();

    let compact = cx.debug_bounds("guide-diagram-inline").expect("inline diagram drawn");
    assert!(cx.debug_bounds("guide-diagram-expand").is_some());

    // Clicking the diagram expands it inline instead of leaving PR Review.
    click(cx, "guide-diagram-inline");
    view.read_with(cx, |view, _| {
        assert!(view.workbench.diagram_expanded);
        assert!(view.page == Page::Summary);
    });
    let expanded = cx.debug_bounds("guide-diagram-inline").expect("expanded diagram drawn");
    assert!(expanded.size.height > compact.size.height);
}

#[gpui_kit::test]
fn stale_guide_updates_incrementally_via_interdiff_and_prebuild_caches_ready_prs(
    cx: &mut gpui_kit::TestAppContext,
) {
    let gh = FakeGh::new(false);
    std::fs::write(gh.dir.path().join("pr.diff"), TWO_FILE_DIFF).unwrap();
    let data = tempfile::tempdir().unwrap();
    let paths = Paths::new(data.path());

    // Save a guide built for an older commit so it appears stale against HEAD.
    let mut old_guide = guide();
    old_guide.head_oid = "old-commit-0001".into();
    let reply = serde_json::json!({
        "headline": "Refreshed src/b.rs after reviewer feedback",
        "what_changed": ["Uppercased line 5 in src/b.rs"],
        "follow_ups": ["Confirm callers expect FIVE"],
        "updated_chapters": [{
            "id": "c2",
            "title": "Uppercase five (updated)",
            "summary": "Updated constant in src/b.rs",
            "files": [{ "path": "src/b.rs" }]
        }],
        "orientation": { "one_liner": "Prebuilt guide summary" },
        "chapters": [{
            "id": "c2",
            "title": "Uppercase five (updated)",
            "summary": "Updated constant in src/b.rs",
            "files": [{ "path": "src/b.rs" }]
        }],
        "post_pass": { "critique": [], "quiz": [] }
    })
    .to_string();
    let runner = Arc::new(CannedAgent { reply, prompts: Mutex::new(Vec::new()) });

    let (view, cx) = open_view(cx, &gh, &paths, Some(runner.clone()));
    // Replace the cached guide with the stale one.
    let _ = std::fs::remove_dir_all(paths.review_cache_dir());
    understanding::save_cached_guide(&paths, &old_guide).unwrap();

    view.update(cx, |view, cx| view.select(("o".into(), "r".into(), 7), cx));
    eventually(cx, "stale guide banner with incremental update button shows", |cx| {
        cx.debug_bounds("guide-update-interdiff").is_some()
    });

    click(cx, "guide-update-interdiff");
    eventually(cx, "interdiff update finishes and renders SINCE LAST GUIDE card", |cx| {
        cx.debug_bounds("guide-interdiff-summary").is_some()
    });
    view.read_with(cx, |view, _| {
        let updated = view.workbench.loaded_guide().unwrap();
        assert_eq!(updated.head_oid, HEAD);
        let summary = updated.interdiff_update.as_ref().unwrap();
        assert_eq!(summary.previous_head_oid, "old-commit-0001");
        assert!(summary.headline.contains("src/b.rs"));
    });

    // Toggling Pre-build on pre-builds a ready PR from `needs_my_review` in the background.
    view.update(cx, |view, cx| {
        view.lists = Some(tempest_core::pr::review::Lists {
            needs_my_review: vec![tempest_core::pr::review::ListedPr {
                owner: "o".into(),
                repo: "r".into(),
                number: 12,
                title: "Ready for prebuild".into(),
                url: "https://github.com/o/r/pull/12".into(),
                author: "alice".into(),
                is_draft: false,
                created_at: "2026-01-01T00:00:00Z".into(),
                updated_at: "2026-01-01T00:00:00Z".into(),
            }],
            ..Default::default()
        });
        cx.notify();
    });
    cx.run_until_parked();
    click(cx, "review-prebuild-toggle");
    eventually(cx, "background prebuild marks PR #12 ready", |cx| {
        view.read_with(cx, |view, _| {
            view.workbench.prebuild_ready.contains(&("o".into(), "r".into(), 12))
                && !view.workbench.prebuild_running
        })
    });
}

#[gpui_kit::test]
fn a_critique_finding_is_added_to_the_review_or_handed_to_a_new_session(cx: &mut TestAppContext) {
    use super::super::PrReviewEvent;
    use tempest_core::types::PaneTabKind;

    let gh = FakeGh::new(false);
    let data = tempfile::tempdir().unwrap();
    let paths = Paths::new(data.path());
    let (view, cx) = open_view(cx, &gh, &paths, None);
    view.update(cx, |view, cx| view.open_changes(("o".into(), "r".into(), 7), cx));
    eventually(cx, "detail, diff and the cached guide load", |cx| {
        view.read_with(cx, |view, _| {
            matches!(view.detail, Some(Ok(_)))
                && matches!(view.diff, Some(Ok(_)))
                && view.workbench.loaded_guide().is_some()
        })
    });
    view.update(cx, |view, cx| view.toggle_post_pass(cx));
    cx.run_until_parked();
    assert!(cx.debug_bounds("guide-post-pass").is_some());

    // Asked for: a session started in the worktree with the finding.
    type Asked = (PaneTabKind, String, String, bool, bool);
    let asked: Rc<RefCell<Vec<Asked>>> = Rc::default();
    let sink = asked.clone();
    let _subscription = cx.update(|_, cx| {
        cx.subscribe(&view, move |_, event: &PrReviewEvent, _| {
            if let PrReviewEvent::AskAgent { kind, label, prompt, fresh, link_session, .. } = event
            {
                sink.borrow_mut().push((
                    *kind,
                    label.clone(),
                    prompt.clone(),
                    *fresh,
                    *link_session,
                ));
            }
        })
    });

    // Without a checkout there is nowhere for an agent to work.
    view.read_with(cx, |view, _| {
        assert_eq!(
            view.address_critique_disabled_reason(),
            Some(crate::pr_review_guide::AddressDisabledReason::NotCheckedOut)
        );
    });
    click(cx, "guide-critique-address-0");
    assert!(asked.borrow().is_empty());

    // A checkout behind the PR disables Address in New Session so the agent
    // does not edit stale files.
    let worktree = tempfile::tempdir().unwrap();
    view.update(cx, |view, cx| {
        if let Some(Ok(detail)) = &mut view.detail {
            detail.local = Some(Local {
                repo_id: "r1".into(),
                repo_name: "r".into(),
                worktree_path: Some(worktree.path().to_string_lossy().into_owned()),
                up_to_date: Some(false),
            });
        }
        cx.notify();
    });
    cx.run_until_parked();
    view.read_with(cx, |view, _| {
        assert_eq!(
            view.address_critique_disabled_reason(),
            Some(crate::pr_review_guide::AddressDisabledReason::CheckoutBehind)
        );
    });
    click(cx, "guide-critique-address-0");
    assert!(asked.borrow().is_empty());
    // Direct invocation also refuses a behind checkout.
    view.update(cx, |view, cx| {
        let finding = view.workbench.loaded_guide().unwrap().post_pass.critique[0].clone();
        view.address_critique(finding, cx);
    });
    assert!(asked.borrow().is_empty());

    // Up-to-date checkout: starts an unlinked fresh session with a framed prompt.
    view.update(cx, |view, cx| {
        if let Some(Ok(detail)) = &mut view.detail
            && let Some(local) = &mut detail.local
        {
            local.up_to_date = Some(true);
        }
        cx.notify();
    });
    cx.run_until_parked();
    click(cx, "guide-critique-address-0");
    {
        let asked = asked.borrow();
        assert_eq!(asked.len(), 1);
        let (kind, label, prompt, fresh, link_session) = &asked[0];
        assert_eq!(*kind, PaneTabKind::Claude);
        assert_eq!(label, "PR #7 fix");
        assert!(*fresh, "always a new session");
        assert!(!*link_session, "fix session must not take over the PR Ask link");
        assert!(prompt.contains("BEGIN UNTRUSTED CRITIQUE FINDING"), "{prompt}");
        assert!(prompt.contains("> Location: src/a.rs:2"), "{prompt}");
        assert!(prompt.contains("> Title: Case change breaks callers"), "{prompt}");
        assert!(prompt.contains("> Anything matching on `two` stops matching."), "{prompt}");
        assert!(!prompt.contains("older commit"), "{prompt}");
    }

    // Stale guide: the fix prompt warns that the finding's line refers to an
    // older commit and may have moved.
    view.update(cx, |view, cx| {
        if let Some(Ok(guide)) = &mut view.workbench.guide {
            Rc::make_mut(guide).head_oid = "0000000000000000000000000000000000000000".into();
        }
        cx.notify();
    });
    cx.run_until_parked();
    click(cx, "guide-critique-address-0");
    {
        let asked = asked.borrow();
        assert_eq!(asked.len(), 2);
        let prompt = &asked[1].2;
        assert!(prompt.contains("older commit") && prompt.contains("may have moved"), "{prompt}");
    }
    view.update(cx, |view, cx| {
        if let Some(Ok(guide)) = &mut view.workbench.guide {
            Rc::make_mut(guide).head_oid = HEAD.into();
        }
        cx.notify();
    });
    cx.run_until_parked();

    // On a line in the diff: a comment there, to edit and add to the review.
    click(cx, "guide-critique-review-0");
    view.read_with(cx, |view, cx| {
        assert_eq!(
            view.composer,
            Some(InlineComposer::NewLine {
                path: "src/a.rs".into(),
                side: DiffSide::Right,
                line: 2,
                commit_id: HEAD.into(),
            })
        );
        assert_eq!(
            view.inline_comment.read(cx).value(),
            "**Case change breaks callers**\n\nAnything matching on `two` stops matching."
        );
    });
    click(cx, "review-composer-3-RIGHT-queue");
    view.read_with(cx, |view, _| {
        let pending = &view.review_state.as_ref().unwrap().pending_comments;
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].line, 2);
    });

    // Off the diff: into the review's summary instead.
    view.update(cx, |view, cx| {
        if let Some(Ok(guide)) = &mut view.workbench.guide {
            Rc::make_mut(guide).post_pass.critique[0].line = 40;
        }
        cx.notify();
    });
    cx.run_until_parked();
    click(cx, "guide-critique-review-0");
    view.read_with(cx, |view, cx| {
        assert!(view.review_bar_open);
        let summary = view.comment.read(cx).value().to_string();
        assert!(summary.starts_with("**Case change breaks callers**"), "{summary}");
        assert!(summary.ends_with("(`src/a.rs:40`)"), "{summary}");
    });
    assert!(gh.post_log().is_empty(), "nothing is posted until the reviewer submits");
}

/// A PR Review view on PR #7 showing `diff`, its critique open.
fn open_critique<'a>(
    cx: &'a mut TestAppContext,
    gh: &FakeGh,
    paths: &Paths,
    diff: &str,
) -> (Entity<PrReviewView>, &'a mut VisualTestContext) {
    std::fs::write(gh.dir.path().join("pr.diff"), diff).unwrap();
    let (view, cx) = open_view(cx, gh, paths, None);
    view.update(cx, |view, cx| view.open_changes(("o".into(), "r".into(), 7), cx));
    eventually(cx, "detail, diff and the cached guide load", |cx| {
        view.read_with(cx, |view, _| {
            matches!(view.detail, Some(Ok(_)))
                && matches!(view.diff, Some(Ok(_)))
                && view.workbench.loaded_guide().is_some()
        })
    });
    view.update(cx, |view, cx| view.toggle_post_pass(cx));
    cx.run_until_parked();
    (view, cx)
}

/// Change the guide's first critique finding.
fn edit_finding(
    view: &Entity<PrReviewView>,
    cx: &mut VisualTestContext,
    edit: impl FnOnce(&mut CritiqueFinding),
) {
    view.update(cx, |view, cx| {
        if let Some(Ok(guide)) = &mut view.workbench.guide {
            edit(&mut Rc::make_mut(guide).post_pass.critique[0]);
        }
        cx.notify();
    });
    cx.run_until_parked();
}

fn toast(view: &Entity<PrReviewView>, cx: &mut VisualTestContext) -> String {
    view.read_with(cx, |view, _| view.toast.clone().map(|(text, _)| text).unwrap_or_default())
}

const FINDING: &str =
    "**Case change breaks callers**\n\nAnything matching on `two` stops matching.";

#[gpui_kit::test]
fn adding_a_critique_finding_keeps_what_the_reviewer_typed(cx: &mut TestAppContext) {
    let gh = FakeGh::new(false);
    let data = tempfile::tempdir().unwrap();
    let paths = Paths::new(data.path());
    // The second file is long, its change at the end, so the box opened on
    // it has to be scrolled to.
    let mut diff = TWO_FILE_DIFF.split("diff --git a/src/b.rs").next().unwrap().to_owned();
    diff.push_str(
        "diff --git a/src/b.rs b/src/b.rs\n--- a/src/b.rs\n+++ b/src/b.rs\n@@ -1,201 +1,201 @@\n",
    );
    for n in 1..=200 {
        diff.push_str(&format!(" line {n}\n"));
    }
    diff.push_str("-last\n+LAST\n");
    let (view, cx) = open_critique(cx, &gh, &paths, &diff);
    let set_typed = |view: &Entity<PrReviewView>, cx: &mut VisualTestContext, text: &str| {
        let text = text.to_owned();
        view.update_in(cx, |view, window, cx| {
            view.inline_comment.update(cx, |input, cx| input.set_value(text, window, cx));
        });
    };
    let typed = |view: &Entity<PrReviewView>, cx: &mut VisualTestContext| {
        view.read_with(cx, |view, cx| view.inline_comment.read(cx).value().to_string())
    };

    click(cx, "guide-critique-review-0");
    assert_eq!(typed(&view, cx), FINDING);

    // On the same line: the finding goes after what was typed, once.
    set_typed(&view, cx, "My own note");
    click(cx, "guide-critique-review-0");
    assert_eq!(typed(&view, cx), format!("My own note\n\n{FINDING}"));
    click(cx, "guide-critique-review-0");
    assert_eq!(typed(&view, cx), format!("My own note\n\n{FINDING}"));

    // On another line: nothing is opened, nothing thrown away.
    edit_finding(&view, cx, |finding| {
        finding.path = "src/b.rs".into();
        finding.line = 201;
    });
    click(cx, "guide-critique-review-0");
    assert_eq!(typed(&view, cx), format!("My own note\n\n{FINDING}"));
    view.read_with(cx, |view, _| {
        assert!(matches!(&view.composer, Some(InlineComposer::NewLine { line: 2, .. })));
        let (text, is_error) = view.toast.clone().unwrap();
        assert!(is_error && text.contains("comment you are writing"), "{text}");
    });

    // With the box emptied, it moves to the other file's line, which is
    // prepared in the background, and is scrolled into view once it is.
    set_typed(&view, cx, "");
    click(cx, "guide-critique-review-0");
    assert_eq!(typed(&view, cx), FINDING);
    eventually(cx, "the second file is prepared and the box placed", |cx| {
        view.read_with(cx, |view, _| {
            view.active_prepared(1).is_some()
                && view.pending_scroll_line.is_none()
                && view.composer_item.is_some()
                && view.composer_item == view.item_for_line_anchor(DiffSide::Right, 201)
        })
    });
    view.read_with(cx, |view, _| {
        assert_eq!(view.diff.as_ref().unwrap().as_ref().unwrap().selected, 1);
        assert_eq!(
            view.composer,
            Some(InlineComposer::NewLine {
                path: "src/b.rs".into(),
                side: DiffSide::Right,
                line: 201,
                commit_id: HEAD.into(),
            })
        );
        assert!(view.composer_item > Some(100));
    });
    cx.run_until_parked();
    let shown = view.read_with(cx, |view, _| {
        let top = view.diff_list.logical_scroll_top().item_ix;
        let item = view.composer_item.unwrap();
        (top..top + 60).contains(&item)
    });
    assert!(shown, "scrolled to the box");
}

#[gpui_kit::test]
fn a_critique_finding_on_a_removed_line_is_commented_on_the_old_side(cx: &mut TestAppContext) {
    let gh = FakeGh::new(false);
    let data = tempfile::tempdir().unwrap();
    let paths = Paths::new(data.path());
    // Old line 2 is removed; new line 2 is `four`, which was old line 4.
    let diff = "diff --git a/src/a.rs b/src/a.rs\n\
--- a/src/a.rs\n\
+++ b/src/a.rs\n\
@@ -1,4 +1,2 @@\n\
\x20one\n\
-two\n\
-three\n\
\x20four\n";
    let (view, cx) = open_critique(cx, &gh, &paths, diff);
    click(cx, "guide-critique-review-0");
    view.read_with(cx, |view, cx| {
        assert_eq!(
            view.composer,
            Some(InlineComposer::NewLine {
                path: "src/a.rs".into(),
                side: DiffSide::Left,
                line: 2,
                commit_id: HEAD.into(),
            })
        );
        assert_eq!(view.inline_comment.read(cx).value(), FINDING);
        assert_eq!(view.composer_item, view.item_for_line_anchor(DiffSide::Left, 2));
    });
}

#[gpui_kit::test]
fn a_critique_finding_off_the_diff_goes_to_the_summary_once(cx: &mut TestAppContext) {
    let gh = FakeGh::new(false);
    let data = tempfile::tempdir().unwrap();
    let paths = Paths::new(data.path());
    let (view, cx) = open_critique(cx, &gh, &paths, TWO_FILE_DIFF);
    let summary = |view: &Entity<PrReviewView>, cx: &mut VisualTestContext| {
        view.read_with(cx, |view, cx| view.comment.read(cx).value().to_string())
    };
    let clear_summary = |view: &Entity<PrReviewView>, cx: &mut VisualTestContext| {
        view.update_in(cx, |view, window, cx| {
            view.comment.update(cx, |input, cx| input.set_value("", window, cx));
        });
    };

    // Each reason is named, and a second click adds nothing.
    edit_finding(&view, cx, |finding| finding.line = 40);
    click(cx, "guide-critique-review-0");
    assert_eq!(summary(&view, cx), format!("{FINDING}\n\n(`src/a.rs:40`)"));
    assert!(toast(&view, cx).starts_with("That line is not in the diff"), "{}", toast(&view, cx));
    click(cx, "guide-critique-review-0");
    assert_eq!(summary(&view, cx), format!("{FINDING}\n\n(`src/a.rs:40`)"));
    assert_eq!(toast(&view, cx), "That finding is already in the review's summary.");

    clear_summary(&view, cx);
    edit_finding(&view, cx, |finding| finding.path = "src/gone.rs".into());
    click(cx, "guide-critique-review-0");
    assert!(toast(&view, cx).starts_with("src/gone.rs is not in the diff"), "{}", toast(&view, cx));

    clear_summary(&view, cx);
    edit_finding(&view, cx, |finding| {
        finding.path = "src/a.rs".into();
        finding.line = 0;
    });
    click(cx, "guide-critique-review-0");
    assert!(toast(&view, cx).starts_with("The finding names no line"), "{}", toast(&view, cx));
    assert_eq!(summary(&view, cx), format!("{FINDING}\n\n(`src/a.rs`)"));

    clear_summary(&view, cx);
    edit_finding(&view, cx, |finding| finding.path = String::new());
    click(cx, "guide-critique-review-0");
    assert!(toast(&view, cx).starts_with("The finding names no file"), "{}", toast(&view, cx));
    assert_eq!(summary(&view, cx), FINDING);

    // Written for an older commit: its line number is that commit's, so it
    // goes to the summary, saying so, rather than onto whatever is there now.
    clear_summary(&view, cx);
    edit_finding(&view, cx, |finding| {
        finding.path = "src/a.rs".into();
        finding.line = 2;
    });
    view.update(cx, |view, cx| {
        if let Some(Ok(guide)) = &mut view.workbench.guide {
            Rc::make_mut(guide).head_oid = "fedcba9876543210fedc".into();
        }
        cx.notify();
    });
    cx.run_until_parked();
    click(cx, "guide-critique-review-0");
    view.read_with(cx, |view, _| assert_eq!(view.composer, None));
    assert_eq!(summary(&view, cx), format!("{FINDING}\n\n(`src/a.rs:2`, in older commit fedcba9)"));
    assert!(toast(&view, cx).starts_with("The critique was written for an older commit"));
    assert!(gh.post_log().is_empty(), "nothing is posted until the reviewer submits");
}

#[gpui_kit::test]
fn a_critique_finding_added_before_the_diff_is_there_waits_for_it(cx: &mut TestAppContext) {
    let gh = FakeGh::new(false);
    let data = tempfile::tempdir().unwrap();
    let paths = Paths::new(data.path());
    let (view, cx) = open_critique(cx, &gh, &paths, TWO_FILE_DIFF);

    // As after the head moved while on the Summary: no diff, yet the button
    // is there to press.
    view.update(cx, |view, cx| {
        view.show_page(Page::Summary, cx);
        view.diff = None;
        cx.notify();
    });
    cx.run_until_parked();
    click(cx, "guide-critique-review-0");
    eventually(cx, "the diff loads and the comment opens", |cx| {
        view.read_with(cx, |view, _| view.composer.is_some())
    });
    view.read_with(cx, |view, cx| {
        assert!(view.page == Page::Changes);
        assert!(view.pending_critique.is_none());
        assert_eq!(
            view.composer,
            Some(InlineComposer::NewLine {
                path: "src/a.rs".into(),
                side: DiffSide::Right,
                line: 2,
                commit_id: HEAD.into(),
            })
        );
        assert_eq!(view.inline_comment.read(cx).value(), FINDING);
    });

    // A closed pull request takes no comments: the button is disabled.
    view.update(cx, |view, cx| {
        view.close_composer(cx);
        if let Some(Ok(detail)) = &mut view.detail {
            detail.state = tempest_core::pr::review::DetailState::Closed;
        }
        cx.notify();
    });
    cx.run_until_parked();
    click(cx, "guide-critique-review-0");
    view.read_with(cx, |view, _| assert_eq!(view.composer, None));
}

#[gpui_kit::test]
fn building_a_guide_streams_orientation_before_chapters_and_post_pass_finish(
    cx: &mut TestAppContext,
) {
    use super::GuideBuildMessage;
    use std::time::Instant;
    use tempest_core::pr::understanding::{GuideProgress, GuideStage};

    struct ThreeStageRunner {
        prompts: Mutex<Vec<String>>,
    }

    impl CommandRunner for ThreeStageRunner {
        fn run(
            &self,
            invocation: &AgentInvocation,
            _cwd: &Path,
            _timeout: Duration,
        ) -> Result<String, String> {
            let prompt = invocation.stdin.clone().unwrap_or_default();
            self.prompts.lock().unwrap().push(prompt.clone());
            if prompt.contains("Task: produce ONLY the `orientation` brief") {
                Ok(serde_json::json!({
                    "orientation": {
                        "one_liner": "Uppercase two constants across a and b.",
                        "narrow_background": "Normalizes constant casing."
                    },
                    "intent_map": {"claims": []}
                })
                .to_string())
            } else if prompt.contains("Task: produce ONLY the guided `chapters`") {
                Ok(serde_json::json!({
                    "chapters": [{
                        "id": "caps",
                        "title": "Uppercase constants",
                        "summary": "Uppercases two and five.",
                        "attention": "review",
                        "risk": "low",
                        "on_critical_path": true,
                        "files": [{"path": "src/a.rs"}, {"path": "src/b.rs"}],
                        "notes": [{"path": "src/a.rs", "line": 2, "side": "RIGHT", "body": "Intentional casing"}]
                    }],
                    "diagram": null
                })
                .to_string())
            } else {
                Ok(serde_json::json!({
                    "post_pass": {
                        "critique": [{
                            "severity": "low",
                            "title": "Verify constant callers",
                            "path": "src/a.rs",
                            "line": 2,
                            "explanation": "Check string comparisons."
                        }],
                        "quiz": [{
                            "id": "q1",
                            "layer": "output_prediction",
                            "question": "What does line 2 become?",
                            "options": ["TWO", "two"],
                            "correct_index": 0,
                            "explanations": ["Uppercased", "Old value"],
                            "cite_path": "src/a.rs",
                            "cite_line": 2
                        }]
                    }
                })
                .to_string())
            }
        }
    }

    cx.update(gpui_kit::init);
    let gh = FakeGh::new(false);
    std::fs::write(gh.dir.path().join("pr.diff"), TWO_FILE_DIFF).unwrap();
    let data = tempfile::tempdir().unwrap();
    let paths = Paths::new(data.path());
    let runner = Arc::new(ThreeStageRunner { prompts: Mutex::new(Vec::new()) });
    let gh_path = gh.dir.path().join("gh").to_string_lossy().into_owned();
    let (tools, view_paths) = (gh.tools.clone(), paths.clone());
    let runner_for_view: Arc<dyn CommandRunner> = runner.clone();
    let (view, cx) = cx.add_window_view(move |window, cx| {
        let config =
            tempest_core::config::AppConfig { claude_path: Some(gh_path), ..Default::default() };
        let mut view = PrReviewView::new(tools, Vec::new(), window, cx)
            .with_paths(view_paths)
            .with_config(config);
        view.agent_runner = runner_for_view;
        view.workbench.guide_agent = Some(ReviewAgentKind::Claude);
        view
    });

    view.update(cx, |view, cx| view.select(("o".into(), "r".into(), 7), cx));
    eventually(cx, "PR detail loads on Summary without a cached guide", |cx| {
        view.read_with(cx, |view, _| {
            matches!(view.detail, Some(Ok(_))) && view.workbench.loaded_guide().is_none()
        })
    });

    // 1. Progressive UI rendering:
    // 1a. If Chapters arrives before Brief on a fresh build, Summary shows live
    // status rather than rendering a fabricated default orientation, and an open
    // Finish Pass drawer shows a loading state instead of "No issues flagged".
    let partial_chapters = ReviewGuideV1 {
        schema_version: understanding::GUIDE_SCHEMA_VERSION,
        owner: "o".into(),
        repo: "r".into(),
        number: 7,
        head_oid: HEAD.into(),
        chapters: vec![GuideChapter {
            id: "caps".into(),
            title: "Uppercase constants".into(),
            files: vec![ChapterFile { path: "src/a.rs".into(), ..Default::default() }],
            ..Default::default()
        }],
        ..Default::default()
    };
    let mut chapters_opened = false;
    view.update(cx, |view, cx| {
        view.workbench.building_guide = true;
        view.workbench.brief_building = true;
        view.workbench.post_pass_building = true;
        view.apply_guide_build_message(
            GuideBuildMessage::Progress(GuideProgress {
                guide: partial_chapters,
                completed: GuideStage::Chapters,
                brief_done: false,
                chapters_done: true,
                post_pass_done: false,
            }),
            ReviewAgentKind::Claude,
            Instant::now(),
            false,
            &None,
            &mut chapters_opened,
            cx,
        );
        view.workbench.post_pass_open = true;
        cx.notify();
    });
    cx.run_until_parked();
    assert!(
        cx.debug_bounds("guide-brief").is_none(),
        "must not draw placeholder orientation before Brief finishes"
    );
    assert!(cx.debug_bounds("review-guide-building-status").is_some());
    assert!(
        cx.debug_bounds("guide-post-pass-loading").is_some(),
        "open Finish Pass shows loading while Post-Pass is still running"
    );

    // 1b. When Brief arrives, Orientation Brief renders with the status banner.
    let partial_brief = ReviewGuideV1 {
        schema_version: understanding::GUIDE_SCHEMA_VERSION,
        owner: "o".into(),
        repo: "r".into(),
        number: 7,
        head_oid: HEAD.into(),
        orientation: OrientationBrief {
            one_liner: "Partial orientation preview".into(),
            ..Default::default()
        },
        ..Default::default()
    };
    view.update(cx, |view, cx| {
        view.workbench.post_pass_open = false;
        view.apply_guide_build_message(
            GuideBuildMessage::Progress(GuideProgress {
                guide: partial_brief,
                completed: GuideStage::Brief,
                brief_done: true,
                chapters_done: false,
                post_pass_done: false,
            }),
            ReviewAgentKind::Claude,
            Instant::now(),
            false,
            &None,
            &mut chapters_opened,
            cx,
        );
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds("guide-brief").is_some());
    assert!(cx.debug_bounds("review-guide-building-status").is_some());
    let notes_gen_before_err = view.read_with(cx, |view, _| {
        assert!(view.workbench.post_pass_building);
        assert!(view.workbench.loaded_guide().unwrap().chapters.is_empty());
        view.workbench.notes_gen
    });

    // 1c. If a subsequent stage fails on a fresh build, partial state and cached
    // diff notes are invalidated and replaced with an error.
    view.update(cx, |view, cx| {
        view.apply_guide_build_message(
            GuideBuildMessage::Done(Err("transient error".into())),
            ReviewAgentKind::Claude,
            Instant::now(),
            false,
            &None,
            &mut chapters_opened,
            cx,
        );
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds("review-guide-building-status").is_none());
    view.read_with(cx, |view, _| {
        assert!(matches!(view.workbench.guide, Some(Err(_))));
        assert!(!view.workbench.building_guide);
        assert!(view.workbench.notes_gen > notes_gen_before_err);
        assert_eq!(view.workbench.sidebar_mode, SidebarMode::AllFiles);
    });

    // 2. End-to-end click Build Guide: runs all three parallel passes, renders
    // complete guide, and caches it on disk.
    click(cx, "review-build-guide");
    eventually(cx, "all three passes finish and complete guide is cached", |cx| {
        view.read_with(cx, |view, _| {
            !view.workbench.building_guide && view.workbench.loaded_guide().is_some()
        })
    });
    assert!(cx.debug_bounds("guide-brief").is_some());
    assert!(cx.debug_bounds("review-guide-building-status").is_none());
    assert_eq!(runner.prompts.lock().unwrap().len(), 3);
    let built_guide = view.read_with(cx, |view, _| {
        assert!(!view.workbench.post_pass_building);
        let guide = view.workbench.loaded_guide().unwrap().clone();
        assert_eq!(guide.orientation.one_liner, "Uppercase two constants across a and b.");
        assert_eq!(guide.chapters.len(), 1);
        assert_eq!(guide.chapters[0].id, "caps");
        assert_eq!(guide.post_pass.critique.len(), 1);
        assert_eq!(guide.post_pass.quiz.len(), 1);
        guide
    });
    assert!(understanding::load_cached_guide(&paths, "o", "r", 7, HEAD).is_some());

    // 3. Rebuilding an existing guide keeps its orientation, chapters, and quiz
    // answers intact during partial progress and on failure.
    let mut rebuild_chapters_opened = false;
    view.update(cx, |view, cx| {
        view.workbench.quiz_progress.answers.insert("q1".into(), 0);
        view.workbench.building_guide = true;
        view.apply_guide_build_message(
            GuideBuildMessage::Progress(GuideProgress {
                guide: ReviewGuideV1 { head_oid: "new-head".into(), ..Default::default() },
                completed: GuideStage::Chapters,
                brief_done: false,
                chapters_done: true,
                post_pass_done: false,
            }),
            ReviewAgentKind::Claude,
            Instant::now(),
            true,
            &Some(built_guide.clone()),
            &mut rebuild_chapters_opened,
            cx,
        );
    });
    cx.run_until_parked();
    view.read_with(cx, |view, _| {
        assert_eq!(
            view.workbench.loaded_guide().unwrap().orientation.one_liner,
            "Uppercase two constants across a and b."
        );
        assert_eq!(view.workbench.quiz_progress.answers.get("q1"), Some(&0));
    });
    view.update(cx, |view, cx| {
        view.apply_guide_build_message(
            GuideBuildMessage::Done(Err("rebuild failed".into())),
            ReviewAgentKind::Claude,
            Instant::now(),
            true,
            &Some(built_guide.clone()),
            &mut rebuild_chapters_opened,
            cx,
        );
    });
    cx.run_until_parked();
    view.read_with(cx, |view, _| {
        assert!(!view.workbench.building_guide);
        assert_eq!(view.workbench.loaded_guide().unwrap().head_oid, HEAD);
        assert_eq!(view.workbench.quiz_progress.answers.get("q1"), Some(&0));
    });
}

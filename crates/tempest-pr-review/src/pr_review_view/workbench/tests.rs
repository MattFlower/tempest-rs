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

    // Overview stays free of the generated guide; the Guide tab shows the brief,
    // which names the unexplained file, and its chip goes to that file in the diff.
    view.update(cx, |view, cx| {
        view.select_diff_file(0, cx);
        view.show_page(Page::Overview, cx);
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds("review-page-overview").is_some());
    assert!(cx.debug_bounds("review-page-guide").is_some());
    assert!(cx.debug_bounds("guide-brief").is_none(), "generated guide lives on Guide tab");
    click(cx, "review-page-guide");
    assert!(cx.debug_bounds("guide-brief").is_some());
    view.read_with(cx, |view, _| {
        assert!(view.page == Page::Guide);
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

    // Picked from the list: opens Overview, and the Guide tab appears once the cached guide loads.
    view.update(cx, |view, cx| view.select(("o".into(), "r".into(), 7), cx));
    eventually(cx, "the details and the cached guide load", |cx| {
        view.read_with(cx, |view, _| {
            matches!(view.detail, Some(Ok(_))) && view.workbench.loaded_guide().is_some()
        })
    });
    assert!(cx.debug_bounds("review-page-guide").is_some());
    assert!(cx.debug_bounds("guide-brief").is_none());
    click(cx, "review-page-guide");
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
    eventually(cx, "guide tab appears", |cx| cx.debug_bounds("review-page-guide").is_some());
    click(cx, "review-page-guide");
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
        assert!(view.page == Page::Guide);
    });
    let expanded = cx.debug_bounds("guide-diagram-inline").expect("expanded diagram drawn");
    assert!(expanded.size.height > compact.size.height);
}

#[gpui_kit::test]
fn guide_diagram_zoom_controls_scale_fit_and_reset_inline(cx: &mut gpui_kit::TestAppContext) {
    use crate::pr_review_guide::{DiagramZoom, InlineDiagram};
    use tempest_core::pr::understanding::ChapterDiagram;

    let gh = FakeGh::new(false);
    std::fs::write(gh.dir.path().join("pr.diff"), TWO_FILE_DIFF).unwrap();
    let data = tempfile::tempdir().unwrap();
    let paths = Paths::new(data.path());

    let mut guide = guide();
    guide.diagram = Some(ChapterDiagram {
        mermaid: "flowchart LR\n  A[Client] --> B[Router] --> C[Validator] --> D[Store]".to_owned(),
        caption: "End-to-end request pipeline".to_owned(),
        node_links: Vec::new(),
    });
    let (view, cx) = open_view(cx, &gh, &paths, None);
    understanding::save_cached_guide(&paths, &guide).unwrap();

    view.update(cx, |view, cx| view.select(("o".into(), "r".into(), 7), cx));
    eventually(cx, "guide tab appears", |cx| cx.debug_bounds("review-page-guide").is_some());
    click(cx, "review-page-guide");
    eventually(cx, "guide loads with diagram card", |cx| {
        cx.debug_bounds("guide-diagram-card").is_some()
    });

    // Inject a wide flowchart that previously shrank to fit the card width
    // with no Expand button because its height was under 420px.
    view.update(cx, |view, cx| {
        view.workbench.diagram_render = InlineDiagram::Ready {
            image: tempest_ui::assets::app_icon(),
            width: 1400.,
            height: 320.,
        };
        cx.notify();
    });
    cx.run_until_parked();

    assert!(cx.debug_bounds("guide-diagram-zoom-out").is_some());
    assert!(cx.debug_bounds("guide-diagram-zoom-reset").is_some());
    assert!(cx.debug_bounds("guide-diagram-zoom-in").is_some());
    assert!(cx.debug_bounds("guide-diagram-zoom-fit").is_some());

    // Starts at 100% natural logical width rather than being crushed to fit,
    // and the scroll viewport exposes horizontal scroll range to reach the right edge.
    let initial_inline = cx.debug_bounds("guide-diagram-inline").expect("diagram viewport drawn");
    let initial_canvas = cx.debug_bounds("guide-diagram-canvas").expect("diagram canvas drawn");
    assert!((f32::from(initial_canvas.size.width) - 1400.).abs() < 2.);
    assert!((f32::from(initial_canvas.size.height) - 320.).abs() < 2.);
    assert!(cx.debug_bounds("guide-diagram-expand").is_none());
    let expected_scroll_x = 1400. + 24. - f32::from(initial_inline.size.width);
    if expected_scroll_x > 1. {
        let max_scroll_x =
            view.read_with(cx, |view, _| f32::from(view.workbench.diagram_scroll.max_offset().x));
        assert!(
            max_scroll_x >= expected_scroll_x - 4.,
            "horizontal scroll range {max_scroll_x} should reach wide diagram edge (expected >= {expected_scroll_x})"
        );
    }

    // Zooming in grows the rendered canvas proportionally and reveals Expand
    // once the zoomed height exceeds the compact viewport cap.
    click(cx, "guide-diagram-zoom-in");
    view.read_with(cx, |view, _| {
        assert_eq!(view.workbench.diagram_zoom, DiagramZoom::Scale(1.25));
    });
    let zoomed = cx.debug_bounds("guide-diagram-canvas").expect("zoomed canvas drawn");
    assert!(zoomed.size.width > initial_canvas.size.width);
    assert!(zoomed.size.height > initial_canvas.size.height);

    // Zoom to 200% (1.25 -> 1.5 -> 2.0): height reaches 640px > 560px compact cap.
    click(cx, "guide-diagram-zoom-in");
    click(cx, "guide-diagram-zoom-in");
    view.read_with(cx, |view, _| {
        assert_eq!(view.workbench.diagram_zoom, DiagramZoom::Scale(2.0));
    });
    assert!(cx.debug_bounds("guide-diagram-expand").is_some());

    // Zooming out steps down cleanly.
    click(cx, "guide-diagram-zoom-out");
    view.read_with(cx, |view, _| {
        assert_eq!(view.workbench.diagram_zoom, DiagramZoom::Scale(1.5));
    });

    // Fit shrinks the canvas into the card's width and hides Expand; zooming
    // out from Fit steps strictly smaller than the fitted scale (never larger),
    // and clicking the readout resets to 100%.
    click(cx, "guide-diagram-zoom-fit");
    view.read_with(cx, |view, _| {
        assert_eq!(view.workbench.diagram_zoom, DiagramZoom::Fit);
    });
    assert!(cx.debug_bounds("guide-diagram-expand").is_none());
    let inline = cx.debug_bounds("guide-diagram-inline").expect("fit viewport drawn");
    let fit_canvas = cx.debug_bounds("guide-diagram-canvas").expect("fit canvas drawn");
    assert!(fit_canvas.size.width <= inline.size.width);

    click(cx, "guide-diagram-zoom-out");
    let after_fit_out = cx.debug_bounds("guide-diagram-canvas").expect("canvas after fit zoom-out");
    assert!(
        f32::from(after_fit_out.size.width) <= f32::from(fit_canvas.size.width) + 1.,
        "zooming out from Fit must never enlarge the diagram ({:?} vs {:?})",
        after_fit_out.size.width,
        fit_canvas.size.width
    );

    click(cx, "guide-diagram-zoom-reset");
    view.read_with(cx, |view, _| {
        assert_eq!(view.workbench.diagram_zoom, DiagramZoom::Scale(1.0));
    });
    let reset_canvas = cx.debug_bounds("guide-diagram-canvas").expect("reset canvas drawn");
    assert!((f32::from(reset_canvas.size.width) - 1400.).abs() < 2.);

    // Small diagrams also shrink faithfully at 75% and 50%.
    view.update(cx, |view, cx| {
        view.workbench.diagram_render = InlineDiagram::Ready {
            image: tempest_ui::assets::app_icon(),
            width: 160.,
            height: 80.,
        };
        cx.notify();
    });
    cx.run_until_parked();
    click(cx, "guide-diagram-zoom-out");
    let small_75 = cx.debug_bounds("guide-diagram-canvas").expect("75% small canvas");
    assert!((f32::from(small_75.size.width) - 120.).abs() < 2.);
    assert!((f32::from(small_75.size.height) - 60.).abs() < 2.);
    click(cx, "guide-diagram-zoom-out");
    let small_50 = cx.debug_bounds("guide-diagram-canvas").expect("50% small canvas");
    assert!((f32::from(small_50.size.width) - 80.).abs() < 2.);
    assert!((f32::from(small_50.size.height) - 40.).abs() < 2.);

    // Replacing a guide with a diagram-free guide resets zoom and expansion so
    // a subsequent diagram does not inherit stale state.
    view.update(cx, |view, cx| {
        view.workbench.diagram_zoom = DiagramZoom::Scale(3.0);
        view.workbench.diagram_expanded = true;
        let mut without_diagram = guide.clone();
        without_diagram.diagram = None;
        view.workbench.guide = Some(Ok(Rc::new(without_diagram)));
        view.sync_diagram_render(cx);
        assert_eq!(view.workbench.diagram_zoom, DiagramZoom::Scale(1.0));
        assert!(!view.workbench.diagram_expanded);
    });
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
    eventually(cx, "guide tab appears for stale cached guide", |cx| {
        cx.debug_bounds("review-page-guide").is_some()
    });
    click(cx, "review-page-guide");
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

    // As after the head moved while on Overview: no diff, yet the button
    // is there to press.
    view.update(cx, |view, cx| {
        view.show_page(Page::Overview, cx);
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

/// Stand-in agent that returns a scripted sequence of replies and records each prompt.
struct ScriptedAgent {
    replies: Mutex<std::collections::VecDeque<Result<String, String>>>,
    prompts: Mutex<Vec<String>>,
}

impl ScriptedAgent {
    fn new(replies: Vec<Result<String, String>>) -> Arc<Self> {
        Arc::new(Self { replies: Mutex::new(replies.into()), prompts: Mutex::new(Vec::new()) })
    }

    /// Script one outcome per full guide build (each build runs 3 parallel passes).
    fn for_guide_builds(builds: Vec<Result<String, String>>) -> Arc<Self> {
        let mut expanded = Vec::with_capacity(builds.len() * 3);
        for outcome in builds {
            for _ in 0..3 {
                expanded.push(outcome.clone());
            }
        }
        Self::new(expanded)
    }

    fn call_count(&self) -> usize {
        self.prompts.lock().unwrap().len()
    }
}

impl CommandRunner for ScriptedAgent {
    fn run(
        &self,
        invocation: &AgentInvocation,
        _cwd: &Path,
        _timeout: Duration,
    ) -> Result<String, String> {
        let prompt = invocation.stdin.clone().unwrap_or_default();
        self.prompts.lock().unwrap().push(prompt);
        self.replies
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| Err("unexpected extra agent call".to_owned()))
    }
}

fn guide_reply(one_liner: &str) -> String {
    serde_json::json!({
        "orientation": {
            "one_liner": one_liner,
            "narrow_background": "Background."
        },
        "chapters": [{
            "id": "c1",
            "title": "Uppercase two",
            "summary": "Renames the constant.",
            "on_critical_path": true,
            "files": [{ "path": "src/a.rs" }]
        }],
        "post_pass": { "critique": [], "quiz": [] }
    })
    .to_string()
}

fn listed_pr(number: u64, title: &str) -> tempest_core::pr::review::ListedPr {
    tempest_core::pr::review::ListedPr {
        owner: "o".into(),
        repo: "r".into(),
        number,
        title: title.into(),
        url: format!("https://github.com/o/r/pull/{number}"),
        author: "alice".into(),
        is_draft: false,
        created_at: "2026-01-01T00:00:00Z".into(),
        updated_at: "2026-01-01T00:00:00Z".into(),
    }
}

fn open_empty_view<'a>(
    cx: &'a mut TestAppContext,
    gh: &FakeGh,
    paths: &Paths,
    runner: Arc<dyn CommandRunner>,
) -> (Entity<PrReviewView>, &'a mut VisualTestContext) {
    cx.update(gpui_kit::init);
    let (tools, paths) = (gh.tools.clone(), paths.clone());
    let gh_path = gh.dir.path().join("gh").to_string_lossy().into_owned();
    let (view, cx) = cx.add_window_view(move |window, cx| {
        let mut config =
            tempest_core::config::AppConfig { claude_path: Some(gh_path), ..Default::default() };
        config.set_review_telemetry_enabled(true);
        let mut view =
            PrReviewView::new(tools, Vec::new(), window, cx).with_paths(paths).with_config(config);
        view.agent_runner = runner;
        view.workbench.guide_agent = Some(ReviewAgentKind::Claude);
        view
    });
    // Wait for initial `load_lists` to finish before populating our test sidebar queue.
    eventually(cx, "initial list load settles", |cx| {
        view.read_with(cx, |view, _| !view.loading_lists)
    });
    view.update(cx, |view, cx| {
        view.lists = Some(tempest_core::pr::review::Lists {
            needs_my_review: vec![listed_pr(7, "PR seven"), listed_pr(12, "PR twelve")],
            ..Default::default()
        });
        cx.notify();
    });
    cx.run_until_parked();
    (view, cx)
}

#[gpui_kit::test]
fn building_guide_continues_in_background_when_switching_reviews(cx: &mut TestAppContext) {
    let gh = FakeGh::new(false);
    let data = tempfile::tempdir().unwrap();
    let paths = Paths::new(data.path());
    let runner = ScriptedAgent::for_guide_builds(vec![Ok(guide_reply("Built while away"))]);
    let (view, cx) = open_empty_view(cx, &gh, &paths, runner.clone());

    let pr7 = ("o".to_owned(), "r".to_owned(), 7);
    let pr12 = ("o".to_owned(), "r".to_owned(), 12);

    let (gate_tx, gate_rx) = futures::channel::oneshot::channel();
    view.update(cx, |view, cx| {
        view.workbench.push_guide_build_gate(&pr7, gate_rx);
        view.select(pr7.clone(), cx);
    });
    eventually(cx, "PR #7 detail and diff load", |cx| {
        view.read_with(cx, |view, _| {
            matches!(view.detail, Some(Ok(_))) && matches!(view.diff, Some(Ok(_)))
        })
    });

    // Start building PR #7's guide.
    click(cx, "review-build-guide");
    assert!(cx.debug_bounds("review-guide-building").is_some());
    assert!(cx.debug_bounds("review-pr-building-o/r#7").is_some());

    // Click away to PR #12 while PR #7's guide is still building.
    view.update(cx, |view, cx| view.select(pr12.clone(), cx));
    eventually(cx, "PR #12 loads while PR #7 keeps building", |cx| {
        view.read_with(cx, |view, _| {
            view.selected.as_ref() == Some(&pr12) && matches!(view.detail, Some(Ok(_)))
        })
    });
    assert!(cx.debug_bounds("review-guide-building").is_none());
    assert!(cx.debug_bounds("review-pr-building-o/r#7").is_some());
    view.read_with(cx, |view, _| {
        assert!(view.workbench.is_building_guide(&pr7));
        assert!(!view.workbench.is_building_guide(&pr12));
    });

    // Finish PR #7's guide while still looking at PR #12.
    gate_tx.send(()).unwrap();
    eventually(cx, "PR #7 finishes building in the background", |cx| {
        view.read_with(cx, |view, _| !view.workbench.is_building_guide(&pr7))
    });
    assert!(cx.debug_bounds("review-pr-building-o/r#7").is_none());
    view.read_with(cx, |view, _| {
        assert!(view.workbench.prebuild_ready.contains(&pr7));
        assert!(view.workbench.loaded_guide().is_none(), "PR #12 stays untouched");
        let (msg, is_error) = view.toast.clone().unwrap();
        assert!(!is_error && msg == "Guide built for o/r#7", "{msg}");
    });
    eventually(cx, "telemetry records GuideBuilt for PR #7", |_| {
        telemetry(&paths).lines().any(|line| {
            line.contains("\"guide_built\"")
                && line.contains("\"o/r#7\"")
                && !line.contains("\"o/r#12\"")
        })
    });

    // Clicking back to PR #7 makes the Guide tab available from cache.
    view.update(cx, |view, cx| view.select(pr7.clone(), cx));
    eventually(cx, "PR #7 loads the guide built in the background", |cx| {
        view.read_with(cx, |view, _| {
            view.workbench
                .loaded_guide()
                .is_some_and(|g| g.orientation.one_liner == "Built while away")
        })
    });
    assert!(cx.debug_bounds("review-page-guide").is_some());
    assert!(cx.debug_bounds("guide-brief").is_none());
    click(cx, "review-page-guide");
    assert!(cx.debug_bounds("guide-brief").is_some());
}

#[gpui_kit::test]
fn returning_to_a_pr_while_its_guide_is_still_building_shows_progress_and_applies_result(
    cx: &mut TestAppContext,
) {
    let gh = FakeGh::new(false);
    let data = tempfile::tempdir().unwrap();
    let paths = Paths::new(data.path());
    let runner = ScriptedAgent::for_guide_builds(vec![Ok(guide_reply("Finished after returning"))]);
    let (view, cx) = open_empty_view(cx, &gh, &paths, runner.clone());

    let pr7 = ("o".to_owned(), "r".to_owned(), 7);
    let pr12 = ("o".to_owned(), "r".to_owned(), 12);

    let (gate_tx, gate_rx) = futures::channel::oneshot::channel();
    view.update(cx, |view, cx| {
        view.workbench.push_guide_build_gate(&pr7, gate_rx);
        view.select(pr7.clone(), cx);
    });
    eventually(cx, "PR #7 loads", |cx| {
        view.read_with(cx, |view, _| {
            matches!(view.detail, Some(Ok(_))) && matches!(view.diff, Some(Ok(_)))
        })
    });

    click(cx, "review-build-guide");
    assert!(cx.debug_bounds("review-guide-building").is_some());

    // Switch to PR #12, change the selected agent dropdown to Codex, then switch back to PR #7.
    view.update(cx, |view, cx| {
        view.select(pr12.clone(), cx);
        view.workbench.guide_agent = Some(ReviewAgentKind::Codex);
        cx.notify();
    });
    cx.run_until_parked();
    view.update(cx, |view, cx| view.select(pr7.clone(), cx));
    eventually(cx, "PR #7 detail and diff reload while build is still in flight", |cx| {
        view.read_with(cx, |view, _| {
            matches!(view.detail, Some(Ok(_))) && matches!(view.diff, Some(Ok(_)))
        })
    });

    // Progress card is shown again, tracks the original Claude build, and clicking
    // Build Guide again does not spawn a duplicate run.
    assert!(cx.debug_bounds("review-guide-building").is_some());
    view.read_with(cx, |view, _| {
        let active = view.active_guide_build().expect("still building PR #7");
        assert_eq!(active.agent, ReviewAgentKind::Claude);
    });
    click(cx, "review-build-guide");

    // Releasing the build applies the guide straight onto the now-visible PR #7.
    gate_tx.send(()).unwrap();
    eventually(cx, "PR #7 shows the finished guide", |cx| {
        view.read_with(cx, |view, _| {
            view.workbench
                .loaded_guide()
                .is_some_and(|g| g.orientation.one_liner == "Finished after returning")
        })
    });
    assert_eq!(runner.call_count(), 3, "clicking Build Guide while in flight starts no duplicate");
    assert!(cx.debug_bounds("review-guide-building").is_none());
    assert!(cx.debug_bounds("review-page-guide").is_some());
    click(cx, "review-page-guide");
    assert!(cx.debug_bounds("guide-brief").is_some());
    view.read_with(cx, |view, _| {
        assert_eq!(view.workbench.sidebar_mode, SidebarMode::Guided);
        let (msg, is_error) = view.toast.clone().unwrap();
        assert!(!is_error && msg == "Guide built", "{msg}");
    });
}

#[gpui_kit::test]
fn multiple_prs_build_concurrently_and_background_errors_persist(cx: &mut TestAppContext) {
    let gh = FakeGh::new(false);
    let data = tempfile::tempdir().unwrap();
    let paths = Paths::new(data.path());
    let runner = ScriptedAgent::for_guide_builds(vec![
        Err("agent exited with status 1".into()),
        Ok(guide_reply("PR twelve guide")),
        Ok(guide_reply("PR seven recovered")),
    ]);
    let (view, cx) = open_empty_view(cx, &gh, &paths, runner.clone());

    let pr7 = ("o".to_owned(), "r".to_owned(), 7);
    let pr12 = ("o".to_owned(), "r".to_owned(), 12);

    let (gate7_tx, gate7_rx) = futures::channel::oneshot::channel();
    let (gate12_tx, gate12_rx) = futures::channel::oneshot::channel();
    let (gate7_retry_tx, gate7_retry_rx) = futures::channel::oneshot::channel();
    view.update(cx, |view, cx| {
        view.workbench.push_guide_build_gate(&pr7, gate7_rx);
        view.workbench.push_guide_build_gate(&pr7, gate7_retry_rx);
        view.workbench.push_guide_build_gate(&pr12, gate12_rx);
        view.select(pr7.clone(), cx);
    });
    eventually(cx, "PR #7 loads", |cx| {
        view.read_with(cx, |view, _| {
            matches!(view.detail, Some(Ok(_))) && matches!(view.diff, Some(Ok(_)))
        })
    });
    click(cx, "review-build-guide");

    // Switch to PR #12 and start building PR #12 concurrently.
    view.update(cx, |view, cx| view.select(pr12.clone(), cx));
    eventually(cx, "PR #12 loads", |cx| {
        view.read_with(cx, |view, _| {
            view.selected.as_ref() == Some(&pr12)
                && matches!(view.detail, Some(Ok(_)))
                && matches!(view.diff, Some(Ok(_)))
        })
    });
    click(cx, "review-build-guide");
    assert!(cx.debug_bounds("review-pr-building-o/r#7").is_some());
    assert!(cx.debug_bounds("review-pr-building-o/r#12").is_some());

    // Fail PR #7 while viewing PR #12.
    gate7_tx.send(()).unwrap();
    eventually(cx, "PR #7 failure finishes in background", |cx| {
        view.read_with(cx, |view, _| !view.workbench.is_building_guide(&pr7))
    });
    view.read_with(cx, |view, _| {
        assert!(view.workbench.is_building_guide(&pr12), "PR #12 keeps building");
        let (msg, is_error) = view.toast.clone().unwrap();
        assert!(is_error && msg.contains("o/r#7") && msg.contains("agent exited"), "{msg}");
    });

    // Succeed PR #12 while viewing PR #12.
    gate12_tx.send(()).unwrap();
    eventually(cx, "PR #12 guide appears", |cx| {
        view.read_with(cx, |view, _| {
            view.workbench
                .loaded_guide()
                .is_some_and(|g| g.orientation.one_liner == "PR twelve guide")
        })
    });

    // Switch back to PR #7: the background failure is shown with Retry.
    view.update(cx, |view, cx| view.select(pr7.clone(), cx));
    eventually(cx, "PR #7 shows the persisted error card and reloads detail", |cx| {
        cx.debug_bounds("review-guide-error").is_some()
            && view.read_with(cx, |view, _| matches!(view.detail, Some(Ok(_))))
    });
    assert!(cx.debug_bounds("review-guide-retry").is_some());

    // Retrying clears the error card and resumes building.
    click(cx, "review-guide-retry");
    assert!(cx.debug_bounds("review-guide-error").is_none());
    assert!(cx.debug_bounds("review-guide-building").is_some());
    gate7_retry_tx.send(()).unwrap();
    eventually(cx, "PR #7 retry finishes", |cx| {
        view.read_with(cx, |view, _| {
            view.workbench
                .loaded_guide()
                .is_some_and(|g| g.orientation.one_liner == "PR seven recovered")
        })
    });
    assert_eq!(runner.call_count(), 9);
}

#[gpui_kit::test]
fn interdiff_guide_update_continues_when_switching_away_and_back(cx: &mut TestAppContext) {
    let gh = FakeGh::new(false);
    std::fs::write(gh.dir.path().join("pr.diff"), TWO_FILE_DIFF).unwrap();
    let data = tempfile::tempdir().unwrap();
    let paths = Paths::new(data.path());

    let mut old_guide = guide();
    old_guide.head_oid = "old-commit-0001".into();
    understanding::save_cached_guide(&paths, &old_guide).unwrap();

    let reply = serde_json::json!({
        "headline": "Refreshed src/b.rs in background",
        "what_changed": ["Uppercased line 5 in src/b.rs"],
        "follow_ups": [],
        "updated_chapters": [{
            "id": "c2",
            "title": "Uppercase five (updated)",
            "summary": "Updated constant in src/b.rs",
            "files": [{ "path": "src/b.rs" }]
        }]
    })
    .to_string();
    let runner = ScriptedAgent::new(vec![Ok(reply)]);
    let (view, cx) = open_empty_view(cx, &gh, &paths, runner.clone());

    let pr7 = ("o".to_owned(), "r".to_owned(), 7);
    let pr12 = ("o".to_owned(), "r".to_owned(), 12);

    let (gate_tx, gate_rx) = futures::channel::oneshot::channel();
    view.update(cx, |view, cx| {
        view.workbench.push_guide_build_gate(&pr7, gate_rx);
        view.select(pr7.clone(), cx);
    });
    eventually(cx, "guide tab appears for stale guide", |cx| {
        cx.debug_bounds("review-page-guide").is_some()
    });
    click(cx, "review-page-guide");
    eventually(cx, "stale guide banner shows", |cx| {
        cx.debug_bounds("guide-update-interdiff").is_some()
    });

    click(cx, "guide-update-interdiff");
    assert!(cx.debug_bounds("review-pr-building-o/r#7").is_some());

    // Switch to PR #12 and back to PR #7 while the interdiff update is in flight.
    view.update(cx, |view, cx| view.select(pr12.clone(), cx));
    cx.run_until_parked();
    assert!(cx.debug_bounds("review-pr-building-o/r#7").is_some());
    view.update(cx, |view, cx| view.select(pr7.clone(), cx));
    eventually(cx, "PR #7 detail and cached guide reload while interdiff update runs", |cx| {
        view.read_with(cx, |view, _| {
            matches!(view.detail, Some(Ok(_))) && view.workbench.loaded_guide().is_some()
        })
    });
    assert!(cx.debug_bounds("review-pr-building-o/r#7").is_some());
    click(cx, "review-page-guide");

    gate_tx.send(()).unwrap();
    eventually(cx, "interdiff update applies after returning", |cx| {
        cx.debug_bounds("guide-interdiff-summary").is_some()
    });
    view.read_with(cx, |view, _| {
        let updated = view.workbench.loaded_guide().unwrap();
        assert_eq!(updated.head_oid, HEAD);
        assert!(updated.interdiff_update.as_ref().unwrap().headline.contains("Refreshed src/b.rs"));
    });
}

#[gpui_kit::test]
fn stale_background_build_does_not_activate_guided_mode_or_overwrite_newer_guide(
    cx: &mut TestAppContext,
) {
    let gh = FakeGh::new(false);
    let data = tempfile::tempdir().unwrap();
    let paths = Paths::new(data.path());
    let runner = ScriptedAgent::for_guide_builds(vec![
        Ok(guide_reply("Built for head A")),
        Ok(guide_reply("Built for head A again")),
    ]);
    let (view, cx) = open_empty_view(cx, &gh, &paths, runner.clone());

    let pr7 = ("o".to_owned(), "r".to_owned(), 7);
    let pr12 = ("o".to_owned(), "r".to_owned(), 12);
    let new_head = "fedcba9876543210fedc";

    // Start building PR #7 at HEAD (commit A).
    let (gate1_tx, gate1_rx) = futures::channel::oneshot::channel();
    view.update(cx, |view, cx| {
        view.workbench.push_guide_build_gate(&pr7, gate1_rx);
        view.select(pr7.clone(), cx);
    });
    eventually(cx, "PR #7 loads at HEAD", |cx| {
        view.read_with(cx, |view, _| {
            matches!(view.detail, Some(Ok(_))) && matches!(view.diff, Some(Ok(_)))
        })
    });
    click(cx, "review-build-guide");

    // Switch away to PR #12 (also verifying FakeGh returns PR #12's URL).
    view.update(cx, |view, cx| view.select(pr12.clone(), cx));
    eventually(cx, "PR #12 loads with its own URL", |cx| {
        view.read_with(cx, |view, _| {
            matches!(&view.detail, Some(Ok(d)) if d.number == 12 && d.url.ends_with("/pull/12"))
        })
    });

    // Author pushes commit B while we are away; return to PR #7 so B loads.
    let detail_path = gh.dir.path().join("detail.json");
    let detail_json = std::fs::read_to_string(&detail_path).unwrap().replace(HEAD, new_head);
    std::fs::write(&detail_path, detail_json).unwrap();
    view.update(cx, |view, cx| view.select(pr7.clone(), cx));
    eventually(cx, "PR #7 reloads at new head B", |cx| {
        view.read_with(cx, |view, _| view.current_head_oid() == new_head)
    });

    // Commit A's build finishes: it must NOT enter Guided mode against B's diff,
    // and must show the stale banner instead.
    gate1_tx.send(()).unwrap();
    eventually(cx, "stale build finishes on PR #7", |cx| {
        view.read_with(cx, |view, _| !view.workbench.is_building_guide(&pr7))
    });
    view.read_with(cx, |view, _| {
        assert_eq!(view.workbench.sidebar_mode, SidebarMode::AllFiles);
        assert_eq!(view.workbench.loaded_guide().unwrap().head_oid, HEAD);
    });
    click(cx, "review-page-guide");
    assert!(cx.debug_bounds("guide-update-interdiff").is_some());

    // Now start another build at commit A, switch away, put a cached guide for B on disk,
    // return to PR #7 at B, and let A finish: it must NOT replace B's guide.
    let detail_json = std::fs::read_to_string(&detail_path).unwrap().replace(new_head, HEAD);
    std::fs::write(&detail_path, detail_json).unwrap();
    view.update(cx, |view, cx| view.select(pr12.clone(), cx));
    cx.run_until_parked();
    let (gate2_tx, gate2_rx) = futures::channel::oneshot::channel();
    view.update(cx, |view, cx| {
        view.workbench.push_guide_build_gate(&pr7, gate2_rx);
        view.select(pr7.clone(), cx);
    });
    eventually(cx, "PR #7 reloads at HEAD", |cx| {
        view.read_with(cx, |view, _| view.current_head_oid() == HEAD)
    });
    click(cx, "review-build-guide");

    view.update(cx, |view, cx| view.select(pr12.clone(), cx));
    cx.run_until_parked();
    let detail_json = std::fs::read_to_string(&detail_path).unwrap().replace(HEAD, new_head);
    std::fs::write(&detail_path, detail_json).unwrap();
    let mut guide_b = guide();
    guide_b.head_oid = new_head.into();
    guide_b.generated_at_ms = u64::MAX - 1;
    guide_b.orientation.one_liner = "Guide for head B".into();
    understanding::save_cached_guide(&paths, &guide_b).unwrap();

    view.update(cx, |view, cx| view.select(pr7.clone(), cx));
    eventually(cx, "PR #7 reloads at head B with B's cached guide", |cx| {
        view.read_with(cx, |view, _| {
            view.current_head_oid() == new_head
                && view
                    .workbench
                    .loaded_guide()
                    .is_some_and(|g| g.orientation.one_liner == "Guide for head B")
        })
    });

    gate2_tx.send(()).unwrap();
    eventually(cx, "late build for A finishes without clobbering B", |cx| {
        view.read_with(cx, |view, _| !view.workbench.is_building_guide(&pr7))
    });
    view.read_with(cx, |view, _| {
        let shown = view.workbench.loaded_guide().unwrap();
        assert_eq!(shown.head_oid, new_head);
        assert_eq!(shown.orientation.one_liner, "Guide for head B");
    });
}

#[gpui_kit::test]
fn finishing_guide_build_preserves_open_inline_composer_draft(cx: &mut TestAppContext) {
    let gh = FakeGh::new(false);
    std::fs::write(gh.dir.path().join("pr.diff"), TWO_FILE_DIFF).unwrap();
    let data = tempfile::tempdir().unwrap();
    let paths = Paths::new(data.path());
    // Guide's first chapter points at src/a.rs while reviewer drafts a comment on src/b.rs.
    let runner = ScriptedAgent::for_guide_builds(vec![Ok(guide_reply("Guide on src/a.rs"))]);
    let (view, cx) = open_empty_view(cx, &gh, &paths, runner.clone());

    let pr7 = ("o".to_owned(), "r".to_owned(), 7);
    let pr12 = ("o".to_owned(), "r".to_owned(), 12);

    let (gate_tx, gate_rx) = futures::channel::oneshot::channel();
    view.update(cx, |view, cx| {
        view.workbench.push_guide_build_gate(&pr7, gate_rx);
        view.select(pr7.clone(), cx);
    });
    eventually(cx, "PR #7 loads", |cx| {
        view.read_with(cx, |view, _| {
            matches!(view.detail, Some(Ok(_))) && matches!(view.diff, Some(Ok(_)))
        })
    });
    click(cx, "review-build-guide");

    // Switch away and come back to Changes on src/b.rs, then open an inline comment draft.
    view.update(cx, |view, cx| view.select(pr12.clone(), cx));
    cx.run_until_parked();
    view.update(cx, |view, cx| view.open_changes(pr7.clone(), cx));
    eventually(cx, "PR #7 Changes reloads with two files", |cx| {
        view.read_with(
            cx,
            |view, _| matches!(&view.diff, Some(Ok(shown)) if shown.files.len() == 2),
        )
    });
    view.update(cx, |view, cx| view.select_diff_file(1, cx));
    eventually(cx, "src/b.rs diff prepares", |cx| {
        view.read_with(cx, |view, _| view.active_prepared(1).is_some())
    });
    click(cx, "review-add-3-RIGHT");
    view.update_in(cx, |view, window, cx| {
        view.inline_comment
            .update(cx, |input, cx| input.set_value("Unsaved comment on b.rs", window, cx));
    });

    // Finish the guide build while the composer is open on src/b.rs.
    gate_tx.send(()).unwrap();
    eventually(cx, "guide build finishes on PR #7", |cx| {
        view.read_with(cx, |view, _| !view.workbench.is_building_guide(&pr7))
    });
    view.read_with(cx, |view, cx| {
        assert!(view.workbench.loaded_guide().is_some());
        assert_eq!(view.diff.as_ref().unwrap().as_ref().unwrap().selected, 1);
        assert_eq!(
            view.composer,
            Some(InlineComposer::NewLine {
                path: "src/b.rs".into(),
                side: DiffSide::Right,
                line: 5,
                commit_id: HEAD.into(),
            })
        );
        assert_eq!(view.inline_comment.read(cx).value(), "Unsaved comment on b.rs");
    });
}

#[gpui_kit::test]
fn first_build_failure_on_changes_page_notifies_and_persists_across_switches(
    cx: &mut TestAppContext,
) {
    let gh = FakeGh::new(false);
    let data = tempfile::tempdir().unwrap();
    let paths = Paths::new(data.path());
    let runner = ScriptedAgent::for_guide_builds(vec![Err("network error".into())]);
    let (view, cx) = open_empty_view(cx, &gh, &paths, runner.clone());

    let pr7 = ("o".to_owned(), "r".to_owned(), 7);
    let pr12 = ("o".to_owned(), "r".to_owned(), 12);

    let (gate_tx, gate_rx) = futures::channel::oneshot::channel();
    view.update(cx, |view, cx| {
        view.workbench.push_guide_build_gate(&pr7, gate_rx);
        view.select(pr7.clone(), cx);
    });
    eventually(cx, "PR #7 loads", |cx| {
        view.read_with(cx, |view, _| {
            matches!(view.detail, Some(Ok(_))) && matches!(view.diff, Some(Ok(_)))
        })
    });
    click(cx, "review-build-guide");

    // Switch away, then return to PR #7's Changes page before the build fails.
    view.update(cx, |view, cx| view.select(pr12.clone(), cx));
    cx.run_until_parked();
    view.update(cx, |view, cx| view.open_changes(pr7.clone(), cx));
    eventually(cx, "PR #7 Changes loads", |cx| {
        view.read_with(cx, |view, _| view.page == Page::Changes && matches!(view.diff, Some(Ok(_))))
    });

    gate_tx.send(()).unwrap();
    eventually(cx, "build failure finishes on Changes page", |cx| {
        view.read_with(cx, |view, _| !view.workbench.is_building_guide(&pr7))
    });
    // Reviewer on Changes gets an error toast right away.
    view.read_with(cx, |view, _| {
        let (msg, is_error) = view.toast.clone().unwrap();
        assert!(is_error && msg.contains("network error"), "{msg}");
    });

    // Switching away and returning later still shows the error card on Overview.
    view.update(cx, |view, cx| view.select(pr12.clone(), cx));
    cx.run_until_parked();
    view.update(cx, |view, cx| view.select(pr7.clone(), cx));
    eventually(cx, "PR #7 still shows the failure card after switching away and back", |cx| {
        cx.debug_bounds("review-guide-error").is_some()
    });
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

    let pr7 = ("o".to_owned(), "r".to_owned(), 7);
    view.update(cx, |view, cx| view.select(pr7.clone(), cx));
    eventually(cx, "PR detail loads on Overview without a cached guide", |cx| {
        view.read_with(cx, |view, _| {
            matches!(view.detail, Some(Ok(_))) && view.workbench.loaded_guide().is_none()
        })
    });
    assert!(cx.debug_bounds("review-page-overview").is_some());
    assert!(cx.debug_bounds("review-page-guide").is_none());

    // 1. Progressive UI rendering:
    // 1a. If Chapters arrives before Brief on a fresh build, Overview shows live
    // status and the Guide tab stays hidden rather than rendering a fabricated
    // default orientation, and an open Finish Pass drawer shows a loading state
    // instead of "No issues flagged".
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
    let build_id = view.update(cx, |view, cx| {
        let build =
            view.workbench.start_guide_build(&pr7, ReviewAgentKind::Claude, None, true, true);
        view.apply_guide_build_message(
            &pr7,
            build.id,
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
            &mut chapters_opened,
            cx,
        );
        view.workbench.post_pass_open = true;
        cx.notify();
        build.id
    });
    cx.run_until_parked();
    assert!(
        cx.debug_bounds("review-page-guide").is_none(),
        "must not show Guide tab before Brief finishes"
    );
    assert!(
        cx.debug_bounds("guide-brief").is_none(),
        "must not draw placeholder orientation before Brief finishes"
    );
    assert!(cx.debug_bounds("review-guide-building-status").is_some());
    assert!(
        cx.debug_bounds("guide-post-pass-loading").is_some(),
        "open Finish Pass shows loading while Post-Pass is still running"
    );

    // 1b. When Brief arrives, the Guide tab appears and renders the Orientation
    // Brief with the live status banner.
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
            &pr7,
            build_id,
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
            &mut chapters_opened,
            cx,
        );
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds("review-page-guide").is_some());
    assert!(cx.debug_bounds("guide-brief").is_none());
    click(cx, "review-page-guide");
    assert!(cx.debug_bounds("guide-brief").is_some());
    assert!(cx.debug_bounds("review-guide-building-status").is_some());
    let notes_gen_before_err = view.read_with(cx, |view, _| {
        assert!(view.page == Page::Guide);
        assert!(view.active_guide_build().is_some_and(|b| b.post_pass_building));
        assert!(view.workbench.loaded_guide().unwrap().chapters.is_empty());
        view.workbench.notes_gen
    });

    // 1c. If a subsequent stage fails on a fresh build while viewing the Guide
    // tab, partial state and cached diff notes are invalidated, the Guide tab
    // hides, and the view falls back to Overview with the error card.
    view.update(cx, |view, cx| {
        view.apply_guide_build_message(
            &pr7,
            build_id,
            GuideBuildMessage::Done(Err("transient error".into())),
            ReviewAgentKind::Claude,
            Instant::now(),
            false,
            &mut chapters_opened,
            cx,
        );
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds("review-guide-building-status").is_none());
    assert!(cx.debug_bounds("review-page-guide").is_none());
    assert!(cx.debug_bounds("review-guide-error").is_some());
    view.read_with(cx, |view, _| {
        assert!(view.page == Page::Overview);
        assert!(matches!(view.workbench.guide, Some(Err(_))));
        assert!(!view.workbench.is_building_guide(&pr7));
        assert!(view.workbench.notes_gen > notes_gen_before_err);
        assert_eq!(view.workbench.sidebar_mode, SidebarMode::AllFiles);
    });

    // 2. End-to-end click Build Guide: runs all three parallel passes, enables
    // the Guide tab, renders complete guide, and caches it on disk.
    click(cx, "review-build-guide");
    eventually(cx, "all three passes finish and complete guide is cached", |cx| {
        view.read_with(cx, |view, _| {
            !view.workbench.is_building_guide(&pr7) && view.workbench.loaded_guide().is_some()
        })
    });
    assert!(cx.debug_bounds("review-page-guide").is_some());
    assert!(cx.debug_bounds("guide-brief").is_none());
    click(cx, "review-page-guide");
    assert!(cx.debug_bounds("guide-brief").is_some());
    assert!(cx.debug_bounds("review-guide-building-status").is_none());
    assert_eq!(runner.prompts.lock().unwrap().len(), 3);
    view.read_with(cx, |view, _| {
        assert!(view.active_guide_build().is_none());
        let guide = view.workbench.loaded_guide().unwrap();
        assert_eq!(guide.orientation.one_liner, "Uppercase two constants across a and b.");
        assert_eq!(guide.chapters.len(), 1);
        assert_eq!(guide.chapters[0].id, "caps");
        assert_eq!(guide.post_pass.critique.len(), 1);
        assert_eq!(guide.post_pass.quiz.len(), 1);
    });
    assert!(understanding::load_cached_guide(&paths, "o", "r", 7, HEAD).is_some());

    // 3. Rebuilding an existing guide keeps its orientation, chapters, and quiz
    // answers intact during partial progress and on failure.
    let mut rebuild_chapters_opened = false;
    let rebuild_id = view.update(cx, |view, cx| {
        view.workbench.quiz_progress.answers.insert("q1".into(), 0);
        let build =
            view.workbench.start_guide_build(&pr7, ReviewAgentKind::Claude, None, false, false);
        view.apply_guide_build_message(
            &pr7,
            build.id,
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
            &mut rebuild_chapters_opened,
            cx,
        );
        build.id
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
            &pr7,
            rebuild_id,
            GuideBuildMessage::Done(Err("rebuild failed".into())),
            ReviewAgentKind::Claude,
            Instant::now(),
            true,
            &mut rebuild_chapters_opened,
            cx,
        );
    });
    cx.run_until_parked();
    view.read_with(cx, |view, _| {
        assert!(!view.workbench.is_building_guide(&pr7));
        assert_eq!(view.workbench.loaded_guide().unwrap().head_oid, HEAD);
        assert_eq!(view.workbench.quiz_progress.answers.get("q1"), Some(&0));
    });
}

#[gpui_kit::test]
fn long_critique_titles_wrap_and_long_file_chips_stay_within_card(cx: &mut TestAppContext) {
    let gh = FakeGh::new(false);
    let data = tempfile::tempdir().unwrap();
    let paths = Paths::new(data.path());
    let (view, cx) = open_critique(cx, &gh, &paths, TWO_FILE_DIFF);

    let draw = |cx: &mut VisualTestContext| {
        cx.run_until_parked();
        cx.update(|window, cx| window.draw(cx).clear(cx));
    };

    // Baseline single-line critique title height.
    draw(cx);
    let short_title = cx.debug_bounds("guide-critique-title-0").expect("short title bounds");

    // Long title + long path + line number, grounded.
    let long_path =
        "crates/tempest-pr-review/src/pr_review_view/workbench/very_deep_nested_module_name.rs";
    edit_finding(&view, cx, |finding| {
        finding.title = "Pending critique finding is silently dropped when the pull request refreshes before the diff finishes loading".into();
        finding.path = long_path.into();
        finding.line = 2109;
        finding.grounded = true;
    });
    draw(cx);

    let drawer = cx.debug_bounds("guide-post-pass").expect("post-pass drawer bounds");
    let card = cx.debug_bounds("guide-critique-card-0").expect("critique card bounds");
    let long_title = cx.debug_bounds("guide-critique-title-0").expect("long title bounds");
    let chip = cx.debug_bounds("guide-critique-0").expect("file chip bounds");
    let chip_line = cx.debug_bounds("guide-critique-0-line").expect("file chip line bounds");

    assert!(card.right() <= drawer.right(), "card {card:?} overflows drawer {drawer:?}");
    assert!(long_title.right() <= card.right(), "title {long_title:?} overflows card {card:?}");
    assert!(
        long_title.size.height > short_title.size.height,
        "long title {long_title:?} did not wrap taller than short title {short_title:?}"
    );
    assert!(chip.right() <= card.right(), "file chip {chip:?} overflows card {card:?}");
    assert!(
        chip_line.size.width > gpui_kit::px(0.) && chip_line.right() <= chip.right(),
        "line suffix {chip_line:?} is cut off in chip {chip:?}"
    );

    // Same long path + line number when ungrounded (extra pill reduces available width).
    edit_finding(&view, cx, |finding| {
        finding.grounded = false;
    });
    draw(cx);

    let card = cx.debug_bounds("guide-critique-card-0").expect("ungrounded card bounds");
    let chip = cx.debug_bounds("guide-critique-0").expect("ungrounded file chip bounds");
    let chip_line = cx.debug_bounds("guide-critique-0-line").expect("ungrounded line bounds");
    assert!(card.right() <= drawer.right(), "ungrounded card {card:?} overflows drawer {drawer:?}");
    assert!(chip.right() <= card.right(), "ungrounded chip {chip:?} overflows card {card:?}");
    assert!(
        chip_line.size.width > gpui_kit::px(0.) && chip_line.right() <= chip.right(),
        "ungrounded line suffix {chip_line:?} is cut off in chip {chip:?}"
    );

    // Hovering a chip with an ultra-long path renders a wrapped tooltip inside the viewport.
    let hover = |cx: &mut VisualTestContext, pos| {
        cx.simulate_mouse_move(pos, None, Modifiers::default());
        cx.executor().advance_clock(Duration::from_secs(1));
        cx.run_until_parked();
        cx.update(|window, cx| {
            window.draw(cx).clear(cx);
            window.draw(cx).clear(cx);
        });
    };

    edit_finding(&view, cx, |finding| {
        finding.path = "src/a.rs".into();
        finding.line = 2;
        finding.grounded = true;
    });
    draw(cx);
    let short_chip_bounds = cx.debug_bounds("guide-critique-0").expect("short chip");
    hover(cx, short_chip_bounds.center());
    let short_tip =
        cx.debug_bounds("guide-critique-0-tooltip").expect("short chip tooltip rendered");

    // Move mouse away to dismiss before testing the ultra-long path.
    cx.simulate_mouse_move(
        gpui_kit::point(gpui_kit::px(0.), gpui_kit::px(0.)),
        None,
        Modifiers::default(),
    );
    draw(cx);

    let huge_path = format!("src/{}.rs", "W".repeat(200));
    edit_finding(&view, cx, |finding| {
        finding.path = huge_path;
        finding.line = 42;
        finding.grounded = true;
    });
    draw(cx);
    let huge_chip = cx.debug_bounds("guide-critique-0").expect("huge chip");
    assert!(huge_chip.right() <= card.right(), "huge chip {huge_chip:?} overflows card {card:?}");
    hover(cx, huge_chip.center());
    let viewport = cx.update(|window, _| window.viewport_size());
    let huge_tip = cx.debug_bounds("guide-critique-0-tooltip").expect("huge chip tooltip rendered");
    assert!(
        huge_tip.left() >= gpui_kit::px(0.) && huge_tip.right() <= viewport.width,
        "huge path tooltip {huge_tip:?} overflows viewport width {:?}",
        viewport.width
    );
    assert!(
        huge_tip.size.height > short_tip.size.height,
        "huge path tooltip {huge_tip:?} did not wrap taller than short tooltip {short_tip:?}"
    );

    // A malformed path full of newlines flattens them so the tooltip stays within the viewport.
    cx.simulate_mouse_move(
        gpui_kit::point(gpui_kit::px(0.), gpui_kit::px(0.)),
        None,
        Modifiers::default(),
    );
    draw(cx);
    let multiline_path = format!("missing.rs{}tail.rs", "\n".repeat(100));
    edit_finding(&view, cx, |finding| {
        finding.path = multiline_path;
        finding.line = 17;
        finding.grounded = false;
    });
    draw(cx);
    let multiline_chip = cx.debug_bounds("guide-critique-0").expect("multiline chip");
    hover(cx, multiline_chip.center());
    let multiline_tip =
        cx.debug_bounds("guide-critique-0-tooltip").expect("multiline tooltip rendered");
    assert!(
        multiline_tip.bottom() <= viewport.height,
        "multiline path tooltip {multiline_tip:?} overflows viewport height {:?}",
        viewport.height
    );

    // A multi-thousand-character ungrounded path stays within viewport height with warning visible.
    cx.simulate_mouse_move(
        gpui_kit::point(gpui_kit::px(0.), gpui_kit::px(0.)),
        None,
        Modifiers::default(),
    );
    draw(cx);
    let giant_path = format!("src/{}final_target.rs", "segment/".repeat(600));
    edit_finding(&view, cx, |finding| {
        finding.path = giant_path;
        finding.line = 2109;
        finding.grounded = false;
    });
    draw(cx);
    let giant_chip = cx.debug_bounds("guide-critique-0").expect("giant chip");
    hover(cx, giant_chip.center());
    let giant_tip = cx.debug_bounds("guide-critique-0-tooltip").expect("giant tooltip rendered");
    let giant_warn =
        cx.debug_bounds("guide-critique-0-tooltip-warning").expect("giant warning rendered");
    assert!(
        giant_tip.left() >= gpui_kit::px(0.) && giant_tip.right() <= viewport.width,
        "giant path tooltip {giant_tip:?} overflows viewport width {:?}",
        viewport.width
    );
    assert!(
        giant_tip.top() >= gpui_kit::px(0.) && giant_tip.bottom() <= viewport.height,
        "giant path tooltip {giant_tip:?} overflows viewport height {:?}",
        viewport.height
    );
    assert!(
        giant_warn.bottom() <= viewport.height,
        "giant path warning {giant_warn:?} overflows viewport height {:?}",
        viewport.height
    );

    // Long path without a line number also stays within the card and omits the line suffix.
    edit_finding(&view, cx, |finding| {
        finding.path = long_path.into();
        finding.line = 0;
        finding.grounded = true;
    });
    draw(cx);
    let card = cx.debug_bounds("guide-critique-card-0").expect("no-line card bounds");
    let chip = cx.debug_bounds("guide-critique-0").expect("no-line chip bounds");
    assert!(chip.right() <= card.right(), "no-line chip {chip:?} overflows card {card:?}");
    assert!(cx.debug_bounds("guide-critique-0-line").is_none());
}

#[gpui_kit::test]
fn overview_and_guide_tabs_are_separated_and_guide_scrolls(cx: &mut TestAppContext) {
    use gpui_kit::{ScrollDelta, ScrollEvent, ScrollSource, TouchPhase, point, px};

    let gh = FakeGh::new(false);
    std::fs::write(gh.dir.path().join("pr.diff"), TWO_FILE_DIFF).unwrap();
    let data = tempfile::tempdir().unwrap();
    let paths = Paths::new(data.path());
    let runner = ScriptedAgent::for_guide_builds(vec![]);
    let (view, cx) = open_empty_view(cx, &gh, &paths, runner);

    // Without a generated guide, only Overview and Changes tabs are shown.
    view.update(cx, |view, cx| view.select(("o".into(), "r".into(), 7), cx));
    eventually(cx, "PR detail loads on Overview without a guide", |cx| {
        view.read_with(cx, |view, _| matches!(view.detail, Some(Ok(_))))
    });
    assert!(cx.debug_bounds("review-page-overview").is_some());
    assert!(cx.debug_bounds("review-page-changes").is_some());
    assert!(cx.debug_bounds("review-page-guide").is_none());
    assert!(cx.debug_bounds("review-overview").is_some());
    assert!(cx.debug_bounds("guide-brief").is_none());

    // Asking for Page::Guide without a guide falls back to Overview.
    view.update(cx, |view, cx| view.show_page(Page::Guide, cx));
    cx.run_until_parked();
    view.read_with(cx, |view, _| assert!(view.page == Page::Overview));

    // Once a guide is generated, the Guide tab appears and separates the brief
    // from Overview, with its own scrollable viewport.
    let mut long_guide = guide();
    long_guide.orientation.narrow_background = (0..80)
        .map(|i| format!("Background paragraph line {i} explaining the change."))
        .collect::<Vec<_>>()
        .join("\n\n");
    view.update(cx, |view, cx| view.set_guide(long_guide, true, cx));
    cx.run_until_parked();

    assert!(cx.debug_bounds("review-page-guide").is_some());
    assert!(cx.debug_bounds("review-overview").is_some());
    assert!(cx.debug_bounds("guide-brief").is_none());

    click(cx, "review-page-guide");
    assert!(cx.debug_bounds("review-guide").is_some());
    assert!(cx.debug_bounds("guide-brief").is_some());
    assert!(cx.debug_bounds("review-overview").is_none());

    // Scroll the Guide tab with mouse wheel and arrow/Home keys.
    view.update_in(cx, |view, window, cx| view.focus.focus(window, cx));
    let guide_bounds = cx.debug_bounds("review-guide").expect("review-guide drawn");
    let max_guide = view.read_with(cx, |view, _| f32::from(view.guide_scroll.max_offset().y));
    assert!(max_guide > 100., "guide page must have scrollable overflow, got {max_guide}");

    cx.simulate_event(ScrollEvent {
        position: guide_bounds.center(),
        delta: ScrollDelta::Pixels(point(px(0.), px(-120.))),
        modifiers: Modifiers::default(),
        touch_phase: TouchPhase::Moved,
        source: ScrollSource::Pointer,
    });
    cx.run_until_parked();
    let after_wheel = view.read_with(cx, |view, _| f32::from(view.guide_scroll.offset().y));
    assert!(after_wheel < -50., "mouse wheel should scroll guide down, got {after_wheel}");

    cx.simulate_keystrokes("down");
    cx.run_until_parked();
    let after_down = view.read_with(cx, |view, _| f32::from(view.guide_scroll.offset().y));
    assert!(after_down < after_wheel, "down arrow should scroll guide further");

    cx.simulate_keystrokes("home");
    cx.run_until_parked();
    let at_top = view.read_with(cx, |view, _| f32::from(view.guide_scroll.offset().y));
    assert_eq!(at_top, 0., "home should return guide to top");

    // Switching back to Overview returns to the PR Overview cleanly.
    click(cx, "review-page-overview");
    assert!(cx.debug_bounds("review-overview").is_some());
    assert!(cx.debug_bounds("review-guide").is_none());
    assert!(cx.debug_bounds("guide-brief").is_none());
}

#[test]
fn diagram_pages_are_private_and_open_from_any_folder() {
    use std::os::unix::fs::PermissionsExt as _;

    let data = tempfile::tempdir().unwrap();
    let root = data.path().join("tempest#dev 100%");
    let paths = Paths::new(&root);
    // A folder an earlier version made is closed to others too.
    std::fs::create_dir_all(paths.mermaid_diagrams_dir()).unwrap();
    let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
    let dir = paths.mermaid_diagrams_dir();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();

    let url = super::write_mermaid_page(&paths, "Graph", "flowchart LR").unwrap();
    assert!(!url.contains('#'), "{url}");
    let page = tempest_core::url_utils::file_url_to_path(&url).unwrap();
    assert_eq!(page.parent(), Some(dir.as_path()));
    assert!(std::fs::read_to_string(&page).unwrap().contains("flowchart LR"));
    assert_eq!((mode(&dir), mode(&page)), (0o700, 0o600));
}

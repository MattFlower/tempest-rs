use std::path::{Path, PathBuf};
use std::sync::Arc;

use gpui_kit::{Entity, TestAppContext, VisualTestContext};
use parking_lot::Mutex;
use tempest_core::arch::gardener::{
    GardenRunReport, GardenStage, SurvivorDetails, SurvivorSummary,
};
use tempest_core::arch::review_page::ReviewDiff;
use tempest_core::arch::scan::{ArchCandidate, Signal};

use super::*;

const POLICY: &str = "version = 1\n[[modules]]\nname = \"core\"\npaths = [\"core/**\"]\n\
                      [[modules]]\nname = \"ui\"\npaths = [\"ui/**\"]\nallow_deps = [\"core\"]\n";

fn candidate(id: &str, subject: &str) -> ArchCandidate {
    serde_json::from_value(serde_json::json!({
        "candidate_id": id,
        "signal_kind": "DeleteDead",
        "files": ["core/old.ts"],
        "files_hash": format!("hash-{id}"),
        "subject": subject,
        "symbol": null,
        "line": null,
        "evidence": "Nothing imports it.",
        "recent_commits": 4,
        "caller_fanout": 0,
        "score": 12.0,
        "reference_checklist": [],
    }))
    .unwrap()
}

#[derive(Default)]
struct Fake {
    configured: Mutex<bool>,
    calls: Mutex<Vec<String>>,
    candidates: Mutex<Vec<ArchCandidate>>,
    /// Trunk has no policy yet: the policy is only in this checkout.
    no_policy_at_trunk: Mutex<bool>,
    survivors: Mutex<Vec<SurvivorSummary>>,
    fail_finish: bool,
    /// Scans still list a dismissed candidate (they read the cooldown first).
    stale_scans: bool,
    /// The survivor was edited after its gates ran.
    edited: bool,
}

impl Fake {
    fn calls(&self) -> Vec<String> {
        self.calls.lock().clone()
    }
    fn log(&self, call: String) {
        self.calls.lock().push(call);
    }
}

impl ArchBackend for Fake {
    fn configured(&self, _: &Path) -> bool {
        *self.configured.lock()
    }
    fn health(&self, _: &Path) -> Result<HealthSummary, String> {
        self.log("health".into());
        let survivors = self.survivors.lock().clone();
        Ok(HealthSummary {
            violations: vec![ViolationRow {
                kind: "Boundary",
                file: "core/a.ts".into(),
                line: 3,
                summary: "Imports ui/b.ts".into(),
                remediation: "Go through core's API.".into(),
            }],
            can_tighten: true,
            legacy_edges: 4,
            legacy_cycles: 1,
            max_open_worktrees: 2,
            open_worktrees: survivors.len(),
            survivors,
            hotspot_window_days: 30,
        })
    }
    fn candidates(&self, _: &Path) -> Result<Option<Vec<ArchCandidate>>, String> {
        self.log("candidates".into());
        if *self.no_policy_at_trunk.lock() {
            return Ok(None);
        }
        Ok(Some(self.candidates.lock().clone()))
    }
    fn propose(&self, _: &Path, refine: bool) -> Result<Proposal, String> {
        self.log(format!("propose refine={refine}"));
        Ok(Proposal {
            architecture_toml: POLICY.into(),
            mermaid: None,
            files: 9,
            legacy_edges: 4,
            legacy_cycles: 1,
            refinement: "deterministic".into(),
            state: "s0".into(),
        })
    }
    fn measure(&self, _: &Path, toml: &str) -> Result<Measured, String> {
        self.log(format!("measure {}", toml.len()));
        Ok(Measured { legacy_edges: 2, legacy_cycles: 0, mermaid: "flowchart LR".into() })
    }
    fn confirm(&self, _: &Path, toml: &str, state: &str) -> Result<(usize, usize), String> {
        self.log(format!("confirm {} {state}", toml.len()));
        *self.configured.lock() = true;
        Ok((4, 1))
    }
    fn tighten(&self, _: &Path) -> Result<(usize, usize), String> {
        self.log("tighten".into());
        Ok((3, 1))
    }
    fn dismiss_candidate(&self, _: &Path, c: &ArchCandidate) -> Result<(), String> {
        self.log(format!("dismiss {}", c.candidate_id));
        if !self.stale_scans {
            self.candidates.lock().retain(|k| k.candidate_id != c.candidate_id);
        }
        Ok(())
    }
    fn garden(
        &self,
        _: &Path,
        only: Option<(&str, &str)>,
        max: usize,
        progress: &dyn Fn(GardenStage),
    ) -> Result<Vec<GardenRunReport>, String> {
        self.log(format!("garden only={only:?} max={max}"));
        let c = self.candidates.lock().first().cloned().unwrap();
        progress(GardenStage::Scanning);
        progress(GardenStage::Triage { subject: c.subject.clone() });
        progress(GardenStage::Finished { subject: c.subject.clone(), status: "survived".into() });
        self.survivors.lock().push(SurvivorSummary {
            worktree: "/w/arch-1".into(),
            title: "Delete old".into(),
            signal: Signal::DeleteDead,
            subject: c.subject.clone(),
        });
        Ok(vec![
            serde_json::from_value(serde_json::json!({
                "run_id": "r1", "base": "abc", "candidate": c, "status": "survived",
                "triage": null, "steps": [], "reviews": [], "asks": [], "worktree": null,
                "review_page": null, "detail": "",
            }))
            .unwrap(),
        ])
    }
    fn survivor(&self, tree: &Path) -> Result<SurvivorDetails, String> {
        self.log(format!("survivor {}", tree.display()));
        Ok(SurvivorDetails {
            worktree: tree.into(),
            title: "Delete old".into(),
            base: "0123456789abcdef".into(),
            candidate: candidate("c1", "core/old.ts"),
            report: None,
            edited: self.edited,
            ratchet_delta: "Legacy edges 4 → 3. Recorded cycles 1 → 1.".into(),
            changes: ReviewDiff {
                semantic: vec![("core/a.ts".into(), "@@ -1 +1 @@\n-old\n+new".into())],
                moves: vec![(
                    "Moved fn helper verbatim: core/a.ts:1–3 → core/b.ts:4–6".into(),
                    "fn helper() {}".into(),
                )],
                move_targets: vec![("core/b.ts".into(), 4)],
                deleted: vec![],
                import_updates: 1,
                imports: vec![("ui/c.ts".into(), "-import x\n+import y".into())],
            },
        })
    }
    fn finish(&self, tree: &Path, apply: bool) -> Result<String, String> {
        self.log(format!("finish {} apply={apply}", tree.display()));
        if self.fail_finish {
            return Err("The survivor has changed since review".into());
        }
        self.survivors.lock().clear();
        Ok(if apply { "Applied." } else { "Dismissed." }.into())
    }
}

type Opened<'a> =
    (Entity<ArchitectureView>, &'a mut VisualTestContext, Arc<Mutex<Vec<ArchitectureViewEvent>>>);

fn open<'a>(fake: Arc<Fake>, root: &str, cx: &'a mut TestAppContext) -> Opened<'a> {
    open_in(fake, root, root, cx)
}

/// The screen for worktree `root` of repository `repo`.
fn open_in<'a>(fake: Arc<Fake>, root: &str, repo: &str, cx: &'a mut TestAppContext) -> Opened<'a> {
    cx.update(gpui_kit::init);
    let (root, repo) = (root.to_owned(), repo.to_owned());
    let (view, cx) = cx
        .add_window_view(|window, cx| ArchitectureView::with_backend(fake, root, repo, window, cx));
    let events = Arc::new(Mutex::new(Vec::new()));
    let sink = events.clone();
    cx.update(|_, cx| {
        cx.subscribe(&view, move |_, event: &ArchitectureViewEvent, _| {
            sink.lock().push(event.clone())
        })
        .detach();
    });
    cx.run_until_parked();
    (view, cx, events)
}

#[gpui_kit::test]
fn bootstrapping_writes_nothing_until_the_owner_confirms(cx: &mut TestAppContext) {
    let fake = Arc::new(Fake::default());
    let (view, cx, _) = open(fake.clone(), "/repo/bootstrap", cx);
    view.read_with(cx, |v, _| assert_eq!(v.page_name(), "uninitialized"));

    view.update(cx, |v, cx| v.bootstrap(true, cx));
    view.read_with(cx, |v, _| assert_eq!(v.page_name(), "proposing"));
    cx.run_until_parked();
    view.read_with(cx, |v, _| assert_eq!(v.page_name(), "proposal"));
    assert_eq!(fake.calls(), ["propose refine=true"]);

    // The editor holds the proposal once painted.
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
    view.read_with(cx, |v, cx| assert_eq!(v.editor.read(cx).value(), POLICY));

    // A policy that does not parse cannot be confirmed.
    view.update_in(cx, |v, window, cx| {
        v.editor.update(cx, |e, cx| e.set_value("version = ", window, cx));
    });
    cx.run_until_parked();
    view.update(cx, |v, cx| v.confirm_proposal(cx));
    cx.run_until_parked();
    assert!(!fake.calls().iter().any(|c| c.starts_with("confirm")));

    // The owner's edit is what gets written.
    let edited = POLICY.replace("name = \"ui\"", "name = \"front\"");
    view.update_in(cx, |v, window, cx| {
        v.editor.update(cx, |e, cx| e.set_value(edited.clone(), window, cx));
    });
    cx.run_until_parked();
    view.read_with(cx, |v, _| {
        let Page::Proposal(page) = &v.page else { panic!("left the proposal") };
        let names: Vec<_> =
            page.modules.as_ref().unwrap().iter().map(|m| m.name.as_str()).collect();
        assert_eq!(names, ["core", "front"]);
        // The counts still describe the proposal, so it cannot be confirmed yet.
        assert_eq!(page.proposal.legacy_edges, 4);
        assert_ne!(page.measured, page.toml);
    });
    view.update(cx, |v, cx| v.confirm_proposal(cx));
    cx.run_until_parked();
    assert!(!fake.calls().iter().any(|c| c.starts_with("confirm")));

    // Once editing pauses, the preview measures the edited policy.
    cx.executor().advance_clock(PREVIEW_DELAY * 2);
    cx.run_until_parked();
    assert!(fake.calls().contains(&format!("measure {}", edited.len())));
    view.read_with(cx, |v, _| {
        let Page::Proposal(page) = &v.page else { panic!("left the proposal") };
        assert_eq!((page.proposal.legacy_edges, page.proposal.legacy_cycles), (2, 0));
        assert_eq!(page.measured, page.toml);
    });
    view.update(cx, |v, cx| v.confirm_proposal(cx));
    cx.run_until_parked();
    assert!(fake.calls().contains(&format!("confirm {} s0", edited.len())));
    view.read_with(cx, |v, _| {
        assert_eq!(v.page_name(), "dashboard");
        assert!(v.notice().is_some_and(|n| n.contains("ratchet frozen")), "{:?}", v.notice());
    });
    assert!(fake.calls().contains(&"health".to_owned()));
}

fn click(cx: &mut VisualTestContext, selector: &'static str) {
    let at = cx.debug_bounds(selector).unwrap_or_else(|| panic!("{selector} is drawn")).center();
    cx.simulate_click(at, gpui_kit::Modifiers::default());
    cx.run_until_parked();
}

fn canvas_size(cx: &mut VisualTestContext) -> (f32, f32) {
    let b = cx.debug_bounds("arch-diagram-canvas").expect("the graph is drawn");
    (f32::from(b.size.width), f32::from(b.size.height))
}

#[gpui_kit::test]
fn the_dependency_graph_zooms_and_pops_out(cx: &mut TestAppContext) {
    let fake = Arc::new(Fake::default());
    let (view, cx, events) = open(fake.clone(), "/repo/graph", cx);
    view.update(cx, |v, cx| v.bootstrap(false, cx));
    cx.run_until_parked();
    // A proposal without a graph offers neither zoom nor Pop Out.
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
    assert!(cx.debug_bounds("arch-diagram-pop-out").is_none());
    assert!(cx.debug_bounds("arch-diagram-zoom-in").is_none());

    // A graph wider than the column starts at its own size, not squeezed.
    view.update(cx, |v, cx| {
        let Page::Proposal(page) = &mut v.page else { panic!("no proposal") };
        page.proposal.mermaid = Some("flowchart LR\n  core --> ui".into());
        v.diagram =
            Diagram::Ready { image: tempest_ui::assets::app_icon(), width: 1400., height: 320. };
        cx.notify();
    });
    cx.run_until_parked();
    let (w, h) = canvas_size(cx);
    assert!((w - 1400.).abs() < 2. && (h - 320.).abs() < 2., "{w}x{h}");

    click(cx, "arch-diagram-zoom-in");
    view.read_with(cx, |v, _| assert_eq!(v.diagram_zoom(), DiagramZoom::Scale(1.25)));
    let (w, _) = canvas_size(cx);
    assert!((w - 1750.).abs() < 2., "{w}");

    click(cx, "arch-diagram-zoom-out");
    click(cx, "arch-diagram-zoom-out");
    view.read_with(cx, |v, _| assert_eq!(v.diagram_zoom(), DiagramZoom::Scale(0.75)));

    // Fit shows it whole in the box; the percentage puts it back at 100%.
    click(cx, "arch-diagram-zoom-fit");
    view.read_with(cx, |v, _| assert_eq!(v.diagram_zoom(), DiagramZoom::Fit));
    let frame = cx.debug_bounds("arch-diagram").expect("the box is drawn");
    let (w, _) = canvas_size(cx);
    assert!(w <= f32::from(frame.size.width), "{w} fits {:?}", frame.size);
    click(cx, "arch-diagram-zoom-reset");
    view.read_with(cx, |v, _| assert_eq!(v.diagram_zoom(), DiagramZoom::Scale(1.)));

    // The smallest step is as far as it goes.
    view.update(cx, |v, cx| v.set_diagram_zoom(DiagramZoom::Scale(0.01), cx));
    view.read_with(cx, |v, _| {
        assert_eq!(v.diagram_zoom(), DiagramZoom::Scale(DiagramZoom::MIN_SCALE))
    });

    view.update(cx, |v, cx| v.set_diagram_zoom(DiagramZoom::Scale(f32::NAN), cx));
    view.read_with(cx, |v, _| {
        assert_eq!(v.diagram_zoom(), DiagramZoom::Scale(DiagramZoom::MIN_SCALE))
    });

    // A wheel over a graph with nothing below it pans sideways.
    view.update(cx, |v, cx| v.set_diagram_zoom(DiagramZoom::Scale(3.), cx));
    view.update(cx, |v, cx| {
        v.diagram =
            Diagram::Ready { image: tempest_ui::assets::app_icon(), width: 1400., height: 100. };
        cx.notify();
    });
    cx.run_until_parked();
    let at = cx.debug_bounds("arch-diagram").expect("the box is drawn").center();
    cx.simulate_event(gpui_kit::ScrollEvent {
        position: at,
        delta: gpui_kit::ScrollDelta::Pixels(gpui_kit::point(px(0.), px(-40.))),
        ..Default::default()
    });
    cx.run_until_parked();
    view.read_with(cx, |v, _| assert!(v.diagram_scroll.offset().x < px(0.)));

    // Fit from a small scale knows its own size at once, before it is laid out.
    view.update(cx, |v, cx| {
        v.diagram =
            Diagram::Ready { image: tempest_ui::assets::app_icon(), width: 200., height: 600. };
        v.set_diagram_zoom(DiagramZoom::Scale(0.25), cx);
        cx.notify();
    });
    cx.run_until_parked();
    view.update(cx, |v, cx| {
        v.set_diagram_zoom(DiagramZoom::Fit, cx);
        let fitted = v.fitted_scale().unwrap();
        assert!((fitted - 560. / 600.).abs() < 0.01, "{fitted}");
    });
    cx.run_until_parked();

    click(cx, "arch-diagram-pop-out");
    assert!(events.lock().contains(&ArchitectureViewEvent::PopOutDiagram {
        title: "graph dependency graph".into(),
        mermaid: "flowchart LR\n  core --> ui".into(),
    }));
}

#[gpui_kit::test]
fn a_discarded_proposal_changes_nothing(cx: &mut TestAppContext) {
    let fake = Arc::new(Fake::default());
    let (view, cx, _) = open(fake.clone(), "/repo/discard", cx);
    view.update(cx, |v, cx| v.bootstrap(false, cx));
    cx.run_until_parked();
    view.update(cx, |v, cx| v.discard_proposal(cx));
    cx.run_until_parked();
    view.read_with(cx, |v, _| assert_eq!(v.page_name(), "uninitialized"));
    assert_eq!(fake.calls(), ["propose refine=false"]);
}

#[gpui_kit::test]
fn the_dashboard_tightens_and_dismisses_candidates(cx: &mut TestAppContext) {
    let fake = Arc::new(Fake::default());
    *fake.configured.lock() = true;
    *fake.candidates.lock() = vec![candidate("c1", "core/old.ts"), candidate("c2", "core/x.ts")];
    let (view, cx, _) = open(fake.clone(), "/repo/dashboard", cx);
    view.read_with(cx, |v, _| {
        assert_eq!(v.page_name(), "dashboard");
        assert!(matches!(&v.health, Load::Ready(h) if h.can_tighten && h.violations.len() == 1));
        assert!(matches!(&v.candidates, Load::Ready(c) if c.len() == 2));
    });

    view.update(cx, |v, cx| v.dismiss_candidate("c2", cx));
    cx.run_until_parked();
    assert!(fake.calls().contains(&"dismiss c2".to_owned()));
    view.read_with(cx, |v, _| {
        assert!(matches!(&v.candidates, Load::Ready(c) if c.len() == 1));
    });

    view.update(cx, |v, cx| v.tighten(cx));
    cx.run_until_parked();
    assert!(fake.calls().contains(&"tighten".to_owned()));
    view.read_with(cx, |v, _| {
        assert!(v.notice().is_some_and(|n| n.contains("3 legacy edges")), "{:?}", v.notice());
        assert_eq!(v.churn(4), "4 commits in 30 days");
    });
}

#[gpui_kit::test]
fn a_scan_that_read_the_cooldown_first_does_not_bring_a_dismissal_back(cx: &mut TestAppContext) {
    let fake = Arc::new(Fake { stale_scans: true, ..Default::default() });
    *fake.configured.lock() = true;
    *fake.candidates.lock() = vec![candidate("c1", "core/old.ts"), candidate("c2", "core/x.ts")];
    let (view, cx, _) = open(fake.clone(), "/repo/stale-scan", cx);
    view.update(cx, |v, cx| v.dismiss_candidate("c2", cx));
    cx.run_until_parked();
    view.update(cx, |v, cx| v.refresh(cx));
    cx.run_until_parked();
    view.read_with(cx, |v, _| {
        let Load::Ready(list) = &v.candidates else { panic!("not scanned") };
        assert_eq!(list.iter().map(|c| c.candidate_id.as_str()).collect::<Vec<_>>(), ["c1"]);
    });
    // Once its files change, it is a candidate again.
    fake.candidates.lock()[1].files_hash = "hash-c2-changed".into();
    view.update(cx, |v, cx| v.refresh(cx));
    cx.run_until_parked();
    view.read_with(cx, |v, _| assert!(matches!(&v.candidates, Load::Ready(c) if c.len() == 2)));
}

#[gpui_kit::test]
fn a_policy_not_yet_at_trunk_explains_the_empty_queue(cx: &mut TestAppContext) {
    let fake = Arc::new(Fake::default());
    *fake.configured.lock() = true;
    *fake.no_policy_at_trunk.lock() = true;
    let (view, cx, _) = open(fake.clone(), "/repo/untracked", cx);
    view.read_with(cx, |v, _| {
        assert_eq!(v.page_name(), "dashboard");
        assert!(v.no_policy_at_trunk);
        assert!(matches!(&v.candidates, Load::Ready(c) if c.is_empty()));
    });
    assert!(cx.debug_bounds("arch-candidates-empty").is_some());
    // Once the policy is merged, a re-scan lists the queue.
    *fake.no_policy_at_trunk.lock() = false;
    *fake.candidates.lock() = vec![candidate("c1", "core/old.ts")];
    let rescan = cx.debug_bounds("arch-rescan").expect("Re-scan is drawn");
    cx.simulate_click(rescan.center(), gpui_kit::Modifiers::default());
    cx.run_until_parked();
    view.read_with(cx, |v, _| {
        assert!(!v.no_policy_at_trunk);
        assert!(matches!(&v.candidates, Load::Ready(c) if c.len() == 1));
    });
}

#[gpui_kit::test]
fn re_scan_notices_a_policy_that_went_away(cx: &mut TestAppContext) {
    let fake = Arc::new(Fake::default());
    *fake.configured.lock() = true;
    let (view, cx, _) = open(fake.clone(), "/repo/rescan", cx);
    view.read_with(cx, |v, _| assert_eq!(v.page_name(), "dashboard"));
    *fake.configured.lock() = false;
    let rescan = cx.debug_bounds("arch-rescan").expect("Re-scan is drawn");
    cx.simulate_click(rescan.center(), gpui_kit::Modifiers::default());
    cx.run_until_parked();
    view.read_with(cx, |v, _| assert_eq!(v.page_name(), "uninitialized"));
}

#[gpui_kit::test]
fn a_garden_run_reports_its_outcome_and_lists_the_survivor(cx: &mut TestAppContext) {
    let fake = Arc::new(Fake::default());
    *fake.configured.lock() = true;
    *fake.candidates.lock() = vec![candidate("c1", "core/old.ts")];
    // Started from a feature worktree, the run is kept under its repository,
    // where the sidebar's Gardening rows look for it.
    let (view, cx, events) = open_in(fake.clone(), "/repo/garden-feature", "/repo/garden", cx);
    // Another screen on the same repository, already open with no run.
    let other = cx.update(|window, cx| {
        let fake = fake.clone();
        cx.new(|cx| {
            ArchitectureView::with_backend(
                fake,
                "/repo/garden".into(),
                "/repo/garden".into(),
                window,
                cx,
            )
        })
    });
    cx.run_until_parked();
    other.read_with(cx, |v, _| {
        assert!(matches!(&v.health, Load::Ready(h) if h.survivors.is_empty()))
    });

    view.update(cx, |v, cx| v.run_gardener(Some("c1".into()), cx));
    assert!(garden_run("/repo/garden").is_some(), "kept under the repository");
    assert!(garden_run("/repo/garden-feature").is_none());
    view.read_with(cx, |v, _| assert!(v.render_garden_progress().is_some(), "progress is shown"));
    cx.run_until_parked();
    assert!(fake.calls().contains(&"garden only=Some((\"c1\", \"hash-c1\")) max=1".to_owned()));
    assert!(garden_run("/repo/garden").is_none(), "the finished run is collected once");
    view.read_with(cx, |v, _| {
        assert!(!v.gardening());
        assert!(v.notice().is_some_and(|n| n.contains("core/old.ts survived")), "{:?}", v.notice());
        assert!(matches!(&v.health, Load::Ready(h) if h.survivors.len() == 1));
    });
    assert!(events.lock().contains(&ArchitectureViewEvent::WorktreesChanged));
    // The other screen heard of the run and lists its survivor too.
    other.read_with(cx, |v, _| {
        assert!(matches!(&v.health, Load::Ready(h) if h.survivors.len() == 1));
    });

    // A sweep runs as many candidates as there are free slots.
    view.update(cx, |v, cx| v.run_gardener(None, cx));
    cx.run_until_parked();
    assert!(fake.calls().contains(&"garden only=None max=1".to_owned()));
}

#[gpui_kit::test]
fn a_survivor_is_applied_or_dismissed_in_one_click(cx: &mut TestAppContext) {
    for apply in [true, false] {
        let fake = Arc::new(Fake::default());
        *fake.configured.lock() = true;
        let root = format!("/repo/survivor-{apply}");
        let (view, cx, events) = open(fake.clone(), &root, cx);
        view.update(cx, |v, cx| v.open_survivor("/w/arch-1".into(), cx));
        cx.run_until_parked();
        view.read_with(cx, |v, _| {
            assert_eq!(v.page_name(), "survivor");
            let Page::Survivor(page) = &v.page else { unreachable!() };
            let Load::Ready(d) = &page.details else { panic!("not loaded") };
            assert_eq!(d.changes.semantic.len(), 1);
            assert!(!page.mechanical_open, "moves start collapsed");
        });
        view.update(cx, |v, cx| v.finish_survivor(apply, cx));
        cx.run_until_parked();
        assert!(fake.calls().contains(&format!("finish /w/arch-1 apply={apply}")));
        let message = if apply { "Applied." } else { "Dismissed." };
        view.read_with(cx, |v, _| {
            assert_eq!(v.page_name(), "dashboard");
            assert_eq!(v.notice(), Some(message));
        });
        assert!(events.lock().contains(&ArchitectureViewEvent::SurvivorFinished {
            tree: "/w/arch-1".into(),
            outcome: Ok(message.into()),
        }));
    }
}

#[gpui_kit::test]
fn an_edited_survivor_can_be_neither_applied_nor_dismissed(cx: &mut TestAppContext) {
    let fake = Arc::new(Fake { edited: true, ..Default::default() });
    *fake.configured.lock() = true;
    let (view, cx, _) = open(fake.clone(), "/repo/edited", cx);
    view.update(cx, |v, cx| v.open_survivor("/w/arch-3".into(), cx));
    cx.run_until_parked();
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
    cx.debug_bounds("arch-survivor-edited").expect("the warning is drawn");
    for button in ["arch-survivor-apply", "arch-survivor-dismiss"] {
        let at = cx.debug_bounds(button).expect("the button is drawn").center();
        cx.simulate_click(at, gpui_kit::Modifiers::default());
        cx.run_until_parked();
    }
    for apply in [true, false] {
        view.update(cx, |v, cx| v.finish_survivor(apply, cx));
        cx.run_until_parked();
    }
    assert!(!fake.calls().iter().any(|c| c.starts_with("finish")));
}

#[gpui_kit::test]
fn a_survivor_that_cannot_be_finished_stays_on_screen(cx: &mut TestAppContext) {
    let fake = Arc::new(Fake { fail_finish: true, ..Default::default() });
    *fake.configured.lock() = true;
    let (view, cx, events) = open(fake.clone(), "/repo/survivor-fails", cx);
    view.update(cx, |v, cx| v.open_survivor("/w/arch-2".into(), cx));
    cx.run_until_parked();
    view.update(cx, |v, cx| v.finish_survivor(true, cx));
    cx.run_until_parked();
    view.read_with(cx, |v, _| {
        assert_eq!(v.survivor_tree(), Some("/w/arch-2"));
        assert!(v.error().is_some_and(|e| e.contains("changed since review")));
    });
    assert!(
        events
            .lock()
            .iter()
            .any(|e| matches!(e, ArchitectureViewEvent::SurvivorFinished { outcome: Err(_), .. }))
    );
}

#[test]
fn patches_link_to_what_can_be_opened() {
    assert_eq!(file_target("notes:12", &[]), Some(("notes:12".into(), None)));
    assert_eq!(file_target("core/a.ts", &["core/a.ts".into()]), None);
}

#[test]
fn stages_advance_in_order() {
    let s = |subject: &str| subject.to_owned();
    let order = [
        GardenStage::Scanning,
        GardenStage::Triage { subject: s("x") },
        GardenStage::Worktree { subject: s("x") },
        GardenStage::Building { subject: s("x") },
        GardenStage::Gates { subject: s("x") },
        GardenStage::Review { subject: s("x") },
    ];
    let indexes: Vec<_> = order.iter().map(stage_index).collect();
    assert_eq!(indexes, [0, 1, 2, 3, 4, 5].map(Some));
    // A candidate that ended (perhaps at triage) marks no stage as passed.
    let ended = GardenStage::Finished { subject: s("x"), status: "Drop".into() };
    assert_eq!(stage_index(&ended), None);
    assert_eq!(stage_subject(&order[1]), Some("x"));
}

#[test]
fn outcomes_say_what_happened() {
    let mut r: GardenRunReport = serde_json::from_value(serde_json::json!({
        "run_id": "r", "base": "b", "candidate": candidate("c", "a.ts"), "status": "discarded",
        "triage": null, "steps": [], "reviews": [], "asks": [], "worktree": null,
        "review_page": null, "detail": "Gate 4: tests failed",
    }))
    .unwrap();
    assert_eq!(garden_outcome(&r), "a.ts was discarded: Gate 4: tests failed");
    // A detail of several lines stays on the candidate's one line.
    r.detail = "prepare failed\nb.ts survived all five gates".into();
    assert_eq!(
        garden_outcome(&r),
        "a.ts was discarded: prepare failed b.ts survived all five gates"
    );
    r.candidate.subject = "src/a\nb.ts → src/core.ts".into();
    assert!(!garden_outcome(&r).contains('\n'));
    r.candidate.subject = "a.ts".into();
    r.status = "Drop".into();
    r.detail = "No behavior-preserving move proposed".into();
    assert_eq!(garden_outcome(&r), "a.ts was dropped: No behavior-preserving move proposed");
    r.status = "DeferredContractOrSize".into();
    r.detail = "pub mod usage".into();
    assert_eq!(
        garden_outcome(&r),
        "a.ts was deferred (public contract or too large): pub mod usage"
    );
    r.status = "survived".into();
    assert_eq!(garden_outcome(&r), "a.ts survived all five gates and waits for review.");
    let _ = PathBuf::new();
}

//! The app on a scratch repository, for tests that drive it.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use gpui_kit::{AppContext, Entity, TestAppContext, VisualTestContext};
use tempest_core::config::{Paths, save_repo_paths};

use super::AppView;

pub(super) fn git(dir: &Path, args: &[&str]) {
    let done = std::process::Command::new("git").args(args).current_dir(dir).output().unwrap();
    assert!(done.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&done.stderr));
}

/// An in-memory snapshot of a pre-initialized git repository (`notes.txt`, one
/// commit on `main`), built once per test binary and materialized directly into
/// each test's scratch directory without touching a shared template directory
/// on disk or spawning six `git` processes per `app_on_repo` call.
struct TemplateRepo {
    dirs: Vec<PathBuf>,
    files: Vec<(PathBuf, Vec<u8>)>,
}

impl TemplateRepo {
    fn snapshot(root: &Path) -> Self {
        fn walk(
            root: &Path,
            dir: &Path,
            dirs: &mut Vec<PathBuf>,
            files: &mut Vec<(PathBuf, Vec<u8>)>,
        ) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let entry = entry.unwrap();
                let kind = entry.file_type().unwrap();
                let path = entry.path();
                let rel = path.strip_prefix(root).unwrap().to_path_buf();
                if kind.is_dir() {
                    dirs.push(rel);
                    walk(root, &path, dirs, files);
                } else if kind.is_file() {
                    files.push((rel, std::fs::read(&path).unwrap()));
                }
            }
        }
        let mut dirs = Vec::new();
        let mut files = Vec::new();
        walk(root, root, &mut dirs, &mut files);
        Self { dirs, files }
    }

    fn write_to(&self, dst: &Path) {
        std::fs::create_dir_all(dst).unwrap();
        for dir in &self.dirs {
            std::fs::create_dir_all(dst.join(dir)).unwrap();
        }
        for (rel, bytes) in &self.files {
            std::fs::write(dst.join(rel), bytes).unwrap();
        }
    }
}

fn template_repo() -> &'static TemplateRepo {
    static TEMPLATE: OnceLock<TemplateRepo> = OnceLock::new();
    TEMPLATE.get_or_init(|| {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        let git_clean = |args: &[&str]| {
            let done = std::process::Command::new("git")
                .args(args)
                .current_dir(repo)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .output()
                .unwrap();
            assert!(
                done.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&done.stderr)
            );
        };
        git_clean(&["init", "--template=", "-q", "-b", "main"]);
        for (key, value) in
            [("user.name", "Tester"), ("user.email", "t@example.com"), ("commit.gpgsign", "false")]
        {
            git_clean(&["config", key, value]);
        }
        std::fs::write(repo.join("notes.txt"), "one\ntwo\n").unwrap();
        git_clean(&["add", "-A"]);
        git_clean(&["commit", "-q", "-m", "first"]);
        TemplateRepo::snapshot(repo)
    })
}

/// Wait for something that background work brings about.
pub(super) fn eventually(
    cx: &mut VisualTestContext,
    what: &str,
    mut done: impl FnMut(&mut VisualTestContext) -> bool,
) {
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut step = 0u32;
    loop {
        cx.run_until_parked();
        if done(cx) {
            return;
        }
        assert!(Instant::now() < deadline, "never happened: {what}");
        let wait = if step < 10 {
            Duration::from_millis(1)
        } else if step < 30 {
            Duration::from_millis(3)
        } else {
            Duration::from_millis(10)
        };
        step = step.saturating_add(1);
        std::thread::sleep(wait);
    }
}

/// Closes every window of a test's app when dropped, so that what is in
/// them is dropped too. GPUI's test harness ends a test with `App::quit`,
/// which the test platform ignores: without this a test's windows, their
/// views and every terminal in them (a shell on a PTY of its own) lived
/// until the test process exited, and a full run held hundreds of PTYs,
/// enough to run the machine out of them (`kern.tty.ptmx_max`). Skipped
/// when the test is panicking, since a second panic would abort the run.
pub(crate) struct ClosesWindows(TestAppContext);

impl ClosesWindows {
    pub(crate) fn new(cx: &TestAppContext) -> Self {
        ClosesWindows(cx.clone())
    }
}

impl Drop for ClosesWindows {
    fn drop(&mut self) {
        if std::thread::panicking() {
            return;
        }
        let cx = &mut self.0;
        for window in cx.windows() {
            cx.update(|app| {
                let _ = window.update(app, |_, window, _| window.remove_window());
            });
        }
        cx.run_until_parked();
    }
}

pub(crate) struct Scratch {
    /// First, so the windows are closed before the directory goes.
    pub _windows: ClosesWindows,
    /// Holds everything; removed when dropped.
    pub _dir: tempfile::TempDir,
    pub config: PathBuf,
    pub repo: PathBuf,
    /// The path of the repository's own worktree.
    pub worktree: String,
}

/// The app, keeping to itself, on a new git repository with one commit
/// (`notes.txt`), its worktree selected. New worktrees open with a
/// shell, never an agent, and files open in the built-in editor.
pub(super) fn app_on_repo(
    cx: &mut TestAppContext,
) -> (Scratch, Entity<AppView>, &mut VisualTestContext) {
    app_on_repo_with_root(cx, false)
}

/// Same as [`app_on_repo`], wrapped in GPUI Kit's production `Root` so
/// window-level key bindings (such as Tab traversal) run as they do in the app.
pub(crate) fn app_on_repo_in_root(
    cx: &mut TestAppContext,
) -> (Scratch, Entity<AppView>, &mut VisualTestContext) {
    app_on_repo_with_root(cx, true)
}

fn app_on_repo_with_root(
    cx: &mut TestAppContext,
    in_root: bool,
) -> (Scratch, Entity<AppView>, &mut VisualTestContext) {
    cx.update(gpui_kit::init);
    cx.update(|cx| cx.bind_keys(crate::browser_view::key_bindings()));
    cx.update(|cx| cx.bind_keys(crate::terminal_view::key_bindings()));
    cx.update(|cx| cx.bind_keys(crate::app_view::about_key_bindings()));
    cx.executor().allow_parking();
    let dir = tempfile::tempdir().unwrap();
    // The path as the tools report it, without symbolic links.
    let root = dir.path().canonicalize().unwrap();
    let (config, repo) = (root.join("config"), root.join("repo"));
    std::fs::create_dir_all(&config).unwrap();
    template_repo().write_to(&repo);
    std::fs::write(
        config.join("config.json"),
        r#"{"worktreeRoot":"/tmp","defaultPaneKind":"shell","editor":"monaco"}"#,
    )
    .unwrap();
    let paths = Paths::new(&config);
    let worktree = repo.to_string_lossy().into_owned();
    save_repo_paths(&paths, std::slice::from_ref(&worktree)).unwrap();
    let (view, cx) = if in_root {
        let mut inner = None;
        let (_root, cx) = cx.add_window_view(|window, cx| {
            let view = cx.new(|cx| AppView::with_paths(paths, false, window, cx));
            inner = Some(view.clone());
            gpui_kit::base::Root::new(view, window, cx)
        });
        (inner.unwrap(), cx)
    } else {
        cx.add_window_view(|window, cx| AppView::with_paths(paths, false, window, cx))
    };
    eventually(cx, "the repository is listed", |cx| {
        view.read_with(cx, |app, cx| !app.core.read(cx).repos.is_empty())
    });
    // No test may start an agent by leaving the default in place.
    view.read_with(cx, |app, cx| {
        assert_eq!(
            app.core.read(cx).config.default_pane_kind,
            Some(tempest_core::types::PaneTabKind::Shell)
        )
    });
    view.update_in(cx, |app, window, cx| app.select_worktree(&worktree, window, cx));
    cx.run_until_parked();
    let _windows = ClosesWindows::new(cx);
    (Scratch { _windows, _dir: dir, config, repo, worktree }, view, cx)
}

/// Add a second git worktree (`branch_name`) to `scratch.repo`, reload the app's
/// worktree list, and return the new worktree's canonical path.
pub(super) fn add_second_worktree(
    scratch: &Scratch,
    branch_name: &str,
    view: &Entity<AppView>,
    cx: &mut VisualTestContext,
) -> String {
    let wt_dir = scratch._dir.path().canonicalize().unwrap().join(format!("wt-{branch_name}"));
    git(&scratch.repo, &["worktree", "add", "-q", "-b", branch_name, &wt_dir.to_string_lossy()]);
    let wt_path = wt_dir.canonicalize().unwrap().to_string_lossy().into_owned();
    view.update(cx, |app, cx| app.refresh_worktrees(cx));
    eventually(cx, "second worktree is listed", |cx| {
        view.read_with(cx, |app, cx| {
            app.core.read(cx).worktrees.values().flatten().any(|w| w.path == wt_path)
        })
    });
    wt_path
}

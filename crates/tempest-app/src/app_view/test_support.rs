//! The app on a scratch repository, for tests that drive it.

use std::io::{BufRead as _, BufReader, Write as _};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use gpui_kit::{AppContext, Entity, TestAppContext, VisualTestContext};
use tempest_core::config::{Paths, save_repo_paths};
use tempest_term::hosted::SessionHost;

use super::AppView;
use crate::host_fs::test_support::ScratchHost;

pub(super) fn git(dir: &Path, args: &[&str]) {
    let done = std::process::Command::new("git").args(args).current_dir(dir).output().unwrap();
    assert!(done.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&done.stderr));
}

/// A pre-initialized git repository with one commit (`notes.txt`), created once
/// per test binary and copied into each test's scratch directory to avoid
/// spawning six `git` processes per `app_on_repo` call.
fn template_repo() -> &'static Path {
    static TEMPLATE: OnceLock<tempfile::TempDir> = OnceLock::new();
    TEMPLATE
        .get_or_init(|| {
            let dir = tempfile::tempdir().unwrap();
            let repo = dir.path();
            git(repo, &["init", "-q", "-b", "main"]);
            for (key, value) in [
                ("user.name", "Tester"),
                ("user.email", "t@example.com"),
                ("commit.gpgsign", "false"),
                // Nothing may write into the template in the background while
                // tests copy it.
                ("gc.auto", "0"),
                ("maintenance.auto", "false"),
                ("core.fsmonitor", "false"),
            ] {
                git(repo, &["config", key, value]);
            }
            std::fs::write(repo.join("notes.txt"), "one\ntwo\n").unwrap();
            git(repo, &["add", "-A"]);
            git(repo, &["commit", "-q", "-m", "first"]);
            dir
        })
        .path()
}

fn copy_dir_all(src: &Path, dst: &Path) {
    std::fs::create_dir_all(dst).unwrap();
    for entry in std::fs::read_dir(src).unwrap() {
        let entry = entry.unwrap();
        let kind = entry.file_type().unwrap();
        let target = dst.join(entry.file_name());
        if kind.is_dir() {
            copy_dir_all(&entry.path(), &target);
        } else if kind.is_file() {
            // A file git made for a moment (a lock, a cookie) may be gone by
            // now; the repository is whole without it.
            match std::fs::copy(entry.path(), &target) {
                Err(error)
                    if error.kind() == std::io::ErrorKind::NotFound && !entry.path().exists() => {}
                result => {
                    result.unwrap();
                }
            }
        }
    }
}

/// Wait for something that background work brings about.
/// A `ZDOTDIR` for a test that runs the real login shell without reading
/// anyone's start-up files. It holds an empty `.zshenv`: with no start-up
/// file at all, zsh as Linux distributions build it starts its
/// `zsh-newuser-install` menu, which waits for a key that never comes.
pub(super) fn empty_zdotdir(dir: PathBuf) -> PathBuf {
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(".zshenv"), "# Left empty for a test.\n").unwrap();
    dir
}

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
    /// Wrapper script that runs `jj` with an isolated `JJ_CONFIG` when set up
    /// for a Jujutsu repository.
    pub jj_path: Option<PathBuf>,
}

impl Scratch {
    /// Run `jj` in `self.repo` through the scratch repository's isolated
    /// wrapper (empty or test-specified `JJ_CONFIG`), never reading the user's
    /// own `jj` settings.
    pub(super) fn jj(&self, args: &[&str]) {
        let bin = self.jj_path.as_deref().unwrap_or_else(|| Path::new("jj"));
        run_jj(bin, &self.repo, args);
    }
}

fn run_jj(bin: &Path, dir: &Path, args: &[&str]) {
    let done = std::process::Command::new(bin).args(args).current_dir(dir).output().unwrap();
    if !done.status.success() {
        panic!(
            "{}: {}",
            tempest_core::redact::without_secrets_in_command("jj", args),
            tempest_core::redact::without_secrets_in_plain_output(&String::from_utf8_lossy(
                &done.stderr
            ))
        );
    }
}

fn sh_quote_bytes(path: &Path) -> Vec<u8> {
    use std::os::unix::ffi::OsStrExt;
    let mut out = Vec::new();
    out.push(b'\'');
    for &byte in path.as_os_str().as_bytes() {
        if byte == b'\'' {
            out.extend_from_slice(b"'\\''");
        } else {
            out.push(byte);
        }
    }
    out.push(b'\'');
    out
}

/// Write a `jj` wrapper script in `dir` that runs `real_jj` with
/// `JJ_CONFIG=/dev/null` and `XDG_CONFIG_HOME` inside `dir` (plus
/// `--config-file` when `jj_config` is non-empty, avoiding `JJ_CONFIG`'s `:`
/// path-list separator), so neither test setup nor the app it starts reads the
/// user's own `jj` settings.
fn isolated_jj_wrapper(dir: &Path, real_jj: &Path, jj_config: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let real_jj = std::path::absolute(real_jj).unwrap();
    let xdg_dir = dir.join("xdg");
    std::fs::create_dir_all(&xdg_dir).unwrap();
    let mut script = Vec::new();
    script.extend_from_slice(b"#!/bin/sh\nexec env JJ_CONFIG=/dev/null XDG_CONFIG_HOME=");
    script.extend_from_slice(&sh_quote_bytes(&xdg_dir));
    script.extend_from_slice(b" JJ_USER=Tester JJ_EMAIL=t@example.com ");
    script.extend_from_slice(&sh_quote_bytes(&real_jj));
    if !jj_config.is_empty() {
        let config_file = dir.join("jj.toml");
        std::fs::write(&config_file, jj_config).unwrap();
        script.extend_from_slice(b" --config-file ");
        script.extend_from_slice(&sh_quote_bytes(&config_file));
    }
    script.extend_from_slice(b" \"$@\"\n");
    let wrapper = dir.join("jj-isolated");
    std::fs::write(&wrapper, script).unwrap();
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
    wrapper
}

/// The app, keeping to itself, on a new git repository with one commit
/// (`notes.txt`), its worktree selected. New worktrees open with a
/// shell, never an agent, and files open in the built-in editor.
pub(super) fn app_on_repo(
    cx: &mut TestAppContext,
) -> (Scratch, Entity<AppView>, &mut VisualTestContext) {
    app_on_repo_with_root(cx, false, None, |_, _| {})
}

/// Same as [`app_on_repo`], on a Jujutsu repository: one with a `.git` folder
/// beside `.jj` if `colocated`. Both setup and the app run `jj` with an empty
/// `JJ_CONFIG`, never reading the user's own `jj` settings. None without `jj`.
pub(super) fn app_on_jj_repo(
    cx: &mut TestAppContext,
    colocated: bool,
) -> Option<(Scratch, Entity<AppView>, &mut VisualTestContext)> {
    app_on_jj_repo_with_config(cx, colocated, "")
}

/// Same as [`app_on_jj_repo`], with `jj_config` as the contents of the
/// isolated `JJ_CONFIG` file used by setup and by the app.
pub(super) fn app_on_jj_repo_with_config<'a>(
    cx: &'a mut TestAppContext,
    colocated: bool,
    jj_config: &str,
) -> Option<(Scratch, Entity<AppView>, &'a mut VisualTestContext)> {
    let Ok(real_jj) = tempest_core::config::PathResolver::default().resolve("jj", None) else {
        eprintln!("skipped: jj is not installed");
        return None;
    };
    Some(app_on_repo_with_root(cx, false, Some((&real_jj, jj_config)), |repo, jj| {
        if !colocated {
            std::fs::remove_dir_all(repo.join(".git")).unwrap();
        }
        let how = if colocated { "--colocate" } else { "--no-colocate" };
        run_jj(jj.expect("isolated jj wrapper"), repo, &["--quiet", "git", "init", how, "."]);
    }))
}

/// Same as [`app_on_repo`], wrapped in GPUI Kit's production `Root` so
/// window-level key bindings (such as Tab traversal) run as they do in the app.
pub(crate) fn app_on_repo_in_root(
    cx: &mut TestAppContext,
) -> (Scratch, Entity<AppView>, &mut VisualTestContext) {
    app_on_repo_with_root(cx, true, None, |_, _| {})
}

fn app_on_repo_with_root<'a>(
    cx: &'a mut TestAppContext,
    in_root: bool,
    jj: Option<(&Path, &str)>,
    set_up: impl FnOnce(&Path, Option<&Path>),
) -> (Scratch, Entity<AppView>, &'a mut VisualTestContext) {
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
    let jj_path = jj.map(|(real_jj, jj_config)| isolated_jj_wrapper(&config, real_jj, jj_config));
    copy_dir_all(template_repo(), &repo);
    set_up(&repo, jj_path.as_deref());
    let mut app_config = serde_json::json!({
        "worktreeRoot": "/tmp",
        "defaultPaneKind": "shell",
        "editor": "monaco",
    });
    if let Some(jj_path) = &jj_path {
        app_config["jjPath"] = serde_json::json!(jj_path);
    }
    std::fs::write(config.join("config.json"), app_config.to_string()).unwrap();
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
    (Scratch { _windows, _dir: dir, config, repo, worktree, jj_path }, view, cx)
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

/// Open `notes.txt` of a worktree in the built-in editor and type in it.
pub(super) fn edit_unsaved(
    view: &Entity<AppView>,
    worktree: &str,
    cx: &mut VisualTestContext,
) -> Entity<crate::editor_view::EditorView> {
    let file = std::path::Path::new(worktree).join("notes.txt").to_string_lossy().into_owned();
    view.update_in(cx, |app, window, cx| {
        app.select_worktree(worktree, window, cx);
        app.open_file(&file, None, None, window, cx);
    });
    let mut editor = None;
    eventually(cx, "the file is open", |cx| {
        editor = view.read_with(cx, |app, cx| {
            let editors = &app.core.read(cx).editors;
            editors.values().find(|editor| editor.read(cx).is_ready()).cloned()
        });
        editor.is_some()
    });
    let editor = editor.unwrap();
    editor.update_in(cx, |editor, window, cx| {
        editor.set_text_for_test("typed and not saved\n", window, cx);
    });
    editor
}

/// Give the scratch repository an archive script.
pub(super) fn set_archive_script(
    scratch: &Scratch,
    script: &str,
    view: &Entity<AppView>,
    cx: &mut VisualTestContext,
) {
    let manager = view.read_with(cx, |app, cx| app.core.read(cx).manager.clone().unwrap());
    let mut manager = manager.lock();
    let repo = scratch.repo.to_string_lossy();
    let mut settings = manager.repo_settings(&repo);
    settings.archive_script = script.to_owned();
    manager.save_repo_settings(&repo, &settings).unwrap();
}

/// A host that says it runs Linux, with a stand-in `claude` that writes
/// down what it was started with, and the repository's remote.
pub(super) fn linux_host(
    name: &str,
    scratch: &Scratch,
    view: &Entity<AppView>,
    cx: &mut VisualTestContext,
) -> Option<(ScratchHost, String)> {
    let Some(host) = ScratchHost::start_with_isolated_home(name) else {
        eprintln!("skipped: hc is not installed");
        return None;
    };
    let home = host.far_home.as_ref().unwrap().path().canonicalize().unwrap();
    let bin = home.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let claude = bin.join("claude");
    let script = "#!/bin/sh\nprintf '%s\\n' \"$@\" > .args.tmp && mv .args.tmp .args\nsleep 60\n";
    std::fs::write(&claude, script).unwrap();
    let mode = std::os::unix::fs::PermissionsExt::from_mode(0o755);
    std::fs::set_permissions(&claude, mode).unwrap();
    for profile in [".profile", ".zprofile", ".bash_profile"] {
        let line = format!("PATH={}:$PATH; export PATH\n", bin.display());
        std::fs::write(home.join(profile), line).unwrap();
    }
    let bare = scratch.repo.parent().unwrap().join("remote.git");
    git(&scratch.repo, &["clone", "-q", "--bare", ".", &bare.display().to_string()]);
    git(&scratch.repo, &["remote", "add", "origin", "git@example.test:team/app.git"]);
    let rewrite =
        format!("[url \"{}\"]\n\tinsteadOf = git@example.test:team/app.git\n", bare.display());
    std::fs::write(home.join(".gitconfig"), rewrite).unwrap();

    let home = home.display().to_string();
    let machines = host.client.machines().unwrap();
    view.update(cx, |app, cx| {
        app.core.update(cx, |core, cx| {
            core.host = Some(SessionHost::from_client(host.client.clone()));
            core.machines = machines;
            core.machines_answered(cx);
            core.pretend_linux("box", &home);
        })
    });
    Some((host, home))
}

/// A herdr-core that says nothing, connected to for as long as the stream is
/// kept.
pub(super) fn core_that_is_up() -> (SessionHost, UnixStream) {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("hc.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let greeted = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut hello = String::new();
        BufReader::new(stream.try_clone().unwrap()).read_line(&mut hello).unwrap();
        stream.write_all(b"{\"result\":{\"framed\":true}}\n").unwrap();
        stream
    });
    let client = tempest_hc::HcClient::connect_socket(&socket).unwrap();
    (SessionHost::from_client(client), greeted.join().unwrap())
}

/// A herdr-core that hung up: whatever it is asked fails at once.
pub(super) fn core_that_hung_up() -> SessionHost {
    let (host, stream) = core_that_is_up();
    drop(stream);
    while host.is_connected() {
        std::thread::sleep(Duration::from_millis(1));
    }
    host
}

/// Build a [`crate::terminal_view::TerminalView`] backed by a custom
/// [`tempest_term::Backend`] for tests without adding direct module edges to
/// `terminal_view`.
pub(super) fn terminal_view_with_backend<C: AppContext>(
    backend: Box<dyn tempest_term::Backend>,
    cx: &mut C,
) -> (Entity<crate::terminal_view::TerminalView>, tempest_term::Feeder) {
    let size = tempest_term::TermSize::new(80, 24);
    let (terminal, feeder, events) = tempest_term::Terminal::with_backend(size, 100, backend);
    let view = cx.new(|cx| crate::terminal_view::TerminalView::new(terminal, events, cx));
    (view, feeder)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_jj_redacts_credentials_from_command_and_stderr() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let fake_jj = dir.path().join("fake-jj");
        std::fs::write(
            &fake_jj,
            "#!/bin/sh\necho 'cannot open https://alice:sample-password@git.example/repo' >&2\nexit 1\n",
        )
        .unwrap();
        std::fs::set_permissions(&fake_jj, std::fs::Permissions::from_mode(0o755)).unwrap();

        let panicked = std::panic::catch_unwind(|| {
            run_jj(
                &fake_jj,
                dir.path(),
                &["git", "clone", "https://bob:arg-secret@git.example/repo"],
            );
        })
        .unwrap_err();
        let message = panicked
            .downcast_ref::<String>()
            .map(String::as_str)
            .or_else(|| panicked.downcast_ref::<&str>().copied())
            .unwrap_or_default();
        assert!(!message.contains("sample-password"), "stderr secret leaked: {message}");
        assert!(!message.contains("arg-secret"), "arg secret leaked: {message}");
        assert!(message.contains("git.example/repo"), "host/path should remain: {message}");
    }
}

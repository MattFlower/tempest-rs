# Testing the app, and running it for a look

Two ways to see the app do something without a person at the keyboard, and
when to use which. Read this before adding a feature to `tempest-app`.

## The harness: for anything that needs a click or a key

`crates/tempest-app/src/app_view/test_support.rs`:

```rust
let (scratch, view, cx) = app_on_repo(cx);   // a real AppView on a scratch git repository
view.update_in(cx, |app, window, cx| app.run_command("sidebar.files", window, cx));
eventually(cx, "the tree is listed", |cx| view.read_with(cx, |app, _| /* … */));
```

- `app_on_repo` makes a temporary directory with a config, a git repository
  and its default worktree, and an `AppView` built with
  `AppView::with_paths(paths, live = false, …)`.
- `live = false` means: no herdr-core, no seeding from an installed Tempest,
  no usage or subscription watchers, no onboarding, no layout saves. The
  config sets `"defaultPaneKind": "shell"` (and the harness asserts it), so
  **no agent is ever launched by a test**.
- Background work really runs (git, file listing), so wait with
  `eventually(cx, what, |cx| bool)` rather than `run_until_parked` alone.
- Input: `cx.simulate_keystrokes("cmd-f")`, `cx.simulate_input("text")`,
  `cx.simulate_click(point, modifiers)`, `simulate_mouse_down/move/up`,
  `cx.simulate_prompt_answer("Abandon")`.
- To find where something is, mark it: `marked(div(), "status-lsp")` in
  `status.rs` gives it a debug selector under `cfg(test)`, read back with
  `cx.debug_bounds("status-lsp")`.

The whole suite runs in parallel, often beside other suites on a busy
machine. What has made it unreliable, and what to do instead:

- **Windows outlive a test unless closed.** GPUI's harness ends a test with
  `App::quit`, which the test platform ignores, so a window and everything
  in it (terminals, with a shell on a PTY each) lived until the process
  exited, and a full run ran the machine out of PTYs. `app_on_repo`'s
  `Scratch` closes its windows when dropped (`ClosesWindows`); a test that
  makes its own window with `add_window_view` and starts terminals in it
  holds a `ClosesWindows` too (see `terminal_view.rs`).
- **Tests that need `hc`** look it up with `tempest_hc::find_hc_for_test()`,
  and a test of what only newer herdr-cores do starts with
  `tempest_hc::skipped_for_old_hc([0, 1, 22])` and returns if that is true:
  locally the test is skipped without `hc` or with an older one. CI sets
  `TEMPEST_REQUIRE_HC=1`, which makes both helpers — and the `jj` guard of
  `hc`-dependent placement tests — panic instead of skipping when `hc` (or
  `jj` for those placement tests) is missing, broken, or older than required,
  so skipped tests cannot silently pass there. Skipped local tests still count
  as passed, so before relying on a local run without `TEMPEST_REQUIRE_HC=1`,
  see that `hc --version` is at least the newest version any test asks for.
- **A herdr-core of a test's own is a `tempest_hc::ScratchCore`**:
  `ScratchCore::start` for one the test starts, `ScratchCore::watch` for
  one started some other way. It stops the core when dropped, also when
  the test panics. Make it after the scratch directory, so it is dropped
  first: once the directory is gone nothing can reach the core's socket,
  and it runs on for ever.
- **A far core (one a local core reaches through a stand-in for ssh) is a
  `ScratchCore::watch_far(…, &local)`.** Stopped while the local core still
  runs, it is started again by the local core reconnecting, every time.
  `watch_far` stops the local core first, waits for the programs it had
  started (its links) to end, then stops the far core.
- **Do not wait for a moment you cannot hold.** Polling with `eventually`
  for a state that lasts as long as a short `sleep` misses it on a loaded
  machine. Hold the state open instead, for example with a stand-in agent
  that waits for a file the test creates (`diff_comments.rs`).
- **A long-running child gets only its standard descriptors**
  (`keep_only_standard_descriptors`, in `tempest-core::process` and
  `tempest-lsp`). On macOS std makes a pipe and then marks it
  close-on-exec, so a program started at that moment on another thread
  inherits it, and whoever reads the pipe (a `git` call's output) waits
  until that program exits. Language servers, their installers and SSH
  port forwards are started this way.

Keep tests off the network: a tab of kind `PrDashboard` asks GitHub. Use
`HistoryViewer` or `KeymapHelp` when a test just needs a second tab.

Logic that needs no window belongs in a plain `#[test]` beside it, or
better, in a crate without GPUI (CLAUDE.md, rule 3).

## Smoke runs: for how it looks

A smoke run starts the release build on a scratch data directory and takes
a picture of its window. The environment variables that script one are
listed in CLAUDE.md under Commands; the pattern is:

```sh
TEMPEST_CONFIG_DIR=/path/to/scratch-config \
TEMPEST_HC_SESSION=tempest3-smoke TEMPEST_NO_DAEMON=1 \
TEMPEST_NO_ACTIVATE=1 TEMPEST_SMOKE_FRONT=1 \
TEMPEST_RUN_COMMANDS=vcs-view TEMPEST_VCS_SELECT=notes.txt \
./target/release/tempest-app
```

Rules for a smoke run (they exist because the user is usually working in
another Tempest on the same machine):

- **A scratch `TEMPEST_CONFIG_DIR`, always.** Never `~/.config/tempest` or
  `~/.config/tempest3-dev`.
- **`TEMPEST_NO_ACTIVATE=1`**, so the window does not take the keyboard.
  A window macOS counts as hidden is not drawn; `TEMPEST_SMOKE_FRONT=1`
  puts it in front without the keyboard for the picture.
- **Kill only the process you started**, by its pid. No `pkill` by name.
- With herdr-core (no `TEMPEST_NO_DAEMON`), use the `tempest3-smoke`
  session, and end with `HC_SESSION=tempest3-smoke hc server stop`: that
  stops the scratch core and everything in it, and nothing else. A
  terminal that was never in front was never started.
- **Never run `tempest sessions stop` (or any `tempest` command that
  starts or stops terminals) to clean up a smoke run.** You are probably
  running in a Tempest tab yourself, among the user's own agents. Before
  0.27.1 the `tempest` command line went to the core of the terminal it
  ran in whatever `TEMPEST_HC_SESSION` said, and `sessions stop --all`
  from an agent's tab stopped every one of the user's agents, the caller
  included. It now goes by `TEMPEST_HC_SESSION` and spares its caller,
  but an installed `tempest` may be older than that.
- A restored session puts the last tab in front; start from a config
  directory without `session-state.json` to see the shell.

What a smoke run cannot do is click. If the thing to check needs a click,
either write a harness test, or add a small development aid that puts the
app in the state to be looked at (`TEMPEST_REVIEW_SPLIT`,
`TEMPEST_HISTORY_SELECT`, the `debug.repo-settings` command are examples)
and say so in CLAUDE.md.

For the browser pane (`TEMPEST_OPEN_URL=address` opens a tab) there are
three such aids. Serve the pages from 127.0.0.1 yourself:

- `TEMPEST_BROWSER_SCRIPT=script` runs it in the open pages after 3 s:
  `document.getElementById('link').click()` follows a link.
- `TEMPEST_BROWSER_KEYS="cmd-= cmd-f"` gives the page in front the keyboard
  after 4 s and dispatches those keys as GPUI would. It shows that the
  pane's bindings apply from the page's focus; it does not go through
  AppKit, so it does not show a real key press arriving.
- `TEMPEST_DOWNLOADS_DIR=dir` saves downloads there instead of
  `~/Downloads`. Always set it in a smoke run that downloads.

A test window has no WKWebView (`NativeView::new` fails there), so a
harness test of the browser hands `BrowserView::page_event` the events a
page would send; see the tests in `app_view/browser.rs`. A pick is
`PageEvent::Picked(PickMessage::parse(json))`. An agent to send it to is
a `Hosted` entry in `app.hosted` plus an agent tab *behind* another tab:
a selected agent tab gets a terminal, which would launch the agent.

To see the picker in a smoke run, the browser tab needs a worktree: a
scratch git repository listed in the scratch config's `repos.json` (a JSON
array of paths). `TEMPEST_BROWSER_KEYS=cmd-shift-e` starts picking, and a
`TEMPEST_BROWSER_SCRIPT` that waits a few seconds and then dispatches
`PointerEvent`s on `window` hovers and picks (the picker hears the page's
events). Capture only the app's window, `screencapture -x -o -l <id>`, with
the id of its 1400×900 window from `CGWindowListCopyWindowInfo`; it also
has a small 500×500 one. The capture needs Screen Recording permission,
which the command sandbox does not have.

## Review agents

Large changes have been reviewed by a second model (Codex through the
`codex:codex-rescue` agent, and a Claude reviewer). A brief that works says:
read-only, no cargo, `git --no-optional-locks`, the files or commit range,
what kinds of defect to look for, and to report file, line, trigger and fix.
What they found and what was left open is at the end of PORTING.md.

# Tempest 3

Rust + GPUI rewrite of Tempest (`~/code/tempest2`, Bun/TypeScript). macOS first.
`PLAN.md` is the plan and its decisions; `PORTING.md` tracks what has been
ported and the last tempest2 commit synced. Read both before starting work,
and run the sync routine (PLAN.md section 5) at the start of each session.

## Layout

- `crates/tempest-core`: config, pane tree, session state, secrets, VCS detection. No UI dependency.
- `crates/tempest-hc`: client for herdr-core (`hc`), which hosts terminals so they outlive the app. Its tests start a scratch core and are skipped without `hc`.
- `crates/tempest-computer`: agents' use of the Mac apps the user approved, through a pinned cua-driver the app starts (`docs/computer-use.md`; read it before touching `policy.rs`, `keys.rs`, `view.rs` or `control.rs`). Only in a bundle with the driver: every stable one, and a dev one built with `CUA_DRIVER`. No UI dependency.
- `crates/tempest-control`: agent control (launch, send, read, wait, inbox) carried out against herdr-core, and the `tempest` command line's parsing and output. No UI dependency, and no server: see PLAN.md Phase 4.
- `crates/tempest-cli`: the `tempest` binary, a thin shell over `tempest-control`.
- `crates/tempest-lsp`: language servers: recipes, installers, processes and the registry that keeps them told about open files. No UI dependency; `tempest-ui/src/lsp.rs` adapts it to the editor.
- `crates/tempest-history`: past agent sessions: parsers for the transcripts Claude, Codex, Pi and Antigravity leave on disk. No UI dependency.
- `crates/tempest-host-fs`: remote filesystem, remote Git, helper probes/installs, and bounded checked diff loaders over herdr-core. No UI dependency.
- `crates/tempest-claude-cloud`: headless client for Claude Code Cloud (`ccr-byoc-2025-07-29`, OAuth) and Anthropic Managed Agents (`managed-agents-2026-04-01`, API key) sessions, including SSE event streaming and an in-process fake transport for tests. No UI dependency.
- `crates/tempest-linear`: client for the issue trackers, Linear and ptrack (which speaks Linear's GraphQL): sign-ins in the Keychain, issues, claims and statuses, and an in-process fake server for tests (`AI_DOCS/issue-trackers.md`). No UI dependency.
- `crates/tempest-companion`: the daemon phones talk to, off by default (`docs/companion-exception.md`, `docs/companion-api.md`). Serves the companion API over TLS to paired phones only (pairing, sessions and where it may listen: `docs/companion-api.md`, "Security"; read it before touching `auth.rs`, `listen.rs` or `net.rs`), works out agents' status on this side, and checks its schema (`schema/v1.json`) only grows. No UI dependency. It sits in the bundle as a small app of its own, `Contents/Helpers/TempestCompanion.app`, and sends notifications through the user's iCloud when signed for it (`docs/companion-api.md`, "Notifications"). Settings → Phone registers it with launchd (`SMAppService`, from a bundle only); `tempest_core::companion` holds the per-channel label and port and the files the app and the daemon meet in (`companion::store`), and `tempest companion status` reports on it with Tempest closed.
- `crates/tempest-hook`: the helper agents run from their hooks; reports status to herdr-core. The app looks for it beside its own executable, so build the whole workspace (`cargo build --release`), not just the app.
- `crates/tempest-term`: PTY, terminal emulator, paint-ready snapshots. No UI dependency.
- `crates/tempest-ui`: shared GPUI foundation (theme, icons/assets, widgets, diff layout/rendering, LSP adapter, macOS native bindings, history, AI context, and local diff comment UI).
- `crates/tempest-browser`: embedded browser pane (`browser_view`) and local browser RPC socket bridge (`browser_server`).
- `crates/tempest-editor`: built-in code editor (`editor_view`) and atomic workspace edit applier (`workspace_edit`).
- `crates/tempest-pr-review`: Pull Request & Change Review workbench (`pr_review_view`, `pr_review_guide`, `pr_review_panels`).
- `crates/tempest-vcs-ui`: Git (`vcs_view`) and Jujutsu (`jj_view`) views.
- `crates/tempest-panels`: standalone panel and modal views (`claude_cloud_view`, `scheduled_work_view`, `session_panel`, `fan_out_view`, `session_manager_view`, `worktree_manager_view`, `palette`).
- `crates/tempest-app`: the GPUI application shell (`app_view`, `terminal_view`, `bench`, `main`). `examples/` holds the Phase 0 spikes.
- `docs/self-hosted-mac-runners.md` and `scripts/tart-runner.sh`: ephemeral Tart Apple Silicon macOS runner setup and `sccache` guide for CI and releases.
- `website/`: gotempest.net, deployed to GitHub Pages by `.github/workflows/pages.yml` on every push that changes it. Screenshots in `website/static/` come from a scratch home and demo checkout, never from real data.
- `docs/phase0-spikes.md`: benchmark results and the technology decisions they led to.
- `AI_DOCS/`: how the parts that are easy to get wrong work. `terminals-and-agents.md` (herdr-core, sessions, labels, status, the path from output to paint), `multiple-windows.md` (`AppCore` vs `AppView` state split, primary vs detached windows, one-owner enforcement, cross-window tab moves, routing and persistence), `ssh-hosts.md` (other machines: herdr-core's machines, host folders as worktrees, what is and is not offered there, how to test without a real host), `scheduled-work-and-launchd.md` (per-user LaunchAgents, channel separation, locks, catch-up, permission modes), `change-review.md` (`tempest review` and its MCP tools: what reviewers report, how code decides what is shown, the setting), `issue-trackers.md` (Linear and ptrack: which one an ID, a repository or a worktree belongs to, tickets for one operating system, what differs, how to test without either), `claude-cloud-sessions.md` (Claude Code Cloud & Anthropic Managed Agents APIs, auth, SSE streaming, Teleport and `ant` terminal bridges) and `testing-and-smoke-runs.md` (the test harness, and the rules for running the app for a screenshot).

## Rules

1. The main thread only paints and dispatches. I/O goes to background executors.
2. Terminal output never reaches the main thread until paint: reader thread →
   emulator behind a lock → one coalesced wake-up → snapshot during paint.
   A hosted terminal that is not on screen has no emulator at all: its view
   is dropped, and herdr-core repaints it when it is shown again.
3. Logic crates do not depend on GPUI, so tempest2's tests can be ported and run headless.
4. External contracts match tempest2: `tempest` CLI, MCP tools, `TEMPEST_*`
   variables, hook payloads, config files on disk.
5. No GPL dependencies (Zed's `editor`, `terminal` and `vim` crates are GPL).

## Commands

```sh
cargo build --release && ./target/release/tempest-app  # the app (data in ~/.config/tempest3-dev, terminals in hc session tempest3-dev)
TEMPEST_NO_DAEMON=1 ./target/release/tempest-app       # without herdr-core: terminals end with the app
cargo run --release -p tempest-app -- --bench-echo --background 40
cargo test --workspace
scripts/bundle.sh                                      # target/bundle/Tempest Dev.app, signed ad hoc (CHANNEL=stable: Tempest.app, which uses ~/.config/tempest and the hc session `tempest`)
cargo fmt --all && cargo clippy --workspace --all-targets
# Smoke runs: TEMPEST_NO_ACTIVATE=1 keeps the window from taking the keyboard; TEMPEST_OPEN_FILE=path[:line] opens a file, TEMPEST_OPEN_URL=address a browser tab
# A window macOS counts as hidden is not drawn: add TEMPEST_SMOKE_FRONT=1 to put it in front (still without the keyboard) for a screenshot
# TEMPEST_RUN_COMMANDS=pr-dashboard with TEMPEST_REVIEW_SELECT=owner/repo#12 (and TEMPEST_REVIEW_PAGE=changes, TEMPEST_REVIEW_SPLIT=1 for two columns, TEMPEST_REVIEW_BAR=1 for the Submit Review bar) opens a pull request in PR Review
# TEMPEST_RUN_COMMANDS=history with TEMPEST_HISTORY_SELECT=1 opens the first session (and TEMPEST_HISTORY_OPEN_CALLS=1 its first tool calls in full)
# TEMPEST_SMOKE_CLOSE=seconds presses the window's close button that long after startup (which quits)
# TEMPEST_SMOKE_NOTIFY=seconds posts a notification about a terminal tab that long after startup (from a bundle, clicking it brings that tab forward)
# TEMPEST_TERMINAL_FIND=text opens the search bar of the terminal in front and looks for it
# TEMPEST_RUN_COMMANDS=run-script with TEMPEST_RUN_SCRIPT=name runs that script in the Run pane
# TEMPEST_EDITOR_SHOW=references|rename|symbols|signature|code-actions|code-action-apply with TEMPEST_OPEN_FILE=path:line does that in the editor once its language server is ready ("@7" puts the cursor at that column first, "+4" waits four more seconds)
# TEMPEST_SETTINGS_PAGE=general|editor|notifications|agents|environment|ssh-hosts|keyboard|programs|diagnostics|phone|linear|ptrack|computer-use (or 0-based index) selects that page when open-settings runs
# TEMPEST_RUN_COMMANDS=debug.phone-on (or debug.phone-off) does what the switch in Settings → Phone does. It registers a real LaunchAgent: from the dev bundle only, and turn it off again afterwards
# TEMPEST_KEYCHAIN_SERVICE=name overrides the Keychain service for agent environment variables and tracker sign-ins (use a scratch service name in tests/smoke runs and delete the item afterwards)
# TEMPEST_MARKDOWN_SELECT=selector selects that element's text in a rendered markdown viewer once loaded, opening the Ask bar through the real selection watcher
# TEMPEST_BROWSER_SCRIPT=script runs it in the open browser pages after 3 s; TEMPEST_BROWSER_KEYS="cmd-= cmd-f" presses those keys in the page in front
# TEMPEST_DOWNLOADS_DIR=dir saves browser downloads there instead of ~/Downloads (always set it in a smoke run)
# TEMPEST_UPDATE_FEED=address (file:// works) is where a released build looks for its latest release; `cargo run -p tempest-core --example update_check -- DIR` checks, downloads and verifies the latest into DIR
# packaging/install.sh is the curl installer (served as gotempest.net/install.sh); try it with TEMPEST_INSTALL_DIR and TEMPEST_BIN_DIR in a scratch folder, never on /Applications
# TEMPEST_RUN_COMMANDS=vcs-view with TEMPEST_VCS_SELECT=path, TEMPEST_VCS_SPLIT=1 or TEMPEST_VCS_SCOPE=commit|trunk sets up the Git view
# TEMPEST_VCS_MARKDOWN=1 (Git and jj views) and TEMPEST_REVIEW_MARKDOWN=1 (PR Review) start with Markdown files shown rendered
```

Tests can drive the whole app: `app_view/test_support.rs` makes it on a scratch
repository, keeping to itself (see the tests in `app_view/run.rs`, `files.rs`,
`dialogs.rs`). Prefer one of those to a smoke run for anything that needs a
click or a key.

Rust is pinned in `rust-toolchain.toml`; GPUI is pinned through `gpui-kit`.
Upgrade either deliberately, between phases.

Commits that port a tempest2 change carry a `Tempest2-Sync: <sha>` trailer.

## Changelog

Every change a user could notice adds a new fragment file under `changelog.d/`
(for example `changelog.d/tem-42-fix-terminal-resize.md` or
`changelog.d/worktree-order.md`), in the same commit or pull request as the
change. Do not edit `CHANGELOG.md` directly in pull requests — keeping each
entry in its own file prevents merge conflicts across parallel pull requests.
Releases fold the fragments into `CHANGELOG.md` (via `scripts/changelog.py` in
the `/release` skill), so a change without a fragment ships unannounced.

- Put entries under `### Added` (something new), `### Fixed` (something that
  was wrong), `### Changed` (something that now behaves differently) or
  `### Removed`, using `- ` bullets. Include only the headings your fragment
  uses (no empty headings); one fragment may include multiple headings.
- Write for the person using Tempest, not for the reviewer: what they see and
  can do now, named as the app names it (menu items, buttons, settings pages,
  shortcuts). Say what was wrong before for a fix. No crate, type or function
  names, except a config key, file, command or variable the user deals with.
- A larger change starts with a bold sentence that sums it up, then the
  details in plain sentences (see the entries already in `CHANGELOG.md`).
- Always add a new fragment file for each pull request; do not edit existing
  fragments in `changelog.d/` (cutting a release deletes them, which would
  create a conflict). If two pull requests touch the same unreleased feature,
  `/release` combines their entries when folding fragments into `CHANGELOG.md`.
- Leave out what users cannot notice: refactors, tests, CI, docs in
  `AI_DOCS/`, the website.
- Before opening a pull request, run `scripts/changelog.py check` and verify
  that `git diff main -- changelog.d/` shows your entry.

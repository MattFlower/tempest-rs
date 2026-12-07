# Tempest 3 implementation plan

<!--toc:start-->
- [Tempest 3 implementation plan](#tempest-3-implementation-plan)
  - [1. What changes and what doesn't](#1-what-changes-and-what-doesnt)
  - [2. Decisions (answered 2026-11-30)](#2-decisions-answered-2026-11-30)
  - [3. Architecture](#3-architecture)
    - [Technology mapping](#technology-mapping)
  - [4. Phases](#4-phases)
    - [Phase 0: spikes and foundations (M)](#phase-0-spikes-and-foundations-m)
    - [Phase 1: core domain, headless (M)](#phase-1-core-domain-headless-m)
    - [Phase 2: the shell app, with terminals (L)](#phase-2-the-shell-app-with-terminals-l)
    - [Phase 3: live sessions (M)](#phase-3-live-sessions-m)
    - [Phase 4: coding agents (XL)](#phase-4-coding-agents-xl)
    - [Phase 5: editor, LSP, formatters (L)](#phase-5-editor-lsp-formatters-l)
    - [Phase 6: everyday workspace tools (L)](#phase-6-everyday-workspace-tools-l)
    - [Phase 7: browser and viewers (M)](#phase-7-browser-and-viewers-m)
    - [Phase 8: VCS (L)](#phase-8-vcs-l)
    - [Phase 9: history, PRs, the rest (L)](#phase-9-history-prs-the-rest-l)
    - [Phase 10: packaging and cutover (M)](#phase-10-packaging-and-cutover-m)
  - [5. Staying in sync with tempest2](#5-staying-in-sync-with-tempest2)
  - [6. Testing and performance](#6-testing-and-performance)
  - [7. Risks](#7-risks)
  - [8. Not planned](#8-not-planned)
<!--toc:end-->

Rewrite of Tempest in Rust + GPUI. Status: **approved 2026-11-30; Phases 0 and 1 done, Phase 2 mostly done, Phase 3 in progress on herdr-core.**

Baseline surveyed: tempest2 at git `e8a9b15c` (Release 0.26.0, 2026-11-30); the live sync pointer is in `PORTING.md`, about 109k lines of TypeScript, about 80 test files.

## 1. What changes and what doesn't

Tempest 2 is two processes (Bun backend, React webview) joined by a typed RPC bridge with ~250 methods. Every keystroke and every byte of terminal output crosses that bridge, base64-encoded and sequence-numbered, and is then painted by xterm.js inside a WKWebView. That hop, plus React reconciliation for the chrome, is the latency floor we are removing.

Tempest 3 is **one native process**: backend services and UI share memory, the terminal is painted straight to Metal by GPUI, and there is no RPC layer at all. The daemon, the CLI and the hook helper become small Rust binaries, so the bundled Bun runtime goes away.

What stays the same is everything other programs and your muscle memory depend on:

| Contract | Kept identical |
| --- | --- |
| `tempest` CLI | commands, flags, JSON output, exit codes, `--skill` manual |
| MCP tools | names and schemas (`show_webpage`, `show_markdown`, `show_mermaid_diagram`, the 11 agent-control tools) |
| Environment | `TEMPEST_*` variables given to every PTY |
| Hook payloads | wire format agents report through |
| Agent integration | per-agent launch flags, resume logic, hook/MCP injection for Claude, Codex, Pi, Antigravity |
| On-disk config | `config.json`, `repos.json`, `repo-settings.json`, bookmarks, session state: read as-is so cutover needs no manual migration |
| Keybindings and layout | same defaults, same pane/tab model |

## 2. Decisions (answered 2026-11-30)

1. **What is too slow.** The main problem is scaling: with many sessions open, CPU use climbs and everything slows down. Typing also has a small but noticeable lag. Lower CPU and memory in general is a goal in its own right. So the budgets in section 6 cover idle and background cost per session, not only keystroke latency.
2. **Phase order.** The editor comes straight after the agent milestone, ahead of the everyday workspace tools. Phases below are numbered in that order.
3. **Vim.** Neovim is the primary editor for real editing. The in-app editor is for reading files conveniently and for interactive touches such as adding comments, with light edits. The Vim layer is therefore small: navigation, search, visual selection, the LSP mappings, and basic operators. No ex commands, macros or plugin-level fidelity. `buildEditorCommand` (open in Neovim in a terminal tab) stays a first-class path.
4. **Licence.** MIT. GPUI and gpui-component (Apache-2.0) are usable; Zed's `editor`, `terminal` and `vim` crates (GPL-3) are not.
5. **Platforms.** macOS first, Linux eventually. Platform-specific code (notifications, Dock badge, keychain, webview, file reveal) goes behind small traits in a `platform` module from the start, and cross-platform crates are preferred where they cost nothing. The webview is the known exception: GPUI's `NativeView` is macOS-only today. Linux is not built or tested until after cutover.
6. **Dropped / redesigned.** The Progress view is not ported. Scheduled Work was originally dropped from the port to be redesigned fresh: it is now rebuilt over macOS `launchd` (per-user LaunchAgents running `tempest schedule run <id> --scheduled`, behind a `SchedulerBackend` trait for Linux later) so schedules fire with Tempest closed, without any resident scheduler process or server in the app (`tempest_core::schedule`, `tempest_control::schedule`, `ScheduledWorkView`, `AI_DOCS/scheduled-work-and-launchd.md`). The Remote control HTTP server, web dashboard and remote terminal hub are not ported; an iOS app will replace them. The control service is kept transport-neutral so that app can get an API later. That API is the companion daemon (`tempest-companion`, approved 2026-12-02 as an exception to Phase 4's rule): see `docs/companion-exception.md` and `docs/companion-api.md`.
7. **Source of truth.** git `main` in `~/code/tempest2`. Working-copy changes are ignored until they land there.
8. **Worktrees, not workspaces (2026-12-01).** A deliberate departure from the contract table above: Tempest 3 calls tempest2's workspaces worktrees, in its UI and its contracts (`tempest worktree`, `--worktree`, `list_worktrees`/`create_worktree`, `TEMPEST_WORKTREE_*`, `worktreeRoot`). tempest2's names still work beside them: they are accepted as input, still listed as MCP tools, still set in the environment, and written into JSON output and `config.json` next to the new ones (`tempest-control/src/old_names.rs`, `AppConfig::on_disk`). Error codes, session state, command ids and the herdr-core label keep tempest2's names outright. A change from tempest2 that touches one of these is ported under both names.

## 3. Architecture

```mermaid
flowchart LR
  subgraph app["Tempest.app (one process)"]
    ui["tempest-ui<br/>GPUI views and entities"]
    core["tempest-core<br/>workspaces, VCS, agents, hooks,<br/>attention, control, MCP, LSP, history, PR"]
    term["tempest-term<br/>emulator + PTY client"]
    ui --> core
    ui --> term
    core --> term
  end
  ptyd["herdr-core (hc)<br/>external daemon:<br/>terminals, status, labels"]
  cli["tempest (CLI)"]
  hook["tempest-hook"]
  agents["claude / codex / pi / agy"]
  term <-- "framed JSON-RPC, unix socket" --> ptyd
  cli -- "control socket" --> core
  ptyd --> agents
  agents -- "hooks" --> hook --> ptyd
  agents -- "MCP over stdio" --> cli
```

Cargo workspace:

| Crate | Contents | GPUI? |
| --- | --- | --- |
| `tempest-core` | Domain logic ported from `src/bun/`: config, repos/workspaces, VCS providers, agent command builders, hooks, activity/attention state machines, control service, MCP server, history stores, usage, PR, LSP client, formatters | no |
| `tempest-term` | Terminal emulation wrapper, PTY host, daemon client, scrollback store | no |
| `tempest-cli` | `tempest` binary | no |
| `tempest-hook` | Hook helper binary (replaces `tempest-hook.ts`; starts in about a millisecond instead of a Bun boot) | no |
| `tempest-ui` | All views, pane tree, keybinding dispatch, theme | yes |
| `tempest-app` | Binary: wiring, menus, macOS integration | yes |

Rules that replace tempest2's "Key Architectural Rules":

- **The main thread only paints and dispatches.** All I/O (git, jj, gh, ripgrep, file reads, LSP, HTTP) runs on background executors and reports back by updating an entity.
- **Terminal output never touches the main thread until paint.** PTY reader thread → emulator state behind a lock → a coalesced "dirty" notification → the view reads a snapshot during paint. No base64, no sequence numbers, no timers.
- **`tempest-core` has no GPUI dependency**, so the tempest2 test suites can be ported against it and run headless.
- **Pane tree stays an immutable value type**, as in tempest2; it is small and makes undo, persistence and tests simple.
- **Sessions live in herdr-core.** Anything that must outlive the app (the terminal, its status, the details hooks report) is kept there; Tempest's own logic stays in the app.

### Technology mapping

| Tempest 2 | Tempest 3 | Notes |
| --- | --- | --- |
| Electrobun + React + Tailwind + Zustand | GPUI + gpui-component, entities for state | gpui-component supplies inputs, lists, tabs, dialogs, menus, virtual lists |
| xterm.js + WebGL | `alacritty_terminal` + a custom GPUI grid element | Phase 0 also trials `libghostty-vt`, because xterm's image addon has no alacritty equivalent and Ghostty has kitty graphics |
| `Bun.Terminal` | `portable-pty` or direct `forkpty` | |
| `tempest-ptyd.js` | herdr-core (`hc`), an external daemon | See `docs/herdr-core-spike.md`. The CLI can still list and stop Bun daemons at cutover through `tempest-proto`'s frozen core, if that proves worth keeping |
| Monaco + monaco-vim | gpui-component code editor (tree-sitter + ropes) with our LSP client and our own Vim layer | Largest single risk; see section 7 |
| Monaco diff / diff2html | Native diff view built on the same editor element | |
| WKWebView via `<electrobun-webview>` | WKWebView through GPUI's `NativeView`, created with `objc2` | GPUI composites popups above the native view and hides it when unpainted, which replaces `auto-mask.ts` |
| markdown-it + mermaid + highlight.js | Rendered in a WKWebView from Rust-built HTML (`comrak`), bundled mermaid.js | Not latency-sensitive; keeps Mermaid and `show_webpage` working unchanged. Short inline markdown (PR bodies, history) is rendered natively |
| Objective-C attention dylib | `objc2` calls in-process | Notifications, Dock badge, sounds |
| `bun add` for npm language servers | Use the user's `node`/`npm`/`bun` if present, else download a pinned Node into `~/.config/tempest/lsp/` | GitHub-release, toolchain and system recipes port directly |
| Git/jj via CLI | Same: shell out to `git`, `jj`, `gh`, `rg` | Keeps behaviour identical; `gix`/`jj-lib` only if profiling shows a need |
| Keychain via `security` | Same CLI | Items tempest2 created are owned by that tool; the Keychain API would prompt for access to them |
| HTTP server (MCP) | `axum` on a tokio runtime owned by `tempest-core` | |

## 4. Phases

Each phase ends with something you can run and a parity checklist against tempest2. Sizes are relative (S/M/L/XL), not calendar estimates.

### Phase 0: spikes and foundations (M)

De-risk the three things GPUI does not give us for free, before committing to the structure.

- Cargo workspace, CI (`fmt`, `clippy`, `test`), `PORTING.md` with the sync pointer (section 5).
- **Terminal spike:** a window with one shell, rendered by a custom grid element. Measure key-to-paint latency and throughput (`cat` of a large file, a full-screen TUI, Claude streaming) for alacritty_terminal and libghostty-vt. Pick one.
- **Webview spike:** a WKWebView inside a GPUI pane that resizes, hides on tab switch and yields to a GPUI popup drawn over it.
- **Editor spike:** open a 20k-line file in the gpui-component editor, wire hover and diagnostics from one language server, prototype a handful of Vim motions. Decide: build on it, fork it, or fall back (section 7).
- Pin the GPUI and gpui-component versions that work together.

Exit: three decisions recorded with numbers, latency budgets agreed, plan revised if a spike fails.

**Done 2026-11-30.** Results and decisions are in `docs/phase0-spikes.md`: `alacritty_terminal` (the libghostty comparison was skipped), WKWebView through GPUI's own `NativeView` rather than `wry`, and gpui-component's editor and diff view. The interactive checks in the webview and editor spikes still need a person to try them.

### Phase 1: core domain, headless (M)

Port from `src/bun/config`, `workspace-manager.ts`, `vcs/detector.ts`, `session-state-manager.ts`, `keychain.ts`, `models/pane-node.ts`, and their tests.

- Paths with `TEMPEST_CONFIG_DIR`, config load/save/migrate, repo settings.
- Repos and workspaces: add/clone/remove, create/archive/rename (git worktrees and jj workspaces), prepare/archive scripts.
- Pane tree model and session-state persistence.

Exit: ported tests pass; a debug CLI can list repos and create a workspace against a scratch config dir.

**Done 2026-11-30.** `tempest-core` holds config, repo settings, the pane tree, session state, secrets, the Git and Jujutsu workspace providers and the workspace manager. `cargo run -p tempest-core --example inspect` prints what it reads from a data directory; run against a copy of the live tempest2 directory it listed every repository, workspace and saved tab. Script detection for the Run pane moved to Phase 6 with the rest of that feature.

### Phase 2: the shell app, with terminals (L)

- Window chrome, title bar, sidebar (repos, workspaces, activity bar), workspace switching.
- Pane tree view: tabs, splits, dividers, drag-and-drop between panes, view-mode bar.
- Terminal view: selection, copy/paste, scrollback, search, Cmd+click links, OSC 9/99/progress, resize, IME, kitty keyboard, images if the chosen emulator supports them.
- Command registry, keybinding dispatcher with chords, app menu, command palette (commands and files).
- Session restore including scrollback.

Exit (**milestone M1**): usable as a daily terminal multiplexer for plain shells; budgets met.

### Phase 3: live sessions (M)

**Changed 2026-11-30: sessions are hosted by herdr-core (`hc`), not a daemon of our own.** The spike and its numbers are in `docs/herdr-core-spike.md`. Our own daemon was written and tested first (`tempest-ptyd`, `tempest-proto`); those crates were deleted once agents ran on herdr-core; they are in the history up to `5619676`.

- A client for core's API: JSON-RPC, framed attach streams with flow control, the event subscription.
- Terminals get a backend: herdr-core, or a PTY in the app when `hc` is not installed or `TEMPEST_NO_DAEMON=1`.
- Only terminals on screen have an emulator in the app. Showing a tab attaches (core repaints the screen and history); hiding it detaches. Hidden terminals cost the app no CPU and no memory.
- Tempest's terminals carry labels (terminal id, workspace, kind, label), which is how a launch finds them again.
- Launch: list labelled terminals, mark their tabs live, open a tab for any that has none. A tab whose terminal is gone restores the old way, from saved scrollback.
- Quit paths (`sessionsOnQuit`, keep/stop, busy confirmation) and `tempest sessions list|stop`, implemented over core.

Exit: kill the app mid-`top`, relaunch, same process reattached with correct screen state. Latency budgets still met through the backend.

### Phase 4: coding agents (XL)

The heart of the product. Port `session-manager.ts`, `hooks/`, `attention/`, `mcp/`, `control/`, `cli/`, `codex-session-watcher.ts`, `session-id-lookup.ts`.

- Command builders and resume for all four agents, plan mode, keychain env vars.
- Hook injection per agent and the `tempest-hook` binary, which reports status to herdr-core (OSC 7501) and session details as labels. The app follows core's event stream; core's turn counter replaces the hook journal and its `attended` bookkeeping.
- Attention manager: tab/workspace dots, Attention sidebar, notifications, Dock badge, sounds, mute.
- MCP: a stdio bridge (`tempest mcp`) in each agent's MCP config in place of the HTTP server and daemon front door, and the `show_*` tools (opening the viewer panes lands in Phase 7; until then they open in the system browser).
- `tempest` CLI and MCP agent-control tools, keeping tempest2's commands, `--json` shapes and exit codes. **Decided while building it (2026-11-30): there is no control service or socket in the app.** herdr-core's `terminal.send` already protects a person's unsent draft and refuses a blocked program, `terminal.wait` already ends on a message to the waiter, and it records each terminal's parent. So the CLI (crate `tempest-cli`, binary `tempest`, with `tempest mcp` as the stdio MCP server) talks to herdr-core directly:
  - An agent's id is its terminal id (the `tempest.terminal` label, which is also `TEMPEST_AGENT_ID`). Kind, workspace, tab label, parent, last sender and whether hooks are active are labels on the terminal, so they survive the app.
  - `agent launch` builds the command with `tempest-core::agents` and calls `terminal.run`; the app sees the `created` event and gives the terminal a tab (label `tempest.focus=1` asks it to show the tab).
  - `agent send` is `terminal.send` (`--now` is `force`; `--raw` uses `terminal.keys`/attach input). Each message is also appended to the target's inbox file under the data directory (`inbox/<agent>.jsonl`, last 50), which `agent inbox` reads and from which `agent wait` takes the body of a message that woke it.
  - `agent wait` is `terminal.wait` in slices, mapped to tempest2's statuses and exit codes; `agent read` is `terminal.read`; `agent read --raw` watches the terminal (`terminal.attach` with `observe`), plays herdr-core's first paint into a scratch emulator of the terminal's size and serializes it with its colours, as tempest2 serializes its xterm.
  - `workspace create` uses `tempest-core`'s workspace manager in the CLI process; the app notices new workspaces on its periodic check.
  - It works while the app is closed. `crates/tempest-control` keeps the shared types and text handling.
  - Two exceptions, each argued in its own document; anything else that seems to need a port, a socket or a resident process is refused by default:
  - The first, decided 2026-12-01 for the browser feedback loop (`docs/browser-feedback-loop.md`): web views live in the app, so agent browser control will use a narrow `0600` socket in the app (`browser.sock`). It carries browser requests only and must never grow into a general control channel; terminals and agents stay on herdr-core.
  - The second, decided 2026-12-02 for the phone app (`docs/companion-exception.md`): `tempest-companion`, a separate process, off by default, that serves only the companion API to paired phones over the network. It is a client of herdr-core like the CLI, offers no shell or command line, and has no channel into the app.
  - Not carried over: holding a message until the target is idle (herdr-core types it in, and the agents queue input themselves) and the pending-message banner that went with it.

Exit (**milestone M2**): you can do a normal multi-agent working day in Tempest 3. This is the earliest sensible point to start dogfooding it instead of tempest2.

### Phase 5: editor, LSP, formatters (L)

- Editor pane: open/save, dirty state, persistent view state, themes, line-change and session-change markers, import links.
- LSP: port `lsp/` (JSON-RPC, document store, server registry, installers, memory sampler) and the feature set: hover, definition, references, diagnostics, rename, completion, signature help, inlay hints, code actions, symbols, formatting. Footer popover.
- Formatters: port `formatters/` and its ten providers, editorconfig, format-on-save.
- Vim layer, scoped as in decision 3.
- Whatever tempest2 offers for commenting on code from the editor at the time this phase starts.

### Phase 6: everyday workspace tools (L)

File tree (watching, create/delete/reveal/revert), Find in Files, Run pane and scripts (custom, `package.json`, Maven, Gradle), Settings dialog (all tabs, keybinding recorder), onboarding, Help → Keymap, footer, usage and subscription-quota widgets, Open In external editors.

### Phase 7: browser and viewers (M)

Browser pane (tabs, toolbar, bookmarks, zoom, find, DNS handling), markdown viewer with file watching and find bar, Mermaid and webpage panes for the MCP tools, image viewer.

### Phase 8: VCS (L)

Git view (status, stage/unstage, commit/amend, scopes, commit picker, pull/push/merge/rebase toolbar), jj view (log graph, new/edit/describe/abandon/rebase/restore/bookmarks/undo), diff viewer, AI Context panel and timeline, Session panel with insights and file baselines.

### Phase 9: history, PRs, the rest (L)

History viewer (four stores, parsers, metadata caches, ripgrep search, resume in new tab), Open PR / update PR, PR monitor with drafts and the `tempest-pr` channel server, PR Review view, PR review workspaces.

### Phase 10: packaging and cutover (M)

`.app` bundle, icon, signing and notarisation, release workflow, Homebrew cask (a real binary in the bundle means the cask can use a plain `binary` stanza), config import from `~/.config/tempest`, handling of leftover Bun daemons, README, website, the `/release` skill, `CLAUDE.md` and `AI_DOCS/` for the new codebase.

## 5. Staying in sync with tempest2

`PORTING.md` in this repo holds two things.

**The sync pointer**, starting at:

```
Last synced tempest2 commit: e8a9b15c  (Release 0.26.0, 2026-11-30)
```

**The port map**: one row per tempest2 area (`src/bun/hooks/`, `components/vcs/`, …) with its tempest3 location and a status of *not started*, *in progress*, or *ported at `<sha>`*.

The routine, run at the start of every working session and before closing any phase:

1. `git -C ~/code/tempest2 log --stat <pointer>..main`, plus the `Unreleased` section of its `CHANGELOG.md` as an index.
2. Classify each commit against the port map:
   - **Area already ported** → port the change now, tests included, in a tempest3 commit carrying a `Tempest2-Sync: <sha>` trailer.
   - **Area not yet ported** → nothing to port; that area is always ported from tempest2's HEAD at the time its phase starts, never from the baseline.
   - **Touches a shared contract** (CLI, MCP tools, hook format, config schema, daemon protocol, agent launch flags) → update the contract in `tempest-control`/`tempest-core` immediately, even if the surrounding feature is not ported yet.
3. Advance the pointer in the same commit as the last ported change.
4. Tell you what came across and anything that does not translate (for example a fix for a React or Electrobun quirk that has no equivalent here).

Two things on your side would help: keep adding CHANGELOG entries as you already do, and mention it if you start a large refactor in an area I have already ported.

## 6. Testing and performance

- **Ported tests are the behavioural spec.** tempest2 has about 80 `bun test` files covering parsers, state machines, the daemon, control service and config. Each ported module brings its tests with it, translated to Rust.
- **UI tests** use GPUI's test harness for the pane tree, keybinding dispatch and palette.
- **Latency harness** from Phase 0: key event → frame presented, measured in-app and logged, with the same scenarios run against tempest2 for comparison. Budgets:
  - Terminal echo within one frame (8 ms at 120 Hz), and no worse with 40 sessions open than with one.
  - Workspace or tab switch under 16 ms; palette open under 16 ms.
  - A terminal that is not visible costs no painting and no main-thread work; its output is only parsed into emulator state.
  - 40 idle sessions: app CPU under 1 % of a core. 40 sessions with five agents streaming: no dropped frames in the focused pane.
  - Memory per terminal bounded by its scrollback limit, measured and reported per session.
  The many-session scenarios are scripted so they can be re-run after every phase, and against tempest2 for a baseline.
- **Isolation while both versions coexist:** development builds use their own bundle id and `~/.config/tempest3-dev/` (seeded from a copy of your real config), so a dev run can never touch your live tempest2 sessions or daemons.

## 7. Risks

| Risk | Mitigation |
| --- | --- |
| **Editor parity.** Monaco gives a mature editor and diff view for free; nothing in the permissively-licensed GPUI ecosystem matches it yet. The reduced Vim scope (decision 3) makes this much smaller than it first looked. | Phase 0 spike. Fallback: host Monaco in a WKWebView for the editor pane only as an interim, keeping terminals and chrome native, and replace it later. |
| **Native views over GPUI.** | Largely retired: GPUI's `NativeView` handles overlap, visibility and focus. Still to confirm by hand with the spike. |
| **GPUI churn.** Pre-1.0, and gpui-component tracks a pre-release line. | Pin exact versions; upgrade deliberately between phases, never mid-phase. |
| **Terminal fidelity.** xterm.js quirks that agents' TUIs rely on (images, kitty keyboard, progress, OSC notifications). | A conformance checklist run against Claude, Codex, Pi and agy in Phase 2; emulator choice made on evidence in Phase 0. |
| **A moving target.** tempest2 keeps gaining features. | The sync routine in section 5; unported areas cost nothing to track. |
| **Scope.** 109k lines is a long rewrite. | Milestones M1 and M2 make it useful early; phases 5–9 are independent and can be reordered or cut. Three features are already dropped (decision 6). |

## 8. Not planned

- No change to what Tempest does: this is a port, and new features keep landing in tempest2 until cutover.
- No compatibility with Bun-era daemons beyond listing and stopping them.
- No Linux build before cutover, and no Windows build.
- No Progress view, Scheduled Work or Remote control server (decision 6).

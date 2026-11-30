# Porting from tempest2

How tempest3 tracks `~/code/tempest2`. The routine is in PLAN.md, section 5.

## Sync pointer

```
Last synced tempest2 commit: 5f8899d0  (Install the tempest CLI via a cask postflight shim, 2026-11-30)
Branch followed: git main
```

## Sync log

| Date | tempest2 range | Result |
| --- | --- | --- |
| 2026-11-30 | `e8a9b15c..5f8899d0` | Nothing to port (packaging only). Note for Phase 10: the Homebrew cask now exposes `tempest` through a `postflight` shim because the Electrobun bundle is unpacked on first launch. A native bundle has the binary in place at install time, so tempest3 can use a `binary` stanza. |

## Port map

Status is one of: not started, in progress, ported at `<tempest2 sha>`, dropped.
An area is always ported from tempest2's `main` as it stands when its phase starts.

| tempest2 | tempest3 | Phase | Status |
| --- | --- | --- | --- |
| `src/bun/pty-host.ts`, `components/terminal/terminal-instance.ts` | `crates/tempest-term` | 0, 2 | in progress. Done: PTY, emulation, scrollback, selection, mouse reports, synchronized output, OSC 7 / 9 / 99 / 9;4, serialize. Not yet: search, links and OSC 8, OSC 52 clipboard, OSC 133/633 prompt marks, OSC 22 pointer shapes, IME, kitty keyboard, images, cursor shapes and blink, light theme |
| `components/terminal/TerminalPane.tsx`, `TerminalSearchBar.tsx` | `crates/tempest-app/src/terminal_view.rs` | 0, 2 | in progress. Done: paint, keys, paste, copy, wheel, selection, exit message and close on key, cwd and progress events. Not yet: search bar, drag-and-drop of files, context menu |
| `src/bun/config/` (app-config, repo-settings, paths, path-resolver) | `tempest-core::config` | 1 | ported at `5f8899d0` |
| `src/bun/config/migrate.ts` (Swift-era migration) | | | dropped |
| `src/bun/vcs/detector.ts`, `types.ts`, `git-provider.ts`, `jj-provider.ts`, `shared.ts` (diff stats) | `tempest-core::vcs` | 1 | ported at `5f8899d0` |
| `src/bun/workspace-manager.ts` (repos, workspaces, settings, remotes, sidebar info) | `tempest-core::workspace` | 1 | ported at `5f8899d0` |
| `src/bun/workspace-manager.ts` (custom, package, Maven and Gradle scripts) | `tempest-core::scripts` | 6 | in progress. Done: discovering package.json, Maven and Gradle scripts (same lists and rules; typed Gradle registrations are recognised too), and building a script's launch (login shell, `REMOTE_REPOS`, `WORKSPACE_NAME`, parameters). Not yet: running them from the UI (the Run pane and script buttons) |
| `src/bun/session-state-manager.ts` | `tempest-core::session_state` | 1 | ported at `5f8899d0` |
| `models/pane-node.ts`, `pane-tab.ts`, `default-pane.ts` | `tempest-core::pane` | 1 | ported at `5f8899d0` |
| `src/bun/keychain.ts` | `tempest-core::secrets` | 1 | ported at `5f8899d0` |
| `components/layout/`, `chrome/`, `sidebar/` (repos, workspaces, activity bar) | `crates/tempest-app/src/app_view.rs` | 2 | in progress: sidebar, tabs, splits with draggable dividers, maximize, session restore. new/rename/archive workspace dialogs, workspace context menu. Not yet: drag-and-drop tabs, branch search in the new-workspace dialog, hide/mute/refresh menu items, repository menu, toolbar, view-mode bar, activity bar |
| `commands/registry.ts`, `keybindings/keystroke.ts`, `keybindings/dispatcher.ts`, `palette/fuzzy-match.ts` | `tempest-core::{commands, keystroke, fuzzy}`, `AppView::on_key` | 2 | ported at `5f8899d0`. Commands run only once their feature exists; see `AVAILABLE_COMMANDS` |
| `components/palette/CommandPalette.tsx` | `crates/tempest-app/src/palette.rs` | 2 | in progress: command mode and file mode ("Go to File", ⌘P, over `tempest-core::files::list_files`, which keeps tempest2's ignore list and 5,000-file cap). Not yet: open-in-pane with ←/→, match highlighting, mouse |
| `components/palette/RecentFilesPalette.tsx`, `CreateClaudeSettingsDialog.tsx` | | 5 | not started |
| `src/bun/scrollback-store.ts`, `state/scrollback-autosave.ts` | `tempest-core::scrollback_store`, `tempest-term::serialize`, `AppView::save_scrollback` | 2 | ported at `5f8899d0` |
| `src/daemon/protocol.ts`, `paths.ts` | none | 3 | not carried over: herdr-core hosts sessions. A port existed (`tempest-proto`, in the history up to `5619676`) |
| `src/daemon/daemon.ts`, `main.ts`, `mode-tracker.ts`, `src/bun/pty-host.ts` (daemon side) | none | 3 | not carried over: herdr-core hosts sessions. A port existed (`tempest-ptyd`, in the history up to `5619676`) |
| `src/daemon/mcp-front-door.ts` | | 4 | dropped: a stdio MCP bridge replaces it |
| `src/bun/pty-manager.ts`, `pty-daemon-client.ts`, `cli/sessions.ts` | `crates/tempest-hc`, `tempest-term::hosted`, `AppView` | 3 | in progress, reimplemented over herdr-core rather than ported (see `docs/herdr-core-spike.md`). Done: client, hosted terminals, reattach at launch, tabs for terminals that have none, views released when hidden, closing a tab ends its terminal, `sessionsOnQuit`. a program that ended while hidden shows its last screen and exit code, reconnecting after the core restarts. Not yet: the busy-session quit confirmation and quit menu items, `tempest sessions` (both with Phase 4's CLI and menus) |
| `src/bun/session-manager.ts`, `session-id-lookup.ts`, `codex-session-watcher.ts` | `tempest-core::agents`, `app_view/agents.rs` | 4 | done, bar batch commands (`codex exec`, `agy -p`, `claude -p`), which come with their callers. Claude, Codex, Pi and Antigravity commands (resume, model, effort, prompt; plan mode for Claude), session-exists checks, Keychain environment variables, MCP configuration, `TEMPEST_*` variables. The session id reaches the tab from the agent's hooks for all four, so the Codex rollout watcher and the session-id lookup are not ported: Codex 0.172's hooks carry the id (checked on a real launch) |
| `src/bun/hooks/` | `crates/tempest-hook`, `tempest-core::agents` | 4 | in progress. Done: the hook helper (reports to herdr-core instead of a socket), Claude hook settings, Codex hooks with the trust probe, Antigravity's injected directory, the Pi extension. Not yet: `tempest-channel`, MCP configuration for each agent |
| `src/bun/attention/`, `native/macos-attention.m`, `sidebar/AttentionView.tsx` | `tempest-core::attention`, `app_view/agents.rs`, `tempest-app/src/native.rs` | 4 | in progress. Done: activity dots on tabs and workspaces, with what the user has seen kept in herdr-core; notification policy (debounce, short turns, silence, mute, sound cooldown); Dock badge; sound; OSC 9/99 notifications; next-waiting-agent; toggle silence. Notifications go through `osascript` until the app is bundled (Phase 10), so they cannot be withdrawn or clicked through. The Attention list in the sidebar (`sidebar.attention`): agents needing input, finished and working, most urgent first; click to go to one. Mute or unmute a workspace from its context menu. |
| `src/bun/mcp/` | `tempest-control::mcp` (`tempest mcp`), `tempest-core::agents` | 4 | in progress. Done: a stdio MCP server each agent runs as a child, with the eleven agent-control tools (same names and arguments) and `show_webpage`, honouring the `mcpTools` settings; Claude gets it through `--mcp-config`, Codex through `-c mcp_servers.tempest=…`, Antigravity through its injected directory. Not yet: `show_markdown` and `show_mermaid_diagram`, and showing pages in a pane rather than the system browser (all with the viewers, Phase 7) |
| `src/bun/control/`, `src/cli/`, `terminal/AgentInboxBanner.tsx` | `crates/tempest-control`, `crates/tempest-cli` (binary `tempest`) | 4 | in progress. Done: every command of the CLI (repo, workspace, agent launch/list/send/reply/read/inbox/wait/whoami, sessions) with tempest2's flags, `--json` shapes, text output and exit codes, carried out against herdr-core directly (see PLAN.md Phase 4). The app gives a tab to an agent launched this way, at once if its workspace is open and otherwise when it is opened; `--focus` brings the tab forward. Not yet: `agent read --raw` (herdr-core returns plain text). Not carried over: holding messages until the target is idle, and the inbox banner |
| `components/editor/`, `src/bun/editor/` | `crates/tempest-app/src/editor_view.rs`, `tempest-core::files` | 5 | in progress. Done: the built-in editor in a tab (gpui-component's code editor in place of Monaco): open at a line, syntax highlighting for the bundled grammars, search, save with ⌘S, unsaved-changes dot, language names as tempest2's. A file changed on disk is reloaded in place (or, with unsaved changes, the user is asked), and closing a tab with unsaved changes asks first. Lines changed since the last commit are marked in the gutter and on the scrollbar, with the totals on the tab (`line-changes.ts`, ported with its tests; the baseline comes from git or jj). tempest2 has no commenting in its editor to port. Not yet: the "before this session" baseline, the old text on hover and next/previous change (`session-change-markers.ts`, which need session insights), persistent view state, import links, `open-in.ts`. Files open in the terminal editor (`editor` setting, `nvim` by default) unless that setting is `monaco`, as in tempest2 (`editor-command.ts`, ported with its tests); "Open with Neovim" and "Open with Built-in Editor" in the palette choose either. Markdown files open in the editor until the Markdown viewer exists (Phase 7) |
| Monaco's Vim mode (`monacoVimMode`, the `monaco-vim` package) | `tempest-core::vim`, `editor_view.rs` | 5 | done for the scope in PLAN.md decision 3: motions with counts (`h j k l w b e W B E 0 ^ $ gg G f t F T ; , % { }`, `ctrl-d/u/f/b`), visual and visual-line selection, `d c y > <` with motions and text objects (`iw aw`, quotes, brackets), `x X D C s S r ~ J p P o O i a I A u ctrl-r`, `gd` (go to definition), `/` (search); a mode line under the editor. Not there, by decision: ex commands, macros, marks, named registers, `.` repeat, block cursor |
| `src/bun/lsp/`, `components/editor/lsp/` | `crates/tempest-lsp`, `crates/tempest-app/src/lsp.rs` | 5 | in progress. Done: framing, document store, the server process, recipes (same servers and pinned versions), installers, the registry with document sync; in the editor: diagnostics, hover, go to definition (across files), completion, honouring `lspDisabled` and a repository's `disableLsp`; a strip under the editor with the server's state, its error, Restart and Stop (in place of the footer popover). Checked against the real typescript-language-server. Not yet: references, rename, signature help, inlay hints, code actions, symbols, formatting, the server's log and memory use in the status strip |
| `src/bun/formatters/` | `tempest-core::{formatters, editorconfig}`, `editor_view.rs` | 5 | in progress. Done: the nine external providers (Prettier, Ruff, Black, clang-format, gofmt, rustfmt, dart format, terraform fmt, shfmt) with the same applicability rules and arguments, settings resolution (global, repository, per language), `.editorconfig` (ported with its tests), trim-trailing-whitespace and final-newline on save, format on save within the configured time, Format Document (⇧⌥F). The LSP provider: when no external formatter applies, or `lsp` is the configured one, the file's language server formats it and its edits are applied (`tempest-lsp::edits`, with UTF-16 positions). Not yet: range formatting, and with it format on paste and on type; the formatter list in settings |
| `src/bun/file-tree/`, `sidebar/FileTree*.tsx` | `tempest-core::file_tree`, `app_view/files.rs` | 6 | in progress. Done: the service (listing with ignore rules, watching, create, trash), and in the sidebar (⌘2): the current workspace's tree, expanding lazily, updating as files change, opening a file on click, with Reveal in Finder, Copy Path and Move to Trash. Not yet: New File and New Folder in the UI, rename, revert, keyboard navigation, remembering what was expanded, the activity bar that switches sidebar modes |
| `src/bun/find-in-files/`, `components/find-in-files/` | `tempest-core::find_in_files`, `app_view/find.rs` | 6 | done, pending a look at the panel on screen (the screen was locked when it was built): ripgrep search with the same flags and limits, tested against real ripgrep; a panel (⇧⌘F) that searches as you type, with case and regex toggles, arrow keys and Enter to open the match at its line |
| `components/runpane/`, `layout/Script*.tsx`, custom/package/Maven/Gradle scripts | | 6 | not started |
| `components/settings/`, `onboarding/`, `help/` | `AppView::render_keymap_help` | 6 | in progress. Done: the keymap reference tab (`help.keymap`, also in the Help menu): every command by category with its effective keys, commands this build lacks dimmed. Built while the screen was locked, so not yet looked at. Not yet: the Settings dialog, the keybinding recorder, onboarding |
| `src/bun/editor/open-in.ts`, the Open In menu | `tempest-core::open_in`, `app_view/dialogs.rs` | 6 | done: the same list of editors, terminals and file managers, detected by bundle or binary; a workspace's context menu offers "Open in …" for each one installed (Neovim opens in a terminal tab) |
| `components/footer/`, `usage/`, `src/bun/usage/` | | 6 | not started |
| `components/browser/`, `src/bun/browser/` | | 7 | not started |
| `components/markdown/`, `src/bun/markdown/`, `mcp/mermaid-html-builder.ts`, `components/image/` | | 7 | not started |
| `src/bun/vcs/git-commit-provider.ts`, `jj-commit-provider.ts`, `shared.ts` (language map), `components/vcs/` | `tempest-core::vcs::git_changes`, `vcs::jj_changes` | 8 | in progress. Done: the Git backend (status, stage/unstage, revert, commit/amend, push, file diffs, recent commits, the since-trunk and single-commit scopes, branches and remotes, pull/fetch/merge/rebase), tested against real repositories. The jj backend (log with its graph, new/edit/describe/abandon/rebase/restore with preview, undo, fetch/push, bookmarks, changed files and file diffs for a revision or a range), tested against a real repository. The working copy is marked with `current_working_copy()`: tempest2's `working_copies()` is empty in a repository with one workspace. Languages come from `tempest-core::files`. Not yet: the views |
| `src/bun/ai-context/`, `components/ai-context/` | | 8 | not started |
| `src/bun/session-insights/`, `components/session-panel/` | | 8 | not started |
| `src/bun/history/`, `components/history/` | | 9 | not started |
| `src/bun/pr/`, `components/pr/`, `components/code-review/`, `hooks/tempest-channel.ts` | | 9 | not started |
| `.github/workflows/`, `electrobun.config.ts`, `scripts/release.sh`, `.claude/skills/release` | | 10 | not started |
| `components/progress/`, Progress RPCs | | | dropped |
| `src/bun/scheduled-work/`, `components/scheduled-work/` | | | dropped (to be redesigned) |
| `src/bun/http-server.ts`, `remote-terminal-hub.ts` | | | dropped (iOS app instead) |
| `src/shared/rpc-schema.ts`, `state/rpc-client.ts`, `terminal-output-sequencer.ts` | | | dropped (no RPC layer) |

## Deliberate differences

Places where tempest3 does not do what tempest2 does. Everything else is meant to match.

| Area | tempest2 | tempest3 | Why |
| --- | --- | --- | --- |
| Data directory | `~/.config/tempest` | `~/.config/tempest3-dev` until cutover | A development run must not touch the live installation. |
| `config.json` unknown keys | Dropped on load | Carried through load and save | Both versions can share a file; Remote control settings survive. |
| `repo-settings.json` | Whole file rewritten from typed data | Entries kept as raw JSON; saving one leaves the rest untouched | An entry this version cannot read is not lost. |
| `session-state.json` | One unreadable workspace or tab fails the load | Unreadable workspaces and tabs are skipped; unknown top-level keys kept | Robustness across versions. |
| Removing a pane | Every split on the path gets even ratios | Only the split that lost a child is evened out | Keeps the user's sizes elsewhere. |
| Session-state flush | Async, with in-flight tracking | Synchronous, atomic rename | No overlapping writes to serialize; the caller runs it off the main thread. |
| Workspace manager | Pushes changes through callbacks and owns the 15 s sidebar timer and its cache | Methods return what changed; the UI owns timing and its own copy of the lists; sidebar details are gathered from `sidebar_targets()` without the manager's lock | No RPC layer to push through, and nothing slow may hold up the UI. |
| `Workspace` | Carries a `status` field, always `idle` here | No status field | Activity belongs to the attention state, ported in Phase 4. |
| Git branch list | Short ref names; `origin/HEAD` shows up as a branch called `origin` on current Git | Full ref names, with `HEAD` pointers skipped | Fixes a stray entry. Branches on remotes other than origin keep the remote's name. |
| Remote slugs | Two regexes over `git remote -v` | Hand-written parser, same results for SSH and HTTPS URLs | No regex dependency yet. |
| VCS commands | Inherit the app's environment | `PATH` is set to the login shell's path | Hooks and credential helpers resolve the same way as in a terminal. |
| Commands | Includes Toggle Progress View (⌘3) and Toggle Developer Tools (⌘⌥I) | Both absent | The Progress view is dropped, and there is no webview to inspect. Overrides for those ids in `config.json` are ignored. |
| Scrollback serialization | xterm.js's serialize addon | Our own serializer over the terminal grid: text plus SGR colour and style, 200 lines | Same file format and the same restore marker; cursor position and modes are not saved, as before. |
| Daemon | One Bun script, single-threaded | A Rust binary with a thread per client and per terminal, sharing state behind one lock | Same protocol and file layout. Build ids hash the binary, so tempest2's and tempest3's daemons are separate generations that can list and stop each other. |
| Daemon output | Coalesced per event-loop tick | One frame per read from the PTY | There is no event loop to coalesce in; reads are already up to 64 KB. |
| Daemon stop | Hangs up at once | Lets queued frames (such as the shutdown response) be written first, for up to a second | A client must not lose the answer to its own shutdown request. |
| Session daemon | `tempest-ptyd`, Tempest's own | herdr-core (`hc`), an external project | It keeps screen state, so only visible terminals need an emulator in the app; it records agent status itself; and it brings agent messaging and remote machines. Changes to tempest2's daemon, hook journal or MCP front door have no direct counterpart here: port their intent, not their code. |
| Keychain | `security` CLI | Same | The plan said `security-framework`; items tempest2 created are owned by the CLI, so the API would prompt for access. |
| Agent secrets from the Keychain | `NAME='value'` in front of the command line | Passed in the terminal's environment | herdr-core records and lists each terminal's command line. |
| Pi extension | Writes to the hook socket | Runs `tempest-hook pi_session_start` | There is no hook socket; herdr-core holds the status. |
| Agent state machine | `AttentionManager` derives working / needs input / done from hook events | herdr-core holds each terminal's status and turn count; `tempest-core::attention` only decides what to announce | The state outlives the app, and one source of truth serves the CLI and other clients. |
| Agent control | A service and Unix socket in the app, found through `TEMPEST_CONTROL_INFO` | The `tempest` CLI talks to herdr-core itself | herdr-core already does the hard parts (safe typing, waiting, status), and it works with the app closed. |
| Agent ids | Regenerated when the app restarts | The terminal id, stable for the life of the agent | The terminal outlives the app. |
| `agent send` to a working agent | Queued until the agent is idle | Typed in at once (after any unsent draft of the user's) | herdr-core's policy; the agents queue input themselves. |
| `agent send` to an agent at a permission prompt | Queued | Refused with an error unless `--now` | Nothing is left waiting in a queue that only the app could flush. |
| Workspace name in a message header | The workspace's name | The last component of its path | Avoids asking the VCS tools on every send; the two agree for every workspace but a repository's own. |
| MCP server | One HTTP server in the app, with a bearer token per agent tab | `tempest mcp` over stdio, started by each agent | No port, no token and no daemon front door; the server inherits the agent's environment, which is how it knows who is calling. |
| Installing npm language servers | The bundled Bun runs `bun add` | `bun add` if Bun is on `PATH`, else `npm install` | There is no bundled Bun. |
| A language server's own requests (`workspace/configuration`, `client/registerCapability`) | Ignored | Answered with an empty result | Some servers wait on the answer. |
| Document URIs | `file://` + the path as it is | Percent-encoded | A path with a space is otherwise not a valid URI. |

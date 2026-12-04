# Multiple windows

How Tempest runs several full windows in one process without duplicating state, timers, or terminals.

## Architecture: `AppCore` vs `AppView`

One process-wide `Entity<AppCore>` (`crates/tempest-app/src/app_view/core.rs`) owns everything that belongs to the application as a whole:

- Configuration, keymap overrides, paths, repositories, worktrees, SSH hosts and host folders (`WorktreeManager`, `HostFolders`, `machines`).
- Session state (`SessionStateStore`), scrollback store, layout store, diff comments, review sessions, issue links, PR watch store, multi-agent fan-out runs (`fan_out_runs`, `launch_overrides`).
- Live backend resources: the `SessionHost` (`hc`) connection, hosted terminal metadata (`hosted`, `running`), terminal views (`terminals`), built-in editors (`editors`), live `BrowserView` / `WKWebView` tabs (`browsers`), history views (`history_views`), file trees (`file_trees`), run panes (`run_panes`).
- Process-wide services and background loops: `LspRegistry` and LSP memory sampler, `browser.sock` listener, `Attention` and notification policy, usage & subscription pollers, sidebar refresh timer, scrollback autosave timer, updater, phone daemon status watcher.
- The open-window registry (`windows: Vec<WindowRecord>`), singleton Settings owner (`settings_window`), and `pending_detached_trees` (in-flight tabs moving to a newly opening window so `drop_closed_terminals` never tears them down in transit).

Each window is an `Entity<AppView>` (`crates/tempest-app/src/app_view.rs`) holding only per-window UI state:

- `window_id`, `window_handle`, `detached` flag, `selected` worktree, `focused_panes`, `maximized_panes`.
- Per-window chrome and overlays: sidebar visibility/width/mode, Session panel visibility/width, command palette, dialogs, Code Review, Worktree Manager, Agent Runs (`fan_out_view`), Session Manager, Scheduled Work, Find in Files, VCS view, tab drag state, and focus handle.
- `AppView` observes `Entity<AppCore>` so shared mutations repaint every window, while `AppCore` background loops start strictly once per process.

### GPUI entity re-entrancy rule

`AppView` frequently calls `self.core.update(cx, ...)`. Therefore, `AppCore` must **never** synchronously call `view.read(cx)` or `view.update(cx, ...)` on an `AppView` (or `handle.update(cx, ...)`) while `AppCore` is being updated:

- Always fan out `AppCore -> AppView` notifications via `cx.defer(move |cx| ...)` or after `AppCore::update` returns in an async task.
- Cache small per-window fields `AppCore` needs synchronously (`worktree`, `detached`, `detached_tree`, `focused_pane`, `fan_out_view_open`, `frame`, `display_uuid`, `is_active`, `visible_terminals`) on `WindowRecord`.

## Primary vs detached windows and one-owner rules

Every worktree, terminal, agent, browser page, and editor tab has **at most one owning window at a time** (showing the same hosted terminal in two windows simultaneously with two different sizes is intentionally out of scope):

- **Primary windows** (`detached == false`): own `core.trees[worktree]`. Opening a worktree that is already owned by another primary window activates that window instead of showing the worktree twice. `New Window` (`window.new`, ⌘⇧N) picks the first known worktree not currently owned by any primary window (or opens blank if all worktrees are already open).
- **Detached windows** (`detached == true`): created by **Move Tab to New Window** (`tab.move-to-new-window`) or dragging a tab out of a window. A detached window is scoped to its source `worktree`, starts with sidebar and Session panel hidden, and stores its popped-out tabs in `WindowRecord::detached_tree`.
  - Moving a tab between windows (`move_tab_between_windows`) is permitted when the target window owns the same worktree (or is blank) and refused with a notice when the target shows a different worktree.
  - When a detached window's last tab moves back into another window, the detached window automatically unregisters and closes.
  - Opening a file or viewer already open in a detached window activates that window and selects the tab rather than duplicating it.
- **Settings** stays a single window: `open-settings` while Settings is already open in another window brings that window forward.

## What "the worktree in front" means across windows

Everything that previously assumed one window routes to **the window that owns the relevant tab/worktree, else the active (key) window, else the most recently active window**:

- **Session panel & status bar**: per-window, reading the window's own `selected` worktree and focused tab; LSP memory samples all worktrees currently open in any window.
- **Hosted terminal visibility & attention**:
  - `AppCore::recompute_visibility` keeps hosted terminal emulators attached for the **union** of tabs visible in *any* open window (so a visible terminal in an unfocused second window stays live and repaints).
  - Only terminals visible in the **active (key)** window are marked seen in `Attention` (so an unfocused second window does not silently swallow unseen notifications).
  - Notifications emit once from `AppCore`; clicking a notification banner (`focus_terminal_from_notification`) or Attention list item activates the owning window (detached or primary) and focuses that tab.
- **CLI & MCP labels (`tempest.focus`, `tempest.show`, adopted agents)**: route to the window owning the terminal/worktree if open, else the key window.
- **Run pane**: `core.run_panes` is keyed by worktree path and rendered in the window showing that worktree (and Run-pane notification click-through activates that window).
- **`browser.sock` RPCs**: `window_for_browser_rpc` routes to the window owning the calling agent's worktree if open, else the key window.

## Moving live tabs across windows

- **Hosted terminals (`herdr-core`)**: moving a tab removes its old `TerminalView` from `core.terminals` (detaching the old view without closing the session in `hc`); when the destination window renders the tab, `AppCore::terminal_for` attaches a fresh `TerminalView` at the new window's size without restarting the underlying program.
- **Local PTYs (`TEMPEST_NO_DAEMON=1`)**: the existing `Entity<TerminalView>` stays in `core.terminals` and renders directly in the new window.
- **Built-in editors (`EditorView`)**: the same `Entity<EditorView>` stays in `core.editors` with unsaved text, dirty flag, undo stack, and LSP state intact; `EditorView` rebinds its `attached_window` handle on render in the new window.
- **Browser / Markdown / Image tabs (`BrowserView`)**: the same `Entity<BrowserView>` stays in `core.browsers`; on render in a new window, `BrowserView::rebind_window` calls `Page::reattach`, reparenting the live `WKWebView` into a fresh `NativeView` on the new window without reloading the page.
- **Cross-window tab drag**: left-dragging a tab tracks pointer motion against every open window's cached `frame` and `display_uuid` (`cx.displays()`), highlighting valid target windows and either moving the tab on drop or creating a new detached window at the cursor position when dropped outside all windows.

## Persistence and close / quit semantics

- `session-state.json` stays `version: 1` and keeps `selectedWorkspacePath` and `workspaces` populated so older Tempest 3 builds and tempest2 remain readable, while unknown keys are preserved via `#[serde(flatten)] extra`.
- Open windows are stored under the top-level `windows` array (`id`, `worktreePath`, `detached`, `paneTree` for detached windows, `frame`, `displayUuid`, sidebar and Session panel state). On startup, `initial_window_options` places Window 1 directly on its saved frame/display, and `plan_windows_restore` reopens the rest while enforcing primary-worktree uniqueness.
- **Closing a window**:
  - Closing the **last** window triggers `request_quit` (identical to single-window quit).
  - Closing one of several **primary** windows closes only that window immediately (its worktree pane tree stays parked in `core.trees`).
  - Closing a **detached** window closes its tabs, so it asks `"Close this window?"` first if any tab has unsaved editor changes or a running terminal, and drops its view entities (`editors`, `browsers`, `history_views`, terminals) on unregister.

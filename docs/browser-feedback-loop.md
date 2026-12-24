# Proposal: The Browser as a Feedback Loop in Tempest 3

**Status:** Design proposal (revised 2026-12-01 after user review)
**Scope:** Research and architecture for bidirectional browser ↔ agent workflows in Tempest 3 (Rust + GPUI + `WKWebView`)

---

## Executive Summary

Tempest 3 already has a fast, native browser pane (`WKWebView` composited via GPUI's `NativeView`) and one-way agent → browser artifact display (`show_webpage`, `show_markdown`, `show_mermaid_diagram`). What is missing is the feedback loop that four of five competitors now ship:

1. **User → Agent:** Point at an element or drag a region on a live page and send its markup, computed styles, and cropped screenshot directly to a coding agent tab.
2. **Agent → Browser:** Let an agent open/navigate a visible tab, inspect its rendered structure, click/type, take screenshots, read console errors, wait for state changes, and hand off to the user when a human login or step is needed.

**Recommendation:**

- **Build natively on `WKWebView`** rather than bundling Chromium or a headless browser sidecar. `WKWebView` cannot speak Chrome DevTools Protocol (CDP) or WebDriver BiDi, so Tempest should adopt the ergonomics of Playwright MCP / Claude Preview / Orca (compact accessibility-like snapshots with short element refs `e1`, `e2`, ...) implemented over public macOS WebKit APIs (`WKContentWorld`, `WKUserScript`, `WKScriptMessageHandler`, `callAsyncJavaScript`, `takeSnapshotWithConfiguration`, and `WKWebsiteDataStore`), while documenting the specific CDP gaps honestly.
- **Ship User → Agent element & region pick first (Phase 1).** It delivers the biggest daily UX win ("pointing at a bug instead of describing it"), requires **no new IPC socket**, builds directly on `herdr-core`'s existing `terminal.send` draft-safe delivery, and carries minimal security surface.
- **Add a narrow, local-only Unix socket (`$TEMPEST_CONFIG_DIR/browser.sock`, `0600`) for Agent → Browser (Phase 2).** Terminal control stays exclusively on `herdr-core` (PLAN.md Phase 4), while browser automation talks to `Tempest.app` only because `WKWebView` lives inside the UI process.
- **Make agent driving unmistakably visible and safe (Phases 2–3):**
  - Draw a **visible agent overlay** over driven tabs with a stylized colored cursor (Tempest's mauve accent, configurable) that glides to each target with a brief highlight and click ripple, while blocking accidental human clicks/typing (scrolling to watch stays allowed) and keeping tamper-proof **Take over** and **Stop** controls in GPUI chrome.
  - Default agent tabs to a **per-workspace persistent isolated `WKWebsiteDataStore`** (never touching the user's normal `defaultDataStore` cookies), paired with a **`browser_request_user` handoff** (and unilateral **Take over / Hand back**) so the user can log into authenticated sites without ever exposing credentials or fighting the agent.

---

## 1. What Tempest 3 Has Today

### 1.1 Browser Pane (`crates/tempest-app` & `crates/tempest-core`)

| Component | Location | Current Capability |
| --- | --- | --- |
| Native WebKit wrapper | `crates/tempest-app/src/browser_view.rs` (`native::Page`, `Delegate`) | Instantiates a bare `[WKWebView alloc] init]` wrapped in GPUI's `NativeView` using `objc2` + `block2`. Implements `WKNavigationDelegate` (`didStartProvisionalNavigation`, `didCommitNavigation`, `didFailProvisionalNavigation`, `decidePolicyForNavigationAction`, `decidePolicyForNavigationResponse`), `WKUIDelegate` (`createWebViewWithConfiguration` opens new-window links in-pane), and `WKDownloadDelegate`. |
| Page → App events | `browser_view.rs` (`PageEvent`, `UnboundedSender`) | Objective-C delegate callbacks push `PageEvent` (`Failed`, `Committed`, `NewWindow`, `DownloadAsked/Finished/Failed`) over a `futures::channel::mpsc::unbounded` channel into an async GPUI task on `BrowserView`. URL, title, loading, and back/forward state are polled every `500 ms` (`POLL`). |
| Script execution | `browser_view.rs` (`native::Page::run_script`) | Calls `evaluateJavaScript:completionHandler:nil` (fire-and-forget, main thread). Used by Find in Page (`window.find(...)`), closing Find (`window.getSelection().removeAllRanges()`), and `run_script_for_testing`. |
| Reserved shortcuts | `browser_view.rs` (`key_bindings`, `NativeView::reserve_action`) | Reserves 9 shortcuts (`cmd-f/g/shift-g/=/+/-/0/r/l`) so the pane receives them even when `WKWebView` has keyboard focus; all other keys pass through to the page. |
| Toolbar & inline bars | `browser_view.rs` (`Render for BrowserView`) | Back/forward/reload, address bar (`InputState`), per-repo bookmarks (`tempest_core::bookmarks`), More menu, plus collapsible inline bars below the toolbar (`find_bar`, `rename_bar`) that avoid floating popup z-order issues over `NativeView`. |
| Tab lifecycle & `show_page` | `crates/tempest-app/src/app_view/browser.rs` | `sync_browsers` creates `BrowserView` entities lazily only for tabs currently in front and drops them when closed. `NativeView` hides unpainted views on tab switch while keeping page state alive. `show_page` opens/reloads an agent-requested URL in a pane *other than* the agent's pane when available so the agent's terminal is never covered. |
| Headless browser rules | `crates/tempest-core/src/browser.rs`, `url_utils.rs`, `pane.rs` | Pure-Rust, GPUI-free failure classification, HTML-escaped error page, URL scheme guards (`page_may_go_to`, `opens_in_pane`, `is_navigable`), download naming/locking (`DownloadPlaces`), and `PaneNode::browser_urls()`. |
| Smoke-run & test aids | `app_view.rs` (`L880-L926`), `app_view/browser.rs` (`tests`), `app_view/test_support.rs` | `TEMPEST_OPEN_URL`, `TEMPEST_BROWSER_SCRIPT`, `TEMPEST_BROWSER_KEYS`, `TEMPEST_DOWNLOADS_DIR`. Because `NativeView::new` fails in headless test windows, `app_view/browser.rs` tests drive `BrowserView::page_event` directly via `app_on_repo`. |

### 1.2 MCP & CLI Control Surface (`crates/tempest-control` & `crates/tempest-hc`)

| Component | Location | Current Capability |
| --- | --- | --- |
| Stdio MCP server | `crates/tempest-control/src/mcp.rs` (`tempest mcp`) | Line-delimited JSON-RPC 2.0 over stdio, spawned as a child of each agent (`claude`, `codex`, `antigravity`, Pi extension). Exposes `show_webpage`, `show_markdown`, `show_mermaid_diagram`, and 11 agent-control tools, gated by `McpToolConfig` in `config.json`. Currently returns text-only MCP content (`[{ "type": "text", "text": ... }]`). |
| Shared CLI contract | `crates/tempest-control/src/{cli,args,format,manual}.rs`, `crates/tempest-cli` | Same service backing MCP and `tempest` CLI (`--json`, stable exit codes, `--skill` manual), keeping contracts aligned with `tempest2`. |
| One-way agent → browser path | `service.rs` (`Control::show_page`), `tempest-hc/src/labels.rs` (`SHOW`), `app_view/agents.rs` (`L240-L256`) | `tempest mcp` writes HTML to `$TEMPEST_CONFIG_DIR/mcp-pages/<uuid>.html` and sets the `tempest.show` label (`<timestamp>:<path>`) on its own terminal in `herdr-core`. `AppView` receives the `labels` event (ignoring remote SSH terminals) and queues `pages_to_show`. No response flows back to the agent. |
| Safe delivery into agent terminals | `service.rs` (`Control::send`), `text.rs` (`sanitize_message`), `inbox.rs` | Uses `herdr-core`'s `terminal.send` (90 s timeout), which waits for the user's unsent draft/keyboard quietness and refuses (`blocked`) when the agent is at a permission prompt (`needs_input`). `sanitize_message` strips all CSI/OSC/DCS escape sequences (including `\x1b[201~` bracketed-paste end markers) and control chars. Appends a verbatim copy to `inbox/<agent>.jsonl`. |
| No app server (today) | `PLAN.md` Phase 4, `AI_DOCS/terminals-and-agents.md` | Tempest 3 intentionally has no HTTP server or general control socket in `Tempest.app`; all terminal/agent state lives in `herdr-core`. |

### 1.3 What Can Be Reused vs. What Is Missing

- **Ready to build on:** `WKWebView` + GPUI `NativeView` + `objc2`/`block2` delegate pattern; `PageEvent` async channel; `NativeView::reserve_action`; inline toolbar-adjacent bars (`find_bar` pattern); `show_page`'s beside-pane placement; `herdr-core`'s `terminal.send` + `sanitize_message` + `inbox`; `McpToolConfig` gating; `tempest-core::browser` headless logic pattern; `app_on_repo` + synthetic `PageEvent` testing.
- **Missing today:** `WKWebViewConfiguration` setup (currently uses default `init`); `WKUserContentController` + `WKUserScript` + `WKScriptMessageHandler` (page → app messaging); `WKContentWorld` isolation; async JS evaluation returning values (`callAsyncJavaScript`); visual capture (`takeSnapshotWithConfiguration`); `WKWebsiteDataStore` profile isolation; `didFinishNavigation:` and JS `alert`/`confirm`/`prompt` delegate methods; MCP `image` content blocks; bidirectional IPC from `tempest mcp` / `tempest` CLI to `Tempest.app`.

---

## 2. Competitive Landscape & Protocol Analysis

### 2.1 How Competitors Implement the Loop

| Product | Browser Engine & Bridge | User → Agent (Pick / Annotate) | Agent → Browser (Drive & Inspect) |
| --- | --- | --- | --- |
| **Orca** (`stablyai/orca`, MIT) | Electron `WebContentsView` / `<webview>` + `AgentBrowserBridge` attaching CDP sessions (`Page.navigate`, `Emulation.*`) and `agent-browser` helper. | **Design Mode** toolbar (Grab `⌘C`, Annotate `⌘⇧C`, Draw). Click an element or annotate a region to capture outerHTML, computed CSS, DOM selector/path, viewport dimensions, and optional source-map/component info; paste/send to active agent or read via `orca tab annotations --json`. | `orca` CLI commands (`orca goto`, `orca tab create`, `orca snapshot` producing element refs `e0`/`e1`, `orca click --element <ref>`, `orca fill`/`type`, `orca screenshot`/`full-screenshot`, `orca eval`). |
| **T3 Code** (`pingdotgg/t3code`, MIT) | Electron `WebContentsView` natively on desktop; headless Chromium streaming for web/mobile/remote; Playwright/CDP-style automation layer. | **Element Picker & Region Annotations** in the built-in preview panel. Selected elements/regions attach directly into the chat composer as inline context chips. | `preview_*` tools (`preview_open`, `preview_navigate`, `preview_snapshot`, `preview_status`, click, type, screenshot) using accessibility trees with element refs. |
| **Codex** (OpenAI Desktop / ChatGPT Work) | Built-in desktop browser preview (Chromium/Electron-class). | **Annotate mode** in browser toolbar: click an element or drag a region, type an anchored plain-language instruction, and send directly to Codex to edit that component without re-rolling. Also defines a **Browser Annotation API** for apps to supply custom selection targets and component metadata. | Built-in browser preview navigation and verification tools. |
| **Claude Code Desktop** | Built-in **Claude Preview MCP** (`mcp__Claude_Preview__*`) driving a browser + dev-server lifecycle via `.claude/launch.json`. Claude's browser tooling draws a visible orange overlay and cursor over the page while driving so the user can follow along. | Partial: visual/screenshot annotation rather than full DOM element grab. | ~14 MCP tools: `preview_start`, `preview_stop`, `preview_list`, `preview_logs`, `preview_navigate`, `preview_screenshot`, `preview_snapshot` (A11y tree), `preview_inspect` (selector attributes/box), `preview_click`, `preview_fill`, `preview_eval`, `preview_console_logs`, `preview_network`, `preview_resize`. *(Notable real-world pitfall: screenshots time out in some versions when the preview pane is backgrounded.)* |
| **Playwright MCP** (`@playwright/mcp`, benchmark) | Playwright over Chromium/Firefox/WebKit. | N/A (agent-only). | Industry-standard LLM tool design: `browser_snapshot` returns a compact accessibility tree with short refs (`e1`, `e2`, ...) so `browser_click`/`browser_type` avoid brittle CSS selectors and pixel guessing; `browser_console_messages` exposes page logs/errors. |

**Key takeaway across all four competitors:** Every successful agent-driving design converges on **accessibility-style structural snapshots with short element refs** (`e1`, `e2`, ...) paired with **screenshots on demand** and **console/error capture**—not raw full-DOM HTML dumps and not pixel-only clicking. On the human side, **unified element click + region drag + short inline comment** is the winning UX, and a **visible animated cursor overlay** makes watching the agent verify its own work genuinely legible.

### 2.2 Can Tempest 3 Reuse CDP, Playwright MCP, or WebDriver BiDi on `WKWebView`?

**No—not on the embedded `WKWebView`.**

- **Chrome DevTools Protocol (CDP):** Chromium-only. Orca, T3 Code, and Claude Desktop get CDP because they run on Electron (Chromium). Tempest 3 deliberately chose native `WKWebView` over GPUI's `NativeView` (`docs/phase0-spikes.md`) to avoid shipping a 150–300 MB Chromium binary and keep idle memory and latency low.
- **WebDriver BiDi / `safaridriver`:** Apple does not expose WebDriver BiDi natively on embedded `WKWebView` instances on macOS. `safaridriver` automates Safari, not arbitrary in-process `WKWebView` panes inside third-party apps, and macOS security boundaries block external drivers from attaching to embedded views. Setting `webView.isInspectable = true` (macOS 13.3+) allows a human to attach Safari's Web Inspector GUI, not programmatic CDP/BiDi driving.
- **Playwright MCP:** Playwright drives its own bundled browser binaries (including its own patched WebKit build), not an existing `WKWebView` inside `Tempest.app`. Running a separate headless browser would break the core advantage of Tempest's pane: watching the agent work visibly in the same tab where you can immediately take over or pick an element to steer it.

**Design consequence:** Tempest 3 should implement the **Playwright MCP / Claude Preview / Orca contract and ref-snapshot model** directly over `WKWebView`'s public macOS APIs. External `@playwright/mcp` remains a clean complement for users who specifically need cross-browser CI parity, full CDP network interception/mocking, or mobile device emulation.

---

## 3. Proposed Design for Tempest 3

### 3.1 Architecture & Transport Overview

```mermaid
flowchart LR
  subgraph app["Tempest.app (UI process)"]
    bv["BrowserView + native::Page<br/>(WKWebView via NativeView)"]
    gp["GPUI Chrome Bar<br/>(Take over / Hand back / Stop)"]
    iw["Isolated WKContentWorld<br/>(picker, overlay cursor, input shield, snapshot, actions)"]
    pw["Page WKContentWorld<br/>(minimal console shim)"]
    av["AppView<br/>(tab registry, control state, Send bar)"]
    bs["browser_server<br/>(background thread, browser.sock)"]
    bv --> iw
    bv --> pw
    bv --> gp
    iw -- "WKScriptMessageHandler<br/>(tempestPicker / tempestAgent)" --> bv
    pw -- "rate-limited handler<br/>(tempestConsole)" --> bv
    bv <--> av
    bs <--> av
  end

  hc["herdr-core (hc)<br/>terminals + terminal.send"]
  mcp["tempest mcp / tempest browser CLI"]
  agent["Agent PTY<br/>(Claude / Codex / Pi / Agy)"]

  av -- "User -> Agent:<br/>terminal.send (bg thread)" --> hc --> agent
  agent -- "MCP stdio / CLI" --> mcp
  mcp -- "Agent -> Browser:<br/>JSON-RPC over browser.sock" --> bs
  mcp -- "Agent control & show_*" --> hc
```

#### Why `browser.sock` (and not `herdr-core` labels)?

`PLAN.md` Phase 4 eliminated Tempest 2's general HTTP control server because `herdr-core` already owns terminals and handles `terminal.send`/`read`/`wait`. For `show_webpage`, one-way notification via a terminal label (`tempest.show`) was enough.

Interactive browser driving is structurally different:

1. `WKWebView` is an `NSView` that **must** live inside `Tempest.app`'s process on macOS's main thread.
2. Agent tools (`browser_snapshot`, `browser_screenshot`, `browser_click`, `browser_wait`, `browser_request_user`, `browser_console`) require **correlated request/response RPC** with structured payloads, binary PNG screenshots, and cancellation when the user clicks **Take over** or **Stop**.
3. Tunneling request/response RPC through `herdr-core` terminal labels would broadcast large blobs to all subscribers, pollute persisted terminal metadata, lack concurrency/cancellation, and introduce polling latency.

Therefore, `Tempest.app` binds a **narrow, browser-only Unix domain socket** while running:

- **Path:** `$TEMPEST_CONFIG_DIR/browser.sock` (`0600` permissions, unlinked on clean shutdown and replaced on startup after stale-socket check). Because macOS limits `sockaddr_un.sun_path` to **104 bytes**, if `$TEMPEST_CONFIG_DIR/browser.sock` exceeds 96 bytes (common in scratch test dirs), hash the canonical config dir into `/tmp/tempest-browser-<fnv1a8>.sock` (same pattern as `tempest_hc::session_for` in `crates/tempest-hc/src/lib.rs`).
- **Protocol:** Newline-delimited JSON-RPC 2.0 (matching `tempest-hc` and `tempest-lsp`), with request cancellation on client disconnect so an aborted `browser_wait` or `browser_request_user` cleans up immediately.
- **No HTTP port, no remote listener, no terminal-control endpoints.** When `Tempest.app` is closed, `tempest browser ...` and `browser_*` MCP tools return a clean `app_not_running` error (never blocking or hanging), while all existing `herdr-core` agent-control tools and `show_*` fallback continue working identically.
- **Sandbox compatibility:** Agent MCP servers (`tempest mcp`) run as direct children of the agent host process (which already reaches `HC_TERMINAL_SOCKET`), so `browser.sock` works inside sandboxed bash sessions just like `reply_to_agent`.

---

### 3.2 User → Agent: Pick an Element or Region

#### Interaction & Gesture Flow

1. **Enter Pick Mode:** Click the crosshair **Pick** button in `BrowserView`'s toolbar, or press `⌘⇧E` (registered as a `BrowserPane` action and reserved via `NativeView::reserve_action` so it works while `WKWebView` has keyboard focus). Pressing `Escape` (or clicking Pick again) cancels immediately.
2. **Unified Element + Region Gesture (no mode toggle needed):**
   - **Hover + Click (pointer movement < 6 px):** Element pick. A translucent highlight box tracks the hovered element with a compact floating label (`button.submit-btn · 142×36`). While hovering, `↑` / `↓` (or `⌥` + scroll) walks to the parent / first child element to handle overlapping wrappers.
   - **Click + Drag (≥ 6 px):** Region pick. Draws a selection rectangle in viewport coordinates, highlighting the region to be screenshotted and identifying the intersecting elements inside it.
3. **Click Suppression:** The picker registers capture-phase `pointerdown`/`mousedown`/`click`/`submit` listeners that call `preventDefault()` and `stopImmediatePropagation()` while active, so picking a Submit button or link never triggers navigation or form submission.
4. **Isolated Overlay Rendering:** The overlay is injected on demand into an **isolated `WKContentWorld`** (`tempest.client`) and attached inside a **closed Shadow DOM** root (`z-index: 2147483647`) on `document.documentElement`. Page CSS cannot style-bleed into it, and page scripts cannot inspect or forge messages to its handler (`window.webkit.messageHandlers.tempestPicker`, registered *only* in `tempest.client`).
5. **Cropped Screenshot Capture:** Upon click/drag completion, the overlay immediately removes itself (so the highlight box never pollutes the screenshot), posts the capture JSON + CSS viewport rect to `BrowserView` via `PageEvent::ElementPicked` / `PageEvent::RegionPicked`, and `BrowserView` calls `takeSnapshotWithConfiguration:` with the rect (padded by 16 px for element picks, exact rect for region picks). The PNG is encoded and written off the main thread to `$TEMPEST_CONFIG_DIR/browser-captures/<uuid>.png` (bounded retention: keep the most recent 50 files / 24 hours).

#### Send-to-Agent Bar (Fitting Tempest's Raw-Terminal Agents)

Unlike T3 Code or Codex, Tempest does not own a chat composer widget—Claude, Codex, Pi, and Antigravity run in raw terminals. Immediately after a pick completes, `BrowserView` opens a compact **Send-to-Agent bar** directly under the toolbar (the exact same GPUI layout slot used by `find_bar` and `rename_bar` in `browser_view.rs:859-931`, avoiding `NativeView` popup overlap issues):

- **Captured pill:** `button.submit-btn (142×36)` or `Region (420×180)` + toggleable **"Screenshot"** chip (on by default).
- **Note input (`InputState`, auto-focused):** Placeholder `"Describe the change or bug… (Enter to send)"`. Pressing `Enter` sends even if left blank.
- **Target agent dropdown:** Lists live coding-agent tabs in the current workspace (sourced from `AppView::hosted` + `PaneNode`), displaying tab label, agent kind, and live activity dot.
  - **Smart default:** (1) a visible agent tab in an adjacent pane of the same workspace, else (2) the last agent targeted from this browser tab, else (3) any live agent in the workspace.
  - If no agent is running in the workspace, show **Copy** and **Launch Default Agent** actions.
- **Actions:** **Send** (`Enter`), **Copy** (copies formatted text to clipboard, like Orca's `⌘C`), and **Cancel** (`Esc`).

#### Payload Format & Size Guardrails

All formatting and truncation live in `tempest-core::browser::pick` (headless, unit-tested). To avoid flooding a terminal TUI prompt with megabytes of DOM markup, the inline message is strictly capped (~2 KB text) while full details overflow to a companion JSON file if truncated:

```markdown
[Browser element from http://localhost:3000/settings (viewport 1280×800)]
Note: Align this button vertically with the search input and fix the clipped text.
Selector: button[data-testid="save-profile"]
Element: <button class="btn-primary" data-testid="save-profile">Save changes</button>
Box: x=912 y=124 w=142 h=36
Styles: display=inline-flex; align-items=center; padding=8px 12px; font-size=14px; color=rgb(255,255,255); background-color=rgb(59,130,246); overflow=hidden
Component: ProfileHeader (best-effort, if React/Vue fiber metadata present)
Screenshot: /Users/.../.config/tempest/browser-captures/9b4a...png
Recent console errors (1):
- TypeError: Cannot read properties of undefined (reading 'name') at ProfileHeader.tsx:42
```

- **Curated computed styles (~20 properties):** `display`, `position`, `flex-direction`, `justify-content`, `align-items`, `gap`, `grid-template-columns`, `width`, `height`, `margin`, `padding`, `color`, `background-color`, `font-family`, `font-size`, `font-weight`, `line-height`, `border`, `border-radius`, `opacity`, `overflow`, `z-index` (omitting empty/default noise).
- **HTML cap & redaction:** `outerHTML` capped at 1,500 chars / 25 lines; `<input type="password">` and `autocomplete="cc-*"/"one-time-code"` values replaced with `[redacted]`. Full untruncated capture (still password-redacted) is saved to `<uuid>.json` only when truncated, and its path is included.
- **Region picks** include the region's bounding rect, cropped screenshot path, common ancestor selector, and a concise list of up to 10 visible interactive/text elements intersecting the box.

#### Safe Delivery Into a Raw-Terminal Agent

- `AppView` delivers the message through **`herdr-core`'s `terminal.send`** on `cx.background_executor()` (reusing the exact same mechanics as `tempest_control::service::Control::send`):
  1. **Sanitize first:** Pass the entire formatted payload (including page URL, title, `outerHTML`, and console text) through `tempest_control::text::sanitize_message`. This strips every ANSI/CSI/OSC escape sequence (especially `\x1b[201~`) so malicious web content can never break out of bracketed paste and inject terminal commands.
  2. **Respect what the user is typing:** `herdr-core`'s `terminal.send` waits for keyboard quietness / empty draft before pasting, so it never interleaves with half-typed user input.
  3. **Respect permission prompts:** If the target agent is `blocked` (`needs_input`), `terminal.send` refuses with `blocked`; `BrowserView` surfaces an inline notice (`"Claude is waiting at a prompt — message not sent"`) with **Copy** and **Retry** buttons rather than typing into an approval prompt.
  4. **Record in inbox:** Append the delivered text to `inbox/<agent>.jsonl` (`tempest_control::inbox::append`) so `get_agent_messages` preserves it verbatim.
  5. **Fallback (`TEMPEST_NO_DAEMON=1`):** Without `herdr-core`, copy the payload to clipboard and show a clear notice.

---

### 3.3 Agent → Browser: MCP Tools, Matching CLI & `WKWebView` Mapping

All existing `show_webpage`, `show_markdown`, and `show_mermaid_diagram` tools remain **unchanged** (they stay lightweight, one-way artifact displays with system-browser fallback). Interactive browser driving adds a cohesive `browser_*` MCP tool set (gated by `mcpTools.browserControl`) with 1:1 `tempest browser <subcommand>` CLI equivalents.

#### Tool & CLI Contract Mapped to `WKWebView`

| MCP Tool | Matching `tempest` CLI | Read-Only? | `WKWebView` Mechanism |
| --- | --- | --- | --- |
| `browser_tabs` | `tempest browser list [--workspace <ws>] [--all]` | Yes | Reads `AppView::trees` + `BrowserView` state (`tab_id`, workspace, URL, title, `loading`, `control_state`, `visible`). |
| `browser_open` | `tempest browser open <url> [--workspace <ws>] [--focus] [--ephemeral]` | No | Creates a `PaneTabKind::Browser` tab in a pane **beside** the caller's agent (never covering the agent, reusing `show_page`'s placement), configured with the workspace's isolated `WKWebsiteDataStore`, entering `AgentDriving` mode with the overlay active. Loads via `loadRequest:` and awaits `didFinishNavigation:` (or timeout). Returns `tab_id`, `url`, `title`. |
| `browser_navigate` | `tempest browser navigate <tab_id> <url\|back\|forward\|reload>` | No | Validates origin policy and `AgentDriving` state, calls `loadRequest:` / `goBack` / `goForward` / `reload`, awaits `didFinishNavigation:` (or failure). |
| `browser_snapshot` | `tempest browser snapshot <tab_id> [--selector <css>] [--max-depth <n>] [--interactive-only]` | Yes | Runs snapshot script via `callAsyncJavaScript` in isolated `WKContentWorld`. Walks visible DOM (ignoring Tempest's overlay shadow host), assigns short refs (`e1`, `e2`, ...) stored in an isolated-world `Map<string, WeakRef<Element>>`, computes implicit/explicit ARIA role, accessible name, input values (password-redacted), checked/disabled state, and bounding boxes. Returns compact indented text tree + URL, title, viewport, unread console error count. |
| `browser_click` | `tempest browser click <tab_id> (--ref <eN> \| --selector <css> \| --x <x> --y <y>)` | No | Resolves ref/selector in isolated `WKContentWorld`, scrolls element into view, animates the agent cursor + target highlight + click ripple (§3.4), and dispatches `pointerdown`/`mousedown`/`focus`/`pointerup`/`mouseup`/`click`. Returns updated URL/title and any immediate error. |
| `browser_type` | `tempest browser type <tab_id> (--ref <eN> \| --selector <css>) <text> [--clear] [--submit]` | No | Glides the agent cursor to the field and highlights it (§3.4), focuses it in isolated world; for `<input>`/`<textarea>` uses native `HTMLInputElement.prototype.value` setter + `InputEvent('input', {bubbles:true})` + `Event('change', {bubbles:true})` so React/Vue/Svelte controlled inputs update reliably; supports `<select>` and `contenteditable`; optional Enter/form submit. |
| `browser_press` | `tempest browser press <tab_id> <key> [--ref <eN>]` | No | Glides cursor/highlight if `--ref` is given, then dispatches `keydown`/`keypress`/`keyup` (and scroll helpers for `PageDown`/`PageUp`/`Space`) on the focused/targeted element. |
| `browser_screenshot` | `tempest browser screenshot <tab_id> [--ref <eN> \| --selector <css> \| --rect x,y,w,h] [--save <path>]` | Yes | Temporarily hides the in-page cursor/highlight shadow root for one frame, calls `takeSnapshotWithConfiguration:completionHandler:` (setting `rect`, `snapshotWidth` capped at 1280 px, `afterScreenUpdates: true`), restores the overlay. Encodes PNG on a background thread, saves to `$TEMPEST_CONFIG_DIR/browser-captures/<uuid>.png`, and returns **both** an MCP `image` content block (base64 PNG) and the saved path. |
| `browser_console` | `tempest browser console <tab_id> [--level error\|warn\|log\|all] [--since <seq>] [--clear]` | Yes (unless `--clear`) | Reads from `BrowserView`'s bounded `ConsoleBuffer` (ring buffer of 500 entries populated by the `pageWorld` console/error shim + `WKNavigationDelegate` load failures; paused during `UserDriving`). |
| `browser_wait` | `tempest browser wait <tab_id> [--selector <css>] [--text <str>] [--load] [--network-idle] [--timeout <ms>]` | Yes | Uses `callAsyncJavaScript` (`async`/`await` with `MutationObserver` for selector/text, or pending `fetch`/XHR counter for network-idle) or awaits `didFinishNavigation:` on the native delegate. Aborts cleanly on Take over / Stop. |
| `browser_request_user` | `tempest browser ask-user <tab_id> <reason> [--url <url>] [--timeout <sec>]` | No | Transitions the tab to `UserDriving` (§3.5): lifts the overlay and input lock, shows an inline GPUI handoff banner with `reason` and **Hand back to agent** / **Cancel**, optionally navigates to `url`, and waits until the user hands back, cancels, closes the tab, or times out. Returns `{ outcome, tabId, url, title, allowedOriginsAdded }`. |
| `browser_eval` | `tempest browser eval <tab_id> <expression>` | No | *(Opt-in / restricted—see §3.6.)* Calls `callAsyncJavaScript:arguments:inFrame:inContentWorld:completionHandler:` and returns JSON-serializable result (size-capped). |
| `browser_close` | `tempest browser close <tab_id>` | No | Closes an agent-opened browser tab and tears down its `WKWebView`. Refuses to close user-opened tabs unless granted. |

> **MCP server note:** `crates/tempest-control/src/mcp.rs:562` currently wraps every tool response as `[{ "type": "text", "text": text }]`. Supporting `browser_screenshot` requires extending `call_tool` to return `Vec<McpContent>` (`Text` or `Image { data, mime_type }`) so vision-capable agents receive screenshots inline alongside metadata text.

#### Key `WKWebView` Implementation Details

1. **`WKWebViewConfiguration` & `WKContentWorld` Split:**
   - Replace bare `[WKWebView alloc] init]` in `browser_view.rs:1510` with `initWithFrame:configuration:`.
   - Create a dedicated isolated content world (`WKContentWorld.worldWithName:@"tempest.client"` or `defaultClientWorld`) for the picker overlay, agent-driving cursor/shield, snapshot/ref-map, and click/type/wait scripts. Page JavaScript cannot see the ref map, cannot tamper with our helpers, and cannot invoke privileged `WKScriptMessageHandler` endpoints (`tempestPicker`, `tempestAgent`).
   - Install a tiny, read-only `WKUserScript` at `WKUserScriptInjectionTimeAtDocumentStart` (`forMainFrameOnly: false`) in **`WKContentWorld.pageWorld`** solely to wrap `console.{log,info,warn,error,debug}`, `window.addEventListener('error', ...)`, `window.addEventListener('unhandledrejection', ...)`, and lightweight `fetch`/XHR status tracking. *Why `pageWorld`?* Because `WKContentWorld` gives each world its own `window.console`; wrapping `console.log` in an isolated world does not capture calls made by page scripts. This shim posts ONLY to a separate, unprivileged, rate- and size-bounded `tempestConsole` handler.
   - **Retain-cycle hygiene:** `WKUserContentController.addScriptMessageHandler:contentWorld:name:` strongly retains its handler. Register a tiny weak-referencing proxy object (or explicitly call `removeAllScriptMessageHandlersFromContentWorld:` in `Page::drop`) so closing a tab always deallocates `WKWebView` and `Delegate`.
2. **`callAsyncJavaScript` for Safe, Non-Blocking Execution:**
   - Use `callAsyncJavaScript:arguments:inFrame:inContentWorld:completionHandler:` (macOS 11+). Arguments travel as a typed `NSDictionary` (never string-interpolated into JS source), the body natively supports `await` (`MutationObserver`, `requestAnimationFrame`), and completion runs asynchronously via a `block2` closure sending to a `oneshot::Sender`—never blocking GPUI's main thread.
3. **Navigation & Dialog Delegates:**
   - Add `webView:didFinishNavigation:`, `webView:didFailNavigation:withError:`, and `webViewWebContentProcessDidTerminate:` to `Delegate` so `browser_open`/`browser_navigate`/`browser_wait --load` resolve instantaneously without waiting for the 500 ms `POLL` timer.
   - Implement `WKUIDelegate`'s `runJavaScriptAlertPanel...`, `runJavaScriptConfirmPanel...`, and `runJavaScriptTextInputPanel...`: on `AgentDriving` tabs, auto-record the dialog text into the console/events buffer and dismiss cleanly (defaulting `confirm` to `false` unless configured) so an `alert()` never stalls an agent loop; on `UserOwned`/`UserDriving` tabs, present a normal GPUI prompt sheet.
4. **Visible & Background Tabs Under GPUI `NativeView`:**
   - Because users want to watch agents work, `browser_open` prefers opening in a visible split pane beside the agent (reusing `show_page`'s placement) and instantiates `BrowserView` immediately.
   - If an agent later targets a tab the user switched behind another tab, `NativeView` hides the unpainted `WKWebView`. On macOS, an occluded `WKWebView` may defer compositing and cause `takeSnapshotWithConfiguration:` to return blank pixels or stall (the same issue observed in Claude Code Desktop). Phase 0's spike must verify hidden-tab snapshot behavior directly; if macOS cannot reliably snapshot an unpainted `WKWebView`, `browser_screenshot` should fail cleanly with `tab_not_visible` (advising `--focus` or bringing the tab forward) rather than returning a silently blank PNG.

#### Honest Gap Analysis: Where `WKWebView` Cannot Match CDP

| Capability | CDP / Chromium (Orca, T3, Claude Desktop) | Tempest 3 `WKWebView` | Practical Impact & Mitigation |
| --- | --- | --- | --- |
| **`isTrusted: true` input events** | Native browser input pipeline (`Input.dispatchMouseEvent`, `Input.dispatchKeyEvent`). | JS `.click()` / `dispatchEvent()` sets `isTrusted: false`. | Works for ~95% of app UI (React/Vue/forms/links), but **not** for user-gesture-gated APIs (clipboard write, `<input type="file">`, native `<select>` popups, `:hover` CSS pseudo-states, some anti-bot widgets). **Clicks are trusted since 24 Dec 2026** (see Phase 4); typing and key presses are still JS events. |
| **Network bodies, headers & interception** | Full `Network` / `Fetch` domain (response bodies, request mocking, offline/throttling). | No public `WKWebView` API for full HTTP bodies/interception. | Page-world `fetch`/XHR wrapper + `PerformanceResourceTiming` reports failed requests (URL, method, status, duration), covering most dev debugging. Full HAR/mocking stays in `@playwright/mcp`. |
| **Native Accessibility Tree** | `Accessibility.getFullAXTree` reads Blink's native AX tree (including closed shadow roots). | No public Obj-C API to dump WebKit's AX tree. | DOM-derived JS accessibility snapshot covers standard ARIA, forms, and open shadow DOM; misses closed shadow roots and some browser-native widgets. |
| **Cross-origin `<iframe>` piercing** | CDP OOPIF target attachment crosses origins seamlessly. | Same-Origin Policy blocks main-frame JS from inspecting cross-origin iframes. | Local dev apps rarely need cross-origin iframe driving (embedded OAuth/payment frames are handled via `browser_request_user`). |
| **Device / Viewport / Media emulation** | `Emulation.setDeviceMetricsOverride` (arbitrary DPR, touch, mobile viewport, geolocation). | Renders at the actual GPUI pane size. | Users can resize the pane; `NSAppearance` can toggle light/dark mode; full mobile emulation is out of scope. |
| **Full-page & GPU-layer screenshots** | `Page.captureScreenshot` supports full-document capture and reads compositor output reliably. | `takeSnapshotWithConfiguration:` captures viewport/rect only; WebGL / `<video>` layers can occasionally render blank. | Viewport + element/region rects work cleanly; `--full-page` (if added later) requires scroll-and-stitch with fixed-header caveats. |

---

### 3.4 Visible Agent Overlay, Animated Cursor & Input Lock

While a tab is in `AgentDriving` mode, Tempest renders a clear visual overlay so the user can watch every action the agent takes without accidentally interfering with the page.

#### Visual Design & Timing Budget

- **Accent color:** Default to **Tempest's mauve accent** (`theme::mauve()`: `#c4a7e7` in dark theme, `#8839ef` in light theme—defined in `crates/tempest-app/src/theme.rs:53`). Unlike `blue` (which blends into standard links and browser focus rings), `green` ("Working" dots), or `red` ("Needs input" / errors), mauve stands out clearly on both white and dark web pages. Configurable via `browserAutomation.overlayColor` in `config.json`.
- **Frame & GPUI control strip:**
  - A 2 px inset mauve border framing the viewport (subtle glow while an action is actively executing) + a compact **"Agent"** pill on the tab header.
  - A **GPUI status bar** directly under the browser toolbar (the same GPUI slot as `find_bar`) displaying:
    - Pulsing mauve dot + `"Claude is driving"` (or `"Claude is driving · Shared logins"` when opted into `defaultDataStore`, §3.6), plus the current action verb (`"Clicking Save…"`, `"Waiting for .toast…"`).
    - Two immediate controls: **`Take over`** (enters `UserDriving`, §3.5) and **`Stop`** (permanently revokes agent control on this tab).
- **Animated agent cursor, target highlight & click ripple:**
  - A stylized arrow cursor in the overlay color with a crisp white outline and a small pill tag (`Claude`).
  - **Cursor glide + target highlight:** Before executing `browser_click`, `browser_type`, or `browser_press` (when targeting a ref/selector/point), the cursor glides from its previous viewport position to the target's center along a cubic-bezier ease-out curve in **180 ms** (clamped to **60 ms** for hops < 24 px; **0 ms** when `prefers-reduced-motion: reduce` or `browserAutomation.overlayAnimations: false`). During the glide, a 2 px rounded outline + 10% translucent fill highlights the target element's bounding rect—running in parallel with the glide so it adds zero serial delay.
  - **Click ripple:** On `browser_click`, a **140 ms** expanding concentric ring ripple fires at the target coordinates. The synthetic click dispatches **40 ms** after arrival (total serial overhead **~220 ms** per click, **~180 ms** per type—fast enough not to noticeably slow multi-step agent loops, slow enough for the human eye to track every step); the ripple finishes fading asynchronously without holding up the tool response.
  - **Typing pulse:** On `browser_type`, the highlight outline pulses subtly for **120 ms** as the value updates (no artificial per-character slowdown).

#### Blocking Human Input Without Blocking Agent Events or `elementFromPoint`

There are two ways to block user interaction over a `WKWebView` in GPUI, with very different trade-offs:

| Mechanism | Pros | Cons |
| --- | --- | --- |
| **Option A: Full-pane GPUI `occlude()` layer over `NativeView`** (as in `examples/webview_spike.rs:139`) | Completely outside DOM; stays intact across page reloads; automatically excluded from `takeSnapshot`. | Swallows **all** mouse events, breaking trackpad/wheel scrolling unless manually forwarded; hard to keep cursor & element highlight rects synced at 120 Hz during scroll/reflow without constant JS↔Rust round-trips. |
| **Option B: In-page isolated-world (`WKContentWorld`) closed Shadow DOM overlay** | Native 120 Hz CSS/WAAPI cursor animation; highlights stay glued to DOM rects; selective event filtering lets **wheel scrolling pass through** natively. | Briefly absent between cross-document provisional navigation and `AtDocumentStart`; if implemented with a `pointer-events: auto` shield `<div>`, **`document.elementFromPoint(x, y)` hits the shield instead of the page's elements!** |

**Chosen architecture — Hybrid (Isolated-World Visual Layer + `isTrusted` Input Filter + GPUI Controls):**

1. **Visual layer is `pointer-events: none` (solves `elementFromPoint` cleanly):**
   - The closed Shadow DOM root (border glow, animated cursor, element highlight box, click ripple) is injected at `AtDocumentStart` in the isolated `WKContentWorld` (`tempest.client`) with **`pointer-events: none`** on its host and every child.
   - Because nothing in the visual layer accepts pointer hit-testing, **`document.elementFromPoint(x, y)` and `document.elementsFromPoint(x, y)` always see the real underlying page elements** (no temporary hide/show hacks needed for `browser_click --x --y` or occlusion checks).
2. **Input blocking uses capture-phase `event.isTrusted` filtering (blocks humans, passes agent events & scrolling):**
   - In the same `AtDocumentStart` isolated-world script, Tempest attaches capture-phase listeners on `window` for interactive pointer/mouse/keyboard/edit events: `pointerdown`, `pointerup`, `mousedown`, `mouseup`, `click`, `dblclick`, `auxclick`, `contextmenu`, `keydown`, `keyup`, `keypress`, `beforeinput`, `paste`, `drop`, `dragstart`, `submit`.
   - Each listener checks **`if (event.isTrusted)`** and immediately calls `event.preventDefault()` + `event.stopImmediatePropagation()`.
   - **Why this works cleanly:**
     - Real human clicks and keystrokes from macOS always have `event.isTrusted === true` → **blocked 100%** (the user cannot accidentally click a destructive button, submit a form, or type into an input the agent is filling).
     - Our agent's synthetic JS events (`browser_click`, `browser_type`, `browser_press`) have `event.isTrusted === false` → **pass straight through** without toggling listeners off or creating race windows!
     - *(Future Phase 4 note: if optional native `NSEvent` trusted clicks are ever added, the isolated-world script temporarily bypasses the `isTrusted` block only for the specific `(type, x, y)` action token during the 5 ms native dispatch window.)*
   - **Scrolling stays allowed (explicit decision):** `wheel` and scrollbar scroll events are **not** intercepted, so the user can freely scroll up and down to inspect the page while watching the agent work. Scrolling cannot mutate form data or click links, and the agent's next `browser_click`/`browser_type` calls `scrollIntoView({ block: 'center', behavior: 'instant' })` before gliding the cursor, so user scrolling never breaks agent targeting.
3. **Provisional-navigation gap & focus hygiene:**
   - While a tab is `AgentDriving`, `BrowserView::focus` refuses to give `WKWebView` keyboard first-responder focus (focus stays on the GPUI pane container, so reserved shortcuts work and stray keystrokes never reach a loading document before `AtDocumentStart` executes). During the brief window between `didStartProvisionalNavigation` and `didCommitNavigation`, an invisible GPUI `occlude()` cover spans the viewport and lifts as soon as the new document's `AtDocumentStart` shield mounts.
4. **Tamper-proof GPUI controls & clean screenshots:**
   - **Take over** and **Stop** live exclusively in GPUI chrome (never inside the page DOM), so they remain clickable even if the page freezes, crashes, or navigates, and malicious page JS can never hide or trigger them.
   - Because GPUI chrome is outside `WKWebView`, it never appears in `takeSnapshotWithConfiguration:`. For the in-page cursor/highlight shadow root, `browser_screenshot` sets `host.style.display = 'none'` for the single snapshot frame and restores it immediately in the completion callback so agent screenshots stay clean.

---

### 3.5 Logged-In Sites: Temporary "User Drives" Handoff

Isolating agent tabs from the user's normal cookies is the right default, but real front-end workflows often require inspecting an authenticated dashboard, staging app, or SaaS page. Tempest supports this via a clean **control handoff**—letting the user log in themselves, keeping credentials completely invisible to the agent, and persisting the resulting session inside that workspace's isolated agent store.

#### Tab Control State Machine

```mermaid
stateDiagram-v2
  [*] --> UserOwned: User opens tab (defaultDataStore)
  [*] --> AgentDriving: browser_open (isolated workspace store)

  AgentDriving --> UserDriving: browser_request_user OR user clicks Take over
  UserDriving --> AgentDriving: User clicks Hand back to agent
  AgentDriving --> Revoked: User clicks Stop
  UserDriving --> Revoked: User clicks Cancel / Stop

  UserOwned --> AgentDriving: Explicit user opt-in ("Allow Agent Access")
```

- **`UserOwned`:** Normal browsing tab (`WKWebsiteDataStore.defaultDataStore`). Agents have zero access.
- **`AgentDriving`:** Agent controls the tab. Overlay, colored border, animated cursor, and `isTrusted` input lock are active; **Take over** and **Stop** buttons are shown in GPUI chrome.
- **`UserDriving`:** Temporary human control. Overlay and input lock are **OFF**; user has full normal mouse/keyboard input and unrestricted navigation. An inline GPUI handoff banner below the toolbar shows the reason and **Hand back to agent** + **Cancel / Stop** buttons.
- **`Revoked`:** Agent control permanently ended for this tab; tab stays open for the user to inspect or close.

#### Agent-Requested Handoff (`browser_request_user` / `tempest browser ask-user`)

1. Agent calls `browser_request_user(tab_id, reason="Please log in to staging.myapp.com and complete 2FA, then hand back", url="https://staging.myapp.com", timeout_seconds=300)` (or `tempest browser ask-user <tab_id> "<reason>" [--url ...] [--timeout 300]`).
2. `BrowserView` transitions `AgentDriving` → `UserDriving`:
   - Lifts the overlay and input lock immediately and gives `WKWebView` keyboard focus.
   - If `url` was passed (and is a safe `http(s)` URL), navigates the tab there (showing the target URL in the banner).
   - Displays a prominent GPUI handoff banner below the toolbar:
     > **Claude needs you:** *"Please log in to staging.myapp.com and complete 2FA, then hand back"*  —  `[Hand back to agent (allows staging.myapp.com)]`  `[Cancel]`
   - Triggers Tempest's attention indicator (tab/workspace attention dot, reusing `tempest-core::attention` if the tab isn't currently focused) so the user notices right away even if they are in another tab.
3. The RPC call waits asynchronously until one of four outcomes occurs:
   - **`handed_back`:** User clicked **Hand back to agent**. Tab returns to `AgentDriving`, overlay/input lock re-engage, and the agent receives `{ outcome: "handed_back", tabId, url, title, allowedOriginsAdded }`.
   - **`cancelled`:** User clicked **Cancel** (or **Stop**). Tab transitions to `Revoked` (or back to `AgentDriving` if Cancel vs Stop are distinct—recommended: **Cancel** aborts the request and returns to `AgentDriving` on the original state or `Revoked` via **Stop**; let's make **Cancel handoff** return `{ outcome: "cancelled" }` to the agent and **Stop** revoke the tab).
   - **`timeout`:** Timeout expired (default 300 s, max 1,800 s). Returns `{ outcome: "timeout" }`; tab stays in `UserDriving` until the user hands back or closes it so we never yank focus mid-password!
   - **`tab_closed`:** User closed the tab. Returns `{ outcome: "tab_closed" }`.
4. **The agent never sees credentials:** Only the outcome, final URL (sensitive query params stripped if configured), page title, and added origin are returned.

#### Unilateral User Takeover (Without Being Asked)

At any time during `AgentDriving`, the user can click **Take over** in the GPUI bar:
- Transitions immediately to `UserDriving` (banner reads: `"You took over from Claude"` with **`Hand back to agent`** and **`Stop`**).
- Any in-flight `browser_wait` or action aborts cleanly with `user_driving`.
- When done (scrolling, logging in, dismissing a CAPTCHA or cookie banner, manually clicking a tricky control), the user clicks **Hand back to agent**; the tab returns to `AgentDriving` and the agent can continue on the updated page.

#### Strict Agent Lockout During `UserDriving` & Post-Handoff Visibility

- **Hard refusal while user drives:** Every `browser_*` read or write tool (`snapshot`, `screenshot`, `console`, `eval`, `click`, `type`, `press`, `navigate`, `wait`, `close`) targeting a `UserDriving` tab is **refused immediately** with `409 Conflict` / code **`user_driving`** (`"The user is currently driving this tab; wait until they hand control back."`).
  - *Why refuse immediately instead of queuing?* Queuing risks firing a stale `browser_screenshot` or `browser_snapshot` the split second a password/2FA screen is visible, and leaves the agent silently stalled when the user took over unilaterally.
  - **Console capture pauses during `UserDriving`:** The `pageWorld` console shim stops buffering entries while the user drives, preventing OAuth debug logs or auth responses from leaking into `browser_console`.
- **What the agent may see after handback:**
  - `browser_snapshot` and element pick continue redacting `<input type="password">`, `autocomplete="one-time-code"`, and `cc-*` fields (`[redacted]`).
  - Tempest exposes no tool to read `document.cookie`, `localStorage`, or `sessionStorage`.
  - **Honest caveat on `browser_eval`:** If `browser_eval` is enabled, arbitrary JS in that origin *can* read non-`HttpOnly` `document.cookie` and `localStorage` of the workspace's isolated store (never `HttpOnly` session cookies and never the user's `defaultDataStore`). Keeping `browser_eval` restricted to `localhost` or opt-in in Settings protects logged-in external origins.

#### URL Policy Interplay With Handoffs (Localhost Default + OAuth Redirects)

Logging in almost always leaves `localhost` (external staging domains, Google/GitHub/Okta OAuth redirects, MFA portals). The allowlist handles this cleanly across states:

1. **Before handoff (`AgentDriving`):** Strict origin policy applies (default: `localhost` / `127.0.0.1` / `[::1]` / `*.localhost` + origins already on this tab's or workspace's allowlist).
2. **During handoff (`UserDriving`):** Origin restrictions are **lifted** (only baseline safe schemes `http`/`https`/`file` via `page_may_go_to` apply). The user can bounce through `staging.myapp.com` → `accounts.google.com` → `sso.corp.example` → MFA → back to `staging.myapp.com/dashboard` with zero friction.
3. **On "Hand back to agent":**
   - **Only the final landing origin** (`scheme + host + port`, e.g., `https://staging.myapp.com`) is added to **that tab's session allowlist**—*never* intermediate OAuth/IdP origins (`accounts.google.com`, `okta.com`)!
   - The button label explicitly names the origin being granted (`Hand back to agent (allows staging.myapp.com)`), preventing accidental handback while still on an IdP or password manager screen.
   - If the user navigates back to an unapproved origin later (e.g., an expired session redirects to `accounts.google.com`), `decidePolicyForNavigationAction:` blocks the redirect during `AgentDriving` and tells the agent `origin_not_allowed` so it knows to call `browser_request_user` again rather than poking the SSO login form.

#### Per-Workspace Persistent Agent Store & "Forget Logins"

Because the user should not have to repeat 2FA on every tab reload, **per-workspace persistent isolated `WKWebsiteDataStore`** is the **recommended default**:

- On macOS 14+: `WKWebsiteDataStore.dataStoreForIdentifier:` using a deterministic UUID derived from `(workspace_id, "tempest-agent")`, cached in a `HashMap<String, Retained<AnyObject>>` on `AppView` (avoiding WebKit process fragmentation).
- On macOS < 14 (or when `--ephemeral` is passed to `browser_open`): falls back to `WKWebsiteDataStore.nonPersistentDataStore`.
- **"Forget logins for this workspace":**
  - Exposed in two places: (1) Browser toolbar More menu (`"Forget Agent Logins for Workspace…"`), and (2) Workspace context menu & Settings → Agents → Browser Data (`"Forget Logins"` per workspace, plus `"Clear All Agent Browser Data"`).
  - Invokes `WKWebsiteDataStore.removeDataOfTypes:modifiedSince:completionHandler:` for `allWebsiteDataTypes` (cookies, localStorage, IndexedDB, caches, service workers), reloads any open agent tabs to a clean logged-out state, and removes the identifier store (`removeDataStoreForIdentifier:`) automatically when a workspace is archived/deleted.

#### Optional Opt-In: Letting an Agent Tab Use the User's Main Browsing Store (`defaultDataStore`)

Some developers work behind corporate SSO/hardware-key setups where re-logging in per workspace feels heavy, and may ask to let an agent reuse their normal Tempest browser logins.

- **Key risks (must be spelled out clearly to the user):**
  1. **No per-site cookie isolation inside `defaultDataStore`:** WebKit's `defaultDataStore` is one global cookie jar across the entire app. Giving an agent tab `defaultDataStore` means *every* site you are logged into inside Tempest (GitHub, AWS, Gmail, prod admin) would automatically attach cookies if the tab navigates or redirects there.
  2. **Prompt-injection & token exfiltration blast radius:** An agent (or a prompt-injected page steering an agent) could read sensitive dashboard data, trigger authenticated state-changing actions, or—if `browser_eval` were allowed—read `localStorage` JWTs / non-`HttpOnly` cookies.
  3. **Cross-workspace interference:** Multiple workspaces sharing `defaultDataStore` overwrite each other's session state and test logins.
- **Recommendation:** **Offer it only as an explicit, off-by-default opt-in** (default stays isolated per-workspace + `browser_request_user`), gated behind three mandatory safeguards:
  1. **Explicit consent toggle:** Per-workspace (or per-repo) setting under Settings → Agents → Browser (`"Use my main Tempest browser logins"`), accompanied by a clear warning explaining that `defaultDataStore` shares *all* Tempest browser sessions.
  2. **Mandatory origin pinning:** A `defaultDataStore` agent tab **cannot** use `"any"` origin policy—it must only navigate to explicitly allowlisted origins (enforced in `decidePolicyForNavigationAction:` on every redirect), approximating per-site scoping at the navigation boundary.
  3. **Hardened execution & badge:** `browser_eval` is **forced off** on `defaultDataStore` tabs, and the GPUI overlay bar shows a distinct warning label (`"Claude is driving · Shared logins"`).

---

### 3.6 Security, Isolation, and Consent Summary

1. **Overlay as a safety barrier:** The `AgentDriving` overlay is both visual feedback and a safety mechanism—it stops accidental human clicks from hitting destructive actions in a moving UI, prevents human keystrokes from leaking into agent-controlled inputs, keeps agent activity unmistakable even in peripheral vision, and places tamper-proof **Take over** / **Stop** controls in GPUI chrome.
2. **Strict tab ownership (default-deny on user tabs):** Agents may only drive tabs opened in their workspace via `browser_open` (or a user tab explicitly opted in via **"Allow Agent Access"**). Unauthorized tabs return `403 tab_not_authorized`.
3. **Isolated cookie/storage store by default:** Per-workspace `WKWebsiteDataStore(forIdentifier:)` (macOS 14+) keeps dev/staging logins obtained via `browser_request_user` persistent for that workspace while never touching `defaultDataStore`; one-click **"Forget logins for this workspace"** wipes it cleanly.
4. **Handoff lockout:** During `UserDriving`, all agent `browser_*` calls fail immediately with `user_driving` and console capture pauses so login credentials and MFA screens are never observed.
5. **Origin & redirect enforcement:** `localhost`/loopback by default + tab landing origins explicitly handed back by the user, enforced on every navigation and redirect inside `WKNavigationDelegate::decidePolicyForNavigationAction:`. Dangerous schemes (`javascript:`, `mailto:`, custom schemes) remain unconditionally blocked by `tempest_core::browser::page_may_go_to`.
6. **Script isolation, credential redaction & prompt-injection hygiene:**
   - Picker, overlay cursor, input shield, snapshot, and action scripts run in an isolated `WKContentWorld` invisible to page JS.
   - Only a minimal, read-only `console`/error shim runs in `pageWorld`, posting to a separate, size- and rate-bounded handler (`tempestConsole`: ≤4 KB/entry, 500-entry ring buffer).
   - `browser_snapshot` and element pick always redact `<input type="password">`, `cc-*`, and `one-time-code` values, omit visually hidden elements (`display:none`, `visibility:hidden`, `aria-hidden="true"`) by default, and pass User → Agent payloads through `tempest_control::text::sanitize_message`.
   - `browser.sock` binds `0600` (current user only) and validates caller `TEMPEST_AGENT_ID` / workspace against live local agents.
7. **Config surface (`config.json`):** Extend `McpToolConfig` with `browserControl: Option<bool>` and `browserEval: Option<bool>`, plus an optional `browserAutomation` section (`originPolicy`, `allowedOrigins`, `overlayColor`, `overlayAnimations`, `sharedLoginsWorkspaces`), preserving backwards compatibility with `tempest2`.

---

### 3.7 Remote (SSH) Workspaces

Per `AI_DOCS/ssh-hosts.md`, SSH host workspaces (`ssh://<machine>/<path>`) run shells and agents on the remote machine via `herdr-core` (`machine/t7`) **without** Tempest hooks, `tempest mcp`, `tempest` CLI, or `TEMPEST_*` env vars, and labels coming back from a remote host are explicitly untrusted (`Hosted::from_terminal` ignores `SHOW`, `SESSION`, `TRANSCRIPT` from remote terminals). Port forwarding into browser panes is currently unbuilt.

- **User → Agent (works with one caveat):** Picking an element or region in a browser tab within an SSH workspace sends the text payload cleanly via `herdr-core`'s `terminal.send` over the SSH mux to `machine/t7`. Because a PNG saved locally at `~/.config/tempest/browser-captures/<uuid>.png` does not exist on the remote machine, the Send-to-Agent bar automatically omits the local screenshot path for remote targets (`tempest_term::hosted::is_remote(&address)`) with a `"Screenshot omitted on SSH host"` note. (Optional Phase 4: upload via `hc.exec`.)
- **Agent → Browser (local-only for now):** Remote agents lack `tempest mcp` and `browser.sock`, and remote hosts are untrusted with local machine resources per `AI_DOCS/ssh-hosts.md`. If remote MCP and SSH port forwarding are added later, browser RPC can be explicitly opt-in per host.

---

### 3.8 Fit With Tempest 3's Rules & Crate Layout

Checking against `CLAUDE.md`'s five architectural rules:

1. **Main thread only paints and dispatches:** `browser_server.rs` runs its Unix socket accept/read/write loop on a background thread and forwards `BrowserCommand`s into `AppView` via an async channel. `WKWebView` calls run asynchronously on macOS's main thread without blocking paint. PNG encoding, file I/O, inbox appends, and blocking `herdr-core` `terminal.send` calls run on `cx.background_executor()`.
2. **Hidden tabs stay cheap:** Picker overlay is injected on demand and removed immediately; console ring buffer is capped (500 entries × ≤4 KB); `didFinishNavigation:` avoids extra polling.
3. **Logic crates do not depend on GPUI:** Because `crates/tempest-app/Cargo.toml` depends on `tempest-core` and **not** `tempest-control`, shared wire protocol types (`BrowserRequest`, `BrowserResponse`, error codes), the tab control state machine (`ControlState`), and all pure logic (pick formatting, redaction, origin policy, console ring buffer, snapshot formatting, embedded JS scripts) live in **`tempest-core`**. Both `tempest-control` and `tempest-app` depend on `tempest-core`.
4. **Shared contracts with `tempest2`:** Existing `show_*` tools, 11 agent-control tools, CLI flags, and `config.json` files remain 100% backwards-compatible. New `browser_*` MCP tools and `tempest browser` CLI subcommands follow `tempest-control`'s JSON envelope, `--json`, exit code, and `--skill` conventions.
5. **No GPL dependencies:** Uses existing MIT `objc2` + `block2` and macOS system frameworks (`WebKit`, `AppKit`/`ImageIO`).

#### Proposed Code Layout

| Crate / File | Responsibility | GPUI? |
| --- | --- | --- |
| `crates/tempest-core/src/browser/` (split from `browser.rs`) | Existing rules + `pick.rs` (payload types, truncation, password redaction, markdown formatter, capture GC), `control.rs` (`ControlState` state machine: `UserOwned`/`AgentDriving`/`UserDriving`/`Revoked`, handoff origin promotion), `policy.rs` (origin/scheme/redirect allowlist), `console.rs` (bounded ring buffer), `snapshot.rs` (tree formatting), `protocol.rs` (JSON-RPC wire types & `browser.sock` path helper), `scripts.rs` (embedded JS templates for picker, agent overlay/cursor/`isTrusted` shield, console shim, snapshot, actions). | No |
| `crates/tempest-core/src/config/app_config.rs`, `paths.rs` | `McpToolConfig::{browser_control, browser_eval}`, `BrowserAutomationConfig` (including `overlayColor`, `overlayAnimations`, `originPolicy`, `allowedOrigins`, opt-in shared-logins list), `Paths::browser_socket()`, `Paths::browser_captures_dir()`. | No |
| `crates/tempest-core/src/commands.rs` | `browser.pick-element` (`cmd+shift+e`), `browser.take-over`, `browser.hand-back`, `browser.stop-agent`, `browser.forget-agent-logins`. | No |
| `crates/tempest-control/src/browser.rs` | `BrowserClient` connecting to `browser.sock` with timeouts, disconnect cancellation, and clean `app_not_running` / `tab_not_authorized` / `user_driving` errors. | No |
| `crates/tempest-control/src/{mcp,cli,args,format,manual}.rs` | `browser_*` MCP tools (including `browser_request_user` and MCP `image` content block support) + matching `tempest browser <subcommand>` CLI commands + `--skill` docs. | No |
| `crates/tempest-app/src/browser_view.rs` | Upgrade `native::Page` (`WKWebViewConfiguration`, `WKContentWorld`, `WKWebsiteDataStore`, `WKScriptMessageHandler`, `callAsyncJavaScript`, `takeSnapshotWithConfiguration`, `didFinishNavigation`, JS dialog delegates). Add Pick Mode toggle, Send-to-Agent bar, `AgentDriving` GPUI bar (**Take over** / **Stop** + provisional-nav shield), and `UserDriving` handoff banner (**Hand back to agent** / **Cancel**). | Yes |
| `crates/tempest-app/src/app_view/browser.rs` | Tab registry & `ControlState` management, cached per-workspace `WKWebsiteDataStore` map + Forget Logins action, `BrowserCommand` dispatcher, background `terminal.send` delivery for picked elements/regions. | Yes |
| `crates/tempest-app/src/browser_server.rs` | Background Unix socket server (`browser.sock`, `0600`) bridging `tempest-control` requests to `AppView`. | Yes (thin channel bridge) |

---

## 4. Phased Implementation Plan, Risks & Testing

### Phase 0: WebKit Bridge Spike & Foundation (**Size: S**)

- **Deliverables:**
  - Migrate `native::Page::new` to `WKWebViewConfiguration` with `WKUserContentController`, isolated `WKContentWorld`, `WKScriptMessageHandler` (with leak-free teardown), `callAsyncJavaScript` returning `Result<Value, String>`, `takeSnapshotWithConfiguration:` returning PNG bytes (encoded off-main-thread), `didFinishNavigation:`, and `WKWebsiteDataStore` selection (`dataStoreForIdentifier:` + `nonPersistentDataStore`).
- **Primary Risks:**
  - `objc2` + `block2` lifetime/retain bugs in `WKScriptMessageHandler` and async completion blocks (crash on tab close mid-eval). *Mitigation:* Weak/guarded reply channels + explicit handler teardown in `Page::drop` + rapid open/eval/close stress check.
  - `takeSnapshotWithConfiguration:` behavior on hidden/background GPUI `NativeView` tabs and Retina scale factors. *Mitigation:* Verify both visible and hidden tabs in `examples/webview_spike.rs`.
- **Testing:**
  - Extend `crates/tempest-app/examples/webview_spike.rs` to verify isolated `WKContentWorld`, async JS return values, PNG snapshot capture, `WKWebsiteDataStore` isolation, and clean deallocation.
  - Smoke run against a local `127.0.0.1` fixture with scratch `TEMPEST_CONFIG_DIR`, `TEMPEST_NO_DAEMON=1`, `TEMPEST_NO_ACTIVATE=1`, `TEMPEST_SMOKE_FRONT=1`, `TEMPEST_OPEN_URL`.

### Phase 1: User → Agent Element & Region Pick (**Size: M**) — *Smallest Useful First Step*

- **Deliverables:**
  - `tempest-core::browser::{pick, scripts}` (overlay JS, payload truncation/redaction, markdown formatting, capture file retention GC).
  - Toolbar **Pick** toggle + `⌘⇧E` reserved keybinding + `Escape` cancel.
  - Unified click (element) + drag (region) Shadow DOM overlay with `↑`/`↓` DOM walk and cropped screenshot capture.
  - Inline **Send-to-Agent** bar below the browser toolbar (note input, smart target agent dropdown, Screenshot toggle, Copy, Send).
  - Background `herdr-core` `terminal.send` delivery + `sanitize_message` + inbox append + SSH remote screenshot omission.
- **Primary Risks:**
  - Page CSS/pointer-event edge cases (iframes, fixed overlays, shadow DOM, drag-vs-click threshold). *Mitigation:* Test on real React/Tailwind/local docs pages; keep `↑`/`↓` parent-child walk.
  - Terminal TUI truncation if payload is too long. *Mitigation:* Hard 2 KB cap inline + overflow `<uuid>.json` file path.
- **Testing:**
  - `tempest-core` unit tests: HTML truncation, password/CC redaction, curated styles, escape-sequence stripping (`\x1b[201~`), capture retention GC.
  - GPUI harness tests in `crates/tempest-app/src/app_view/browser.rs` (`app_on_repo`): inject synthetic `PageEvent::ElementPicked` and `PageEvent::RegionPicked`, verify Send-to-Agent bar opens, note submits, target agent defaults properly, and `blocked` refusal displays notice without clearing the draft.
  - Smoke run against a local `127.0.0.1` HTML page using `TEMPEST_OPEN_URL` + `TEMPEST_BROWSER_SCRIPT` + `TEMPEST_SMOKE_FRONT=1` to inspect the bar and capture output.

### Phase 2: Agent → Browser Core Loop, Visible Overlay & User Handoff (**Size: L**)

*The visible overlay, input lock, and Take over / Hand back controls ship together with the very first agent-driving tools so an agent never drives an unprotected tab.*

- **Deliverables:**
  - `tempest-core::browser::{protocol, control, policy, console, snapshot}`.
  - `tempest-app/src/browser_server.rs` (`browser.sock`, `0600`, short-path fallback).
  - Per-workspace persistent isolated `WKWebsiteDataStore` + **"Forget logins for this workspace"** action (and automatic cleanup on workspace archive).
  - **Visible `AgentDriving` overlay & safety shield:** Mauve inset border (configurable), isolated-world `pointer-events: none` Shadow DOM host (including cursor element ready for Phase 3 motion), `event.isTrusted` capture-phase click/key blocker (leaving wheel scrolling active), provisional-navigation GPUI shield, and GPUI chrome bar with **`Take over`** and **`Stop`** controls.
  - **Temporary `UserDriving` handoff:** `browser_request_user` (`tempest browser ask-user`) + unilateral **Take over** / **Hand back to agent** flow, inline handoff banner, `user_driving` lockout for all `browser_*` calls, console-capture pause during `UserDriving`, unrestricted user navigation with landing-origin allowlist promotion on handback.
  - Hardened `pageWorld` console/error shim + rate-limited `tempestConsole` handler.
  - MCP tools (with MCP `image` content blocks in `mcp.rs`) & matching `tempest browser` CLI commands: `browser_tabs`, `browser_open`, `browser_navigate`, `browser_snapshot`, `browser_screenshot` (hiding in-page overlay for the snapshot frame), `browser_console`, `browser_request_user`, `browser_close`.
  - Settings toggles for `mcpTools.browserControl`, origin policy, overlay color/animations, and (if approved) explicit opt-in for shared `defaultDataStore` with origin pinning.
- **Primary Risks:**
  - `isTrusted` capture blocker interfering with legitimate scroll or accessibility quirks, or leaking input during cross-origin navigation transitions. *Mitigation:* Verify scroll passthrough and provisional-navigation GPUI cover against a local multi-page fixture.
  - Console shim breaking sites that freeze `console` or stringify cyclic objects. *Mitigation:* Wrap defensively in `try/catch`, safe depth/size-bounded serializer.
  - Stale `browser.sock` after app crash. *Mitigation:* Probe `connect` before unlinking; if refused, unlink and rebind cleanly.
- **Testing:**
  - `tempest-core` unit tests: `ControlState` state machine (`AgentDriving` ↔ `UserDriving` ↔ `Revoked`), handoff landing-origin promotion (ensuring intermediate OAuth origins are *not* added), origin/redirect allowlist, console ring buffer bounds, snapshot formatting.
  - `tempest-control` tests against an in-process mock Unix socket verifying MCP tool schemas (including `browser_request_user`), base64 image blocks, CLI flags, `--json` output, `app_not_running`, and `user_driving` error handling.
  - GPUI harness tests in `app_view/browser.rs` dispatching `BrowserCommand`s into `AppView`: verifying beside-pane placement, **Take over** transitioning to `UserDriving` and refusing subsequent agent calls with `user_driving`, **Hand back** resuming `AgentDriving` and resolving `browser_request_user`, and **Stop** revoking control permanently.
  - End-to-end smoke test: start release `tempest-app` with scratch `TEMPEST_CONFIG_DIR`, `TEMPEST_HC_SESSION=tempest3-smoke`, `TEMPEST_DOWNLOADS_DIR` in scratch, `TEMPEST_NO_ACTIVATE=1`, `TEMPEST_SMOKE_FRONT=1`; serve a local `127.0.0.1` fixture; verify `tempest browser open/snapshot/screenshot/console/close --json`, confirm `document.elementFromPoint` hits real DOM elements under the active overlay, confirm wheel scrolling moves `window.scrollY`, and confirm the saved PNG excludes the in-page cursor/border. Stop scratch core with `HC_SESSION=tempest3-smoke hc server stop` and kill only the app PID.

### Phase 3: Agent Interaction (`click`/`type`/`press`/`wait`) & Animated Cursor (**Size: M**)

- **Deliverables:**
  - `browser_click`, `browser_type`, `browser_press`, `browser_wait` (`selector`, `text`, `load`, `network-idle`), and opt-in `browser_eval`.
  - **Animated cursor glide (180 ms), target highlight box, click ripple (140 ms), and typing pulse** driven inside the isolated-world overlay before/during each action (respecting `prefers-reduced-motion` and `overlayAnimations: false`).
  - `WKUIDelegate` JS dialog (`alert`/`confirm`/`prompt`) auto-handling on `AgentDriving` tabs (normal prompt sheets on `UserOwned`/`UserDriving`).
  - Clean stale-ref detection (`ref e12 is no longer in the DOM; run browser_snapshot again`).
  - Explicit toolbar action **"Allow Agent Access"** for opting a user-opened tab into workspace agent control (with cookie-store warning).
- **Primary Risks:**
  - Controlled-input frameworks (React 18/19, Vue, Svelte) ignoring direct `.value = ...` assignments. *Mitigation:* Use prototype descriptor setter + `InputEvent`/`Event` dispatch and test against a real controlled-input fixture.
  - `browser_wait` or cursor animations hanging on destroyed tabs, navigations, or mid-action Take over. *Mitigation:* Bound waits with hard timeout (default 10 s, max 60 s), cancel animations/waits immediately on navigation, tab close, Take over, Stop, or socket disconnect.
- **Testing:**
  - Local `127.0.0.1` interactive test app (controlled form inputs, async state update after 300 ms, dynamic button that logs a console error, `window.confirm` trigger) driven end-to-end via `tempest browser` CLI in a scratch smoke test—verifying synthetic clicks pass the `isTrusted` shield while simulated real clicks are blocked, and taking a smoke screenshot mid-highlight.
  - Headless tests for ref staleness, wait cancellation on Take over, and opt-in grant lifecycle.

### Phase 4: Follow-Ups & Polish (**Size: S–M, Optional**)

- Multi-pin batch annotations (drop multiple numbered pins with comments on a page before sending once, Codex/Orca style).
- Best-effort React/Vue/Svelte component & dev-server source-location hints.
- **Done 24 Dec 2026: trusted clicks.** `browser_click` hands `mouseMoved:`, `mouseDown:` and `mouseUp:` to the `WKWebView` (`Page::click_at`), on screen or parked. `click` in `agent_overlay.js` picks the point and lets the events through the shield; `finishClick` waits for them, and falls back to the JS click only if none arrived. Learned on the way:
  - The shield must not block `submit`: the browser fires it trusted for a synthetic click too, so forms could not be submitted.
  - Focusing a field makes the page first responder, which takes the keyboard from the terminal. `_setShouldSuppressFirstResponderChanges:` (private) prevents it while an agent drives. WebKit then fires `focusin`/`focusout` but not `focus`/`blur`, so the overlay fires those.
  - A page that reads the clipboard opens WebKit's Paste menu and stands still until it is closed, seen or not. It is cancelled one turn after it opens; cancelling it at once does nothing.
  - Not clicked natively: `<select>`, date, colour and file inputs, frames, covered elements, and pages zoomed by pinching.
- Optional remote SSH screenshot upload via `hc.exec` and integration with future SSH port forwarding.

---

## 5. Decisions (1 Dec 2026)

Settled in review with the user. Earlier sections describe alternatives; where they disagree, this section wins.

- **Watching:** agent tabs are visible, in a pane beside the agent, never headless. The coloured agent overlay with animated cursor, input lock and Take over / Stop is in (§3.4).
- **Logins:** each workspace has its own persistent, isolated `WKWebsiteDataStore`; `browser_request_user` and Take over / Hand back cover logging in (§3.5).
- **Phase 1 Send bar:** `Enter` sends the pick and note to the chosen agent at once (through `terminal.send`, which never cuts into what the user is typing); `⇧Enter` pastes them into the agent's prompt without submitting.
- **Phase 1 scope:** one element or region per send. The payload is shaped so several numbered annotations can be added later without changing its format.
- **`browser.sock`:** accepted as a deliberate, narrow exception to PLAN.md Phase 4's "no socket in the app": browser RPC only, `0600`, never a general control channel. PLAN.md records the exception.
- **Shared logins (`defaultDataStore`):** not offered. Agent tabs are always isolated. Revisit only if the handoff proves tedious in use.
- **`browser_eval`:** allowed on localhost/loopback origins of isolated agent tabs by default; anything else needs a Settings switch.
- **No bundled Chromium:** WebKit is Tempest's built-in feedback loop; full CDP, network mocking and cross-browser E2E stay with external `@playwright/mcp`.
- **Screenshots of tabs that are not on screen:** must work. Failing, or bringing the tab forward, are both unacceptable. A spike (`crates/tempest-app/examples/`) settles the approach before Phase 2. Candidates, to be combined: keep an agent-driven tab's `WKWebView` unhidden and painting behind GPUI's content while its tab is not selected; disable WebKit's window-occlusion detection (`_windowOcclusionDetectionEnabled`, SPI) for agent tabs so a minimised, covered or other-Space window still paints; fall back to `createPDF` rasterised to PNG. An explicit error is returned only if all of these fail, never a blank image. **Settled by the spike** (`docs/phase0-spikes.md`, "Snapshots of web views that are not on screen"; `examples/webview_snapshot_spike.rs`): a snapshot is never blank or stale, but a hidden page is paused. Phase 2 follows that section's recommendation: the occlusion SPI off on agent tabs, painting behind GPUI's content while the window is on screen, an off-screen host window when it is minimised or the app is hidden, `createPDF` as the last fallback, and `page_paused: true` rather than failure if the page cannot be made live.
- **macOS 13:** `dataStoreForIdentifier:` needs macOS 14. On macOS 13, agent tabs use a non-persistent store (logins last until Tempest quits).

### Phase 1 as built (1 Dec 2026)

Where the implementation differs from §3.2 and §4:

- **⇧Enter.** herdr-core's `terminal.send` always presses Enter; it has no "don't submit" option. So ⇧Enter goes through a new `tempest_control::service::Control::paste`. It attaches to the agent's terminal, reads from the repaint whether the program has bracketed paste on (the repaint resets every mode, then sets the live ones again), and writes the cleaned text as one bracketed paste, so its newlines stay in the draft. It is refused at a permission prompt, and for a program without bracketed paste, where the newlines would submit it. It is not recorded in the inbox: nothing has been sent yet. Enter is `Control::send` itself, with no header: `terminal.send`, `sanitize_message`, inbox.
- **Crates.** `tempest-app` now depends on `tempest-control` so that it delivers through exactly the code `send_agent_message` uses, rather than copying it into `tempest-core`. Pick types, formatting, redaction, truncation, retention and the default-agent rule are in `tempest_core::browser::pick`. The picker script is `tempest-core/src/browser/picker.js`.
- **Events.** One `PageEvent::Picked(PickMessage)` (element, region or cancel), not separate `ElementPicked` / `RegionPicked`.
- **Content world.** `WKContentWorld.worldWithName:"tempest.client"`, with the `tempestPicker` handler registered only in it. The picker is evaluated on demand (`evaluateJavaScript:inFrame:inContentWorld:`, main frame only). There is no document-start user script yet; Phase 2 adds one. A navigation ends picking.
- **Shortcut.** ⌘⇧E is a `BrowserPane` binding beside the pane's other keys (`browser_view::key_bindings`), reserved on the `NativeView`, not an entry in `commands.rs`.
- **Payload.** `[Browser pick from <url> (viewport W×H), N annotation(s)]`, an optional `Page title:` line, then one block per annotation starting `#1 Element: <selector>` or `#1 Region: x= y= w= h=`, each with its own `Note:`. The page's part is capped at 2 KB (the user's note is not counted). When something was cut, the last line names `<uuid>.json` in `browser-captures/`.
- **Screenshot.** `takeSnapshotWithConfiguration:` gives an NSImage; its TIFF bytes are converted to PNG with the `image` crate on a background thread. CSS pixels are scaled by the pane's zoom.
- **Left out of Phase 1:** console errors and component hints in the payload (these need the Phase 2 console shim), the "Launch Default Agent" action (Copy is offered when no agent is running), a separate Retry button (Send again is the retry, and the note is kept), and picking inside iframes.

### Phases 2 & 3 as built (3 Dec 2026)

Implemented the full Agent → Browser driving loop (Phases 2 and 3) across `tempest-core`, `tempest-control`, `tempest-cli`, and `tempest-app`:

- **Transport & caller authentication:** `Tempest.app` binds `$TEMPEST_CONFIG_DIR/browser.sock` (`0600`, falling back to `/tmp/tempest-b-<uid>/<fnv1a64>.sock` under a `0700` user-owned directory when the path exceeds 96 bytes) on a background thread with advisory file locking, socket-type/UID/inode verification, and an absolute request read deadline. Callers are authenticated via kernel-verified `LOCAL_PEERPID` process ancestry against `herdr-core` terminal PIDs and/or in-memory per-terminal capability tokens (`TEMPEST_BROWSER_TOKEN`) minted when `AppView` launches local terminals (external non-terminal CLI scripts require an explicit `TEMPEST_BROWSER_CLI_TOKEN`). Self-asserted caller fields are never trusted, and `mcpTools.browserControl = false` disables all browser RPCs unconditionally.
- **Content-world, input lock & handler separation:** Privileged scripts (`PAGE_BRIDGE_SCRIPT`, `AGENT_OVERLAY_SCRIPT`) and `tempestPicker` stay strictly inside `WKContentWorld.worldWithName("tempest.client")`. The minimal `console_shim.js` runs in `WKContentWorld.pageWorld` and posts only to a separate, dedicated Objective-C `TempestConsoleDelegate` (`tempestConsole`) that enforces pause, per-second rate limiting, and bounded channel backpressure before copying `NSString` bytes. During `AgentDriving`, `TempestWebView` gates trusted AppKit mouse/keyboard events natively across every frame (including cross-origin and dynamic iframes) while leaving `scrollWheel:` and GPUI takeover chrome untouched, backed by the isolated-world `isTrusted` listener.
- **Origin enforcement, isolation & restart safety:** Both `decidePolicyForNavigationAction:` and `decidePolicyForNavigationResponse:` enforce the origin gate during `AgentDriving`. `browser_eval` requires a settled, committed document and verifies `window.location.origin` inside the execution context. Persistent agent tabs record `browserIsolated: true` in `session-state.json` and restore into their worktree's isolated `WKWebsiteDataStore` with agent control revoked (never `defaultDataStore`); ephemeral agent tabs are omitted from session persistence. `browser_tabs` omits `UserOwned` tabs and redacts `url`/`title` while a tab is in `UserDriving` or `Revoked`.
- **Untrusted page content:** All page titles, DOM snapshots (with monotonic tab-lifetime element refs and multi-token `autocomplete` payment/MFA/password redaction across inputs, textareas, selects, and contenteditable), console entries, failed requests, `browser_eval` outputs, and page-derived errors are sanitized of ANSI/control escapes (Unicode-boundary safe) and wrapped in `<<<UNTRUSTED_PAGE_CONTENT:...>>>` / `<<<UNTRUSTED_PAGE_ERROR:...>>>` markers (neutralizing embedded delimiters) with `untrustedPageContent: true` metadata.
- **Tools & CLI:** Shipped all 13 MCP tools (`browser_tabs`, `browser_open`, `browser_navigate`, `browser_snapshot`, `browser_screenshot` with inline MCP `image` + `text` blocks writing only under `browser-captures/`, `browser_console`, `browser_click`, `browser_type`, `browser_press`, `browser_wait`, `browser_request_user`, `browser_eval`, `browser_close`) and matching `tempest browser <subcommand>` CLI commands (plus `fill` alias for `type --clear`, and client-side `--save` export using `O_CREAT | O_EXCL` so the GUI app never writes outside its private capture dir), gated by `mcpTools.browserControl` and `mcpTools.browserEval`.
- **Departures / notes from the proposal:**
  - **No `Allow Agent Access` on `UserOwned` (`defaultDataStore`) tabs:** Per §5 ("Shared logins (`defaultDataStore`): not offered. Agent tabs are always isolated"), user-owned tabs remain permanently inaccessible to agents (`tab_not_authorized`). External authenticated sites are accessed solely via isolated per-worktree agent tabs + `browser_request_user` / Take over → Hand back.
  - **Cancel handoff safety:** Clicking **Cancel** during `browser_request_user` returns to `AgentDriving` only if the tab is still on an approved origin; if the user navigated onto an external/IdP origin and cancelled, the tab transitions to `Revoked` so the agent cannot inspect the unapproved page.
  - **`NSData::bytes` Objective-C typing:** `TIFFRepresentation` returns `OS_dispatch_data` whose `bytes` selector has ObjC return encoding `^v` (`*const c_void`), not `*` (`*const u8`); `snapshot_tiff` and `create_pdf_tiff` read `*const c_void` and cast to `*const u8`.
  - **SSH hosts:** `browser_*` MCP tools and `tempest browser` CLI commands return `unsupported_on_host` (`ExitCode::Unsupported`) on SSH host agents.
  - **Left for Phase 4:** multi-pin batch annotations, React/Vue component fiber hints, AppKit `NSEvent` `isTrusted: true` synthesis, and SSH host browser forwarding.

## 6. References

- **Tempest 3 codebase:**
  - `crates/tempest-app/src/browser_view.rs` (`BrowserView`, `native::Page`, `Delegate`, `PageEvent`, `key_bindings`)
  - `crates/tempest-app/src/app_view/browser.rs` (`sync_browsers`, `show_page`, harness tests)
  - `crates/tempest-app/src/app_view/agents.rs` (`apply_hosted_event`, `labels::SHOW`)
  - `crates/tempest-app/src/theme.rs` (`theme::mauve` and theme palette)
  - `crates/tempest-app/examples/webview_spike.rs` (`NativeView` + GPUI `occlude()` overlay compositing)
  - `crates/tempest-core/src/browser.rs`, `crates/tempest-core/src/config/{app_config,paths}.rs`
  - `crates/tempest-control/src/{mcp,cli,service,text,inbox}.rs`
  - `PLAN.md`, `docs/phase0-spikes.md`, `AI_DOCS/terminals-and-agents.md`, `AI_DOCS/ssh-hosts.md`, `AI_DOCS/testing-and-smoke-runs.md`
- **Competitors & Protocols:**
  - Orca (`stablyai/orca`, MIT) & docs (`https://orca.dev/docs` — Design Mode element grab `⌘C` / annotate `⌘⇧C`, `orca` browser CLI over Electron `WebContentsView` + CDP)
  - T3 Code (`https://github.com/pingdotgg/t3code`, MIT — built-in preview browser, element picker & region annotations as context chips, `preview_*` tools)
  - OpenAI Codex (`https://learn.chatgpt.com/docs/whats-new.md` — browser annotate mode and Browser Annotation API)
  - Claude Code Desktop (`https://code.claude.com/docs/en/desktop` — built-in Preview MCP `preview_*` tools, `.claude/launch.json`, and orange agent overlay/cursor)
  - Playwright MCP (`@playwright/mcp` — `browser_snapshot` accessibility refs `e1`/`e2`, `browser_click`, `browser_console_messages`)
- **Apple WebKit APIs (macOS):**
  - `WKContentWorld` (`pageWorld`, `defaultClientWorld`, `worldWithName:`) & `WKScriptMessageHandler`
  - `WKWebView.callAsyncJavaScript:arguments:inFrame:inContentWorld:completionHandler:`
  - `WKWebView.takeSnapshotWithConfiguration:completionHandler:`
  - `WKWebsiteDataStore` (`defaultDataStore`, `nonPersistentDataStore`, `dataStoreForIdentifier:` macOS 14+, `removeDataOfTypes:modifiedSince:completionHandler:`)

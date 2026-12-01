# Proposal: The Browser as a Feedback Loop in Tempest 3

**Status:** Design proposal (2026-12-01)
**Scope:** Research and architecture for bidirectional browser ↔ agent workflows in Tempest 3 (Rust + GPUI + `WKWebView`)

---

## Executive Summary

Tempest 3 already has a fast, native browser pane (`WKWebView` composited via GPUI's `NativeView`) and one-way agent → browser artifact display (`show_webpage`, `show_markdown`, `show_mermaid_diagram`). What is missing is the feedback loop that four of five competitors now ship:

1. **User → Agent:** Point at an element or drag a region on a live page and send its markup, computed styles, and cropped screenshot directly to a coding agent tab.
2. **Agent → Browser:** Let an agent open/navigate a tab, inspect its rendered structure, click/type, take screenshots, read console errors, and wait for state changes to verify its own front-end edits.

**Recommendation:**

- **Build natively on `WKWebView`** rather than bundling Chromium or a headless browser sidecar. `WKWebView` cannot speak Chrome DevTools Protocol (CDP) or WebDriver BiDi, so Tempest should adopt the ergonomics of Playwright MCP / Claude Preview / Orca (compact accessibility-like snapshots with short element refs `e1`, `e2`, ...) implemented over public macOS WebKit APIs (`WKContentWorld`, `WKUserScript`, `WKScriptMessageHandler`, `callAsyncJavaScript`, `takeSnapshotWithConfiguration`, and `WKWebsiteDataStore`), while documenting the specific CDP gaps honestly.
- **Ship User → Agent element & region pick first (Phase 1).** It delivers the biggest daily UX win ("pointing at a bug instead of describing it"), requires **no new IPC socket**, builds directly on `herdr-core`'s existing `terminal.send` draft-safe delivery, and carries minimal security surface.
- **Add a narrow, local-only Unix socket (`$TEMPEST_CONFIG_DIR/browser.sock`, `0600`) for Agent → Browser (Phase 2).** Terminal control stays exclusively on `herdr-core` (PLAN.md Phase 4), while browser automation talks to `Tempest.app` only because `WKWebView` lives inside the UI process.
- **Isolate agent browser sessions by default.** Agent-opened tabs use a separate `WKWebsiteDataStore` (never touching the user's logged-in cookies in `defaultDataStore`), default to `localhost` / loopback origins, display an unmistakable "Agent" indicator with a one-click **Stop** button, and isolate automation scripts in a non-page `WKContentWorld`.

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
| **Claude Code Desktop** | Built-in **Claude Preview MCP** (`mcp__Claude_Preview__*`) driving a headless browser + dev-server lifecycle via `.claude/launch.json`. | Partial: visual/screenshot annotation rather than full DOM element grab. | ~14 MCP tools: `preview_start`, `preview_stop`, `preview_list`, `preview_logs`, `preview_navigate`, `preview_screenshot`, `preview_snapshot` (A11y tree), `preview_inspect` (selector attributes/box), `preview_click`, `preview_fill`, `preview_eval`, `preview_console_logs`, `preview_network`, `preview_resize`. *(Notable real-world pitfall: screenshots time out in some versions when the preview pane is backgrounded.)* |
| **Playwright MCP** (`@playwright/mcp`, benchmark) | Playwright over Chromium/Firefox/WebKit. | N/A (agent-only). | Industry-standard LLM tool design: `browser_snapshot` returns a compact accessibility tree with short refs (`e1`, `e2`, ...) so `browser_click`/`browser_type` avoid brittle CSS selectors and pixel guessing; `browser_console_messages` exposes page logs/errors. |

**Key takeaway across all four competitors:** Every successful agent-driving design converges on **accessibility-style structural snapshots with short element refs** (`e1`, `e2`, ...) paired with **screenshots on demand** and **console/error capture**—not raw full-DOM HTML dumps and not pixel-only clicking. On the human side, **unified element click + region drag + short inline comment** is the winning UX.

### 2.2 Can Tempest 3 Reuse CDP, Playwright MCP, or WebDriver BiDi on `WKWebView`?

**No—not on the embedded `WKWebView`.**

- **Chrome DevTools Protocol (CDP):** Chromium-only. Orca, T3 Code, and Claude Desktop get CDP because they run on Electron (Chromium). Tempest 3 deliberately chose native `WKWebView` over GPUI's `NativeView` (`docs/phase0-spikes.md`) to avoid shipping a 150–300 MB Chromium binary and keep idle memory and latency low.
- **WebDriver BiDi / `safaridriver`:** Apple does not expose WebDriver BiDi natively on embedded `WKWebView` instances on macOS. `safaridriver` automates Safari, not arbitrary in-process `WKWebView` panes inside third-party apps, and macOS security boundaries block external drivers from attaching to embedded views. Setting `webView.isInspectable = true` (macOS 13.3+) allows a human to attach Safari's Web Inspector GUI, not programmatic CDP/BiDi driving.
- **Playwright MCP:** Playwright drives its own bundled browser binaries (including its own patched WebKit build), not an existing `WKWebView` inside `Tempest.app`. Running a separate headless browser would break the core advantage of Tempest's pane: watching the agent work in the same tab where you can immediately pick an element and steer it.

**Design consequence:** Tempest 3 should implement the **Playwright MCP / Claude Preview / Orca contract and ref-snapshot model** directly over `WKWebView`'s public macOS APIs. External `@playwright/mcp` remains a clean complement for users who specifically need cross-browser CI parity, full CDP network interception/mocking, or mobile device emulation.

---

## 3. Proposed Design for Tempest 3

### 3.1 Architecture & Transport Overview

```mermaid
flowchart LR
  subgraph app["Tempest.app (UI process)"]
    bv["BrowserView + native::Page<br/>(WKWebView via NativeView)"]
    iw["Isolated WKContentWorld<br/>(picker, snapshot, actions)"]
    pw["Page WKContentWorld<br/>(minimal console shim)"]
    av["AppView<br/>(tab registry, grants, Send bar)"]
    bs["browser_server<br/>(background thread, browser.sock)"]
    bv --> iw
    bv --> pw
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
2. Agent tools (`browser_snapshot`, `browser_screenshot`, `browser_click`, `browser_wait`, `browser_console`) require **correlated request/response RPC** with structured payloads and binary PNG screenshots.
3. Tunneling request/response RPC through `herdr-core` terminal labels would broadcast large blobs to all subscribers, pollute persisted terminal metadata, lack concurrency/cancellation, and introduce polling latency.

Therefore, `Tempest.app` binds a **narrow, browser-only Unix domain socket** while running:

- **Path:** `$TEMPEST_CONFIG_DIR/browser.sock` (`0600` permissions, unlinked on clean shutdown and replaced on startup after stale-socket check). Because macOS limits `sockaddr_un.sun_path` to **104 bytes**, if `$TEMPEST_CONFIG_DIR/browser.sock` exceeds 96 bytes (common in scratch test dirs), hash the canonical config dir into `/tmp/tempest-browser-<fnv1a8>.sock` (same pattern as `tempest_hc::session_for` in `crates/tempest-hc/src/lib.rs`).
- **Protocol:** Newline-delimited JSON-RPC 2.0 (matching `tempest-hc` and `tempest-lsp`), with request cancellation on client disconnect so an aborted `browser_wait` cleans up immediately.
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
5. **Cropped Screenshot Capture:** Upon click/drag completion, the overlay immediately removes itself (so the highlight box never pollutes the screenshot!), posts the capture JSON + CSS viewport rect to `BrowserView` via `PageEvent::ElementPicked` / `PageEvent::RegionPicked`, and `BrowserView` calls `takeSnapshotWithConfiguration:` with the rect (padded by e.g. 16 px for element picks, exact rect for region picks). The PNG is encoded and written off the main thread to `$TEMPEST_CONFIG_DIR/browser-captures/<uuid>.png` (bounded retention: keep the most recent 50 files / 24 hours).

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
  5. **Fallback (`TEMPEST_NO_DAEMON=1`):** Without `herdr-core`, copy the payload to clipboard (or optionally bracketed-paste without pressing Enter if the terminal is idle) and show a clear notice.

---

### 3.3 Agent → Browser: MCP Tools, Matching CLI & `WKWebView` Mapping

All existing `show_webpage`, `show_markdown`, and `show_mermaid_diagram` tools remain **unchanged** (they stay lightweight, one-way artifact displays with system-browser fallback). Interactive browser driving adds a cohesive `browser_*` MCP tool set (gated by `mcpTools.browserControl`) with 1:1 `tempest browser <subcommand>` CLI equivalents.

#### Tool & CLI Contract Mapped to `WKWebView`

| MCP Tool | Matching `tempest` CLI | Read-Only? | `WKWebView` Mechanism |
| --- | --- | --- | --- |
| `browser_tabs` | `tempest browser list [--workspace <ws>] [--all]` | Yes | Reads `AppView::trees` + `BrowserView` state (`tab_id`, workspace, URL, title, `loading`, `agent_controlled`, `visible`). |
| `browser_open` | `tempest browser open <url> [--workspace <ws>] [--focus] [--ephemeral]` | No | Creates a `PaneTabKind::Browser` tab in a pane **beside** the caller's agent (never covering the agent, reusing `show_page`'s placement), configured with an isolated `WKWebsiteDataStore`. Loads via `loadRequest:` and awaits `didFinishNavigation:` (or timeout). Returns `tab_id`, `url`, `title`. |
| `browser_navigate` | `tempest browser navigate <tab_id> <url\|back\|forward\|reload>` | No | Validates origin policy, calls `loadRequest:` / `goBack` / `goForward` / `reload`, awaits `didFinishNavigation:` (or `didFailProvisionalNavigation:` / `didFailNavigation:`). |
| `browser_snapshot` | `tempest browser snapshot <tab_id> [--selector <css>] [--max-depth <n>] [--interactive-only]` | Yes | Runs snapshot script via `callAsyncJavaScript` in isolated `WKContentWorld`. Walks visible DOM, assigns short refs (`e1`, `e2`, ...) stored in an isolated-world `Map<string, WeakRef<Element>>`, computes implicit/explicit ARIA role, accessible name, input values (password-redacted), checked/disabled state, and bounding boxes. Returns compact indented text tree + URL, title, viewport, unread console error count. |
| `browser_click` | `tempest browser click <tab_id> (--ref <eN> \| --selector <css> \| --x <x> --y <y>)` | No | Resolves ref/selector in isolated `WKContentWorld`, scrolls element into view, checks visibility/hit-testing, dispatches `pointerdown`/`mousedown`/`focus`/`pointerup`/`mouseup`/`click`. Returns updated URL/title and any immediate error. |
| `browser_type` | `tempest browser type <tab_id> (--ref <eN> \| --selector <css>) <text> [--clear] [--submit]` | No | Focuses element in isolated world; for `<input>`/`<textarea>` uses native `HTMLInputElement.prototype.value` setter + `InputEvent('input', {bubbles:true})` + `Event('change', {bubbles:true})` so React/Vue/Svelte controlled inputs update reliably; supports `<select>` and `contenteditable`; optional Enter/form submit. |
| `browser_press` | `tempest browser press <tab_id> <key> [--ref <eN>]` | No | Dispatches `keydown`/`keypress`/`keyup` (and scroll helpers for `PageDown`/`PageUp`/`Space`, or `scroll` argument) on the focused/targeted element. |
| `browser_screenshot` | `tempest browser screenshot <tab_id> [--ref <eN> \| --selector <css> \| --rect x,y,w,h] [--save <path>]` | Yes | Calls `takeSnapshotWithConfiguration:completionHandler:` (setting `rect`, `snapshotWidth` capped at e.g. 1280 px for token efficiency, `afterScreenUpdates: true`). Encodes PNG on a background thread, saves to `$TEMPEST_CONFIG_DIR/browser-captures/<uuid>.png`, and returns **both** an MCP `image` content block (base64 PNG) and the saved path. |
| `browser_console` | `tempest browser console <tab_id> [--level error\|warn\|log\|all] [--since <seq>] [--clear]` | Yes (unless `--clear`) | Reads from `BrowserView`'s bounded `ConsoleBuffer` (ring buffer of 500 entries populated by the `pageWorld` console/error shim + `WKNavigationDelegate` load failures). |
| `browser_wait` | `tempest browser wait <tab_id> [--selector <css>] [--text <str>] [--load] [--network-idle] [--timeout <ms>]` | Yes | Uses `callAsyncJavaScript` (`async`/`await` with `MutationObserver` for selector/text, or pending `fetch`/XHR counter for network-idle) or awaits `didFinishNavigation:` on the native delegate. |
| `browser_eval` | `tempest browser eval <tab_id> <expression>` | No | *(Opt-in / restricted—see §3.4.)* Calls `callAsyncJavaScript:arguments:inFrame:inContentWorld:completionHandler:` and returns JSON-serializable result (size-capped). |
| `browser_close` | `tempest browser close <tab_id>` | No | Closes an agent-opened browser tab and tears down its `WKWebView`. Refuses to close user-opened tabs unless granted. |

> **MCP server note:** `crates/tempest-control/src/mcp.rs:562` currently wraps every tool response as `[{ "type": "text", "text": text }]`. Supporting `browser_screenshot` requires extending `call_tool` to return `Vec<McpContent>` (`Text` or `Image { data, mime_type }`) so vision-capable agents receive screenshots inline alongside metadata text.

#### Key `WKWebView` Implementation Details

1. **`WKWebViewConfiguration` & `WKContentWorld` Split:**
   - Replace bare `[WKWebView alloc] init]` in `browser_view.rs:1510` with `initWithFrame:configuration:`.
   - Create a dedicated isolated content world (`WKContentWorld.worldWithName:@"tempest.client"` or `defaultClientWorld`) for the picker overlay, snapshot/ref-map, and click/type/wait scripts. Page JavaScript cannot see the ref map, cannot tamper with our helpers, and cannot invoke privileged `WKScriptMessageHandler` endpoints (`tempestPicker`, `tempestAgent`).
   - Install a tiny, read-only `WKUserScript` at `WKUserScriptInjectionTimeAtDocumentStart` (`forMainFrameOnly: false`) in **`WKContentWorld.pageWorld`** solely to wrap `console.{log,info,warn,error,debug}`, `window.addEventListener('error', ...)`, `window.addEventListener('unhandledrejection', ...)`, and lightweight `fetch`/XHR status tracking (for `network-idle` and failed HTTP status logging). *Why `pageWorld`?* Because `WKContentWorld` gives each world its own `window.console`; wrapping `console.log` in an isolated world does not capture calls made by page scripts. This shim posts ONLY to a separate, unprivileged, rate- and size-bounded `tempestConsole` handler.
   - **Retain-cycle hygiene:** `WKUserContentController.addScriptMessageHandler:contentWorld:name:` strongly retains its handler. Register a tiny weak-referencing proxy object (or explicitly call `removeAllScriptMessageHandlersFromContentWorld:` in `Page::drop`) so closing a tab always deallocates `WKWebView` and `Delegate`.
2. **`callAsyncJavaScript` for Safe, Non-Blocking Execution:**
   - Use `callAsyncJavaScript:arguments:inFrame:inContentWorld:completionHandler:` (macOS 11+). Arguments travel as a typed `NSDictionary` (never string-interpolated into JS source), the body natively supports `await` (`MutationObserver`, `requestAnimationFrame`), and completion runs asynchronously via a `block2` closure sending to a `oneshot::Sender`—never blocking GPUI's main thread.
3. **Navigation & Dialog Delegates:**
   - Add `webView:didFinishNavigation:`, `webView:didFailNavigation:withError:`, and `webViewWebContentProcessDidTerminate:` to `Delegate` so `browser_open`/`browser_navigate`/`browser_wait --load` resolve instantaneously without waiting for the 500 ms `POLL` timer.
   - Implement `WKUIDelegate`'s `runJavaScriptAlertPanel...`, `runJavaScriptConfirmPanel...`, and `runJavaScriptTextInputPanel...`: on agent-driven tabs, auto-record the dialog text into the console/events buffer and dismiss cleanly (defaulting `confirm` to `false` unless configured) so an `alert()` never stalls an agent loop.
4. **Hidden / Background Tabs Under GPUI `NativeView`:**
   - Today `sync_browsers` (`app_view/browser.rs:82`) only instantiates a `BrowserView` when a tab is in front, and GPUI's `NativeView` hides the `WKWebView` whenever the tab is switched away.
   - For **agent-opened tabs**, `browser_open` should instantiate `BrowserView` immediately (even if placed in a background tab) and prefer opening in a visible split pane beside the agent.
   - **Screenshot caveat on hidden tabs:** On macOS, a hidden/occluded `WKWebView` may defer compositing and cause `takeSnapshotWithConfiguration:` to return blank pixels or stall (the same class of bug observed in Claude Code Desktop). Phase 0's spike must measure hidden-tab snapshot behavior explicitly; if macOS cannot reliably snapshot a hidden `WKWebView`, `browser_screenshot` should fail cleanly with a clear error (`tab_not_visible` — advising `--focus` or bringing the tab forward) rather than returning a silently blank PNG.

#### Honest Gap Analysis: Where `WKWebView` Cannot Match CDP

| Capability | CDP / Chromium (Orca, T3, Claude Desktop) | Tempest 3 `WKWebView` | Practical Impact & Mitigation |
| --- | --- | --- | --- |
| **`isTrusted: true` input events** | Native browser input pipeline (`Input.dispatchMouseEvent`, `Input.dispatchKeyEvent`). | JS `.click()` / `dispatchEvent()` sets `isTrusted: false`. | Works for ~95% of app UI (React/Vue/forms/links), but **not** for user-gesture-gated APIs (clipboard write, `<input type="file">`, native `<select>` popups, `:hover` CSS pseudo-states, some anti-bot widgets). Optional later fallback: synthesize AppKit `NSEvent`s directly to `WKWebView` for visible tabs. |
| **Network bodies, headers & interception** | Full `Network` / `Fetch` domain (response bodies, request mocking, offline/throttling). | No public `WKWebView` API for full HTTP bodies/interception. | Page-world `fetch`/XHR wrapper + `PerformanceResourceTiming` can report failed requests (URL, method, status, duration), which covers most dev debugging. Full HAR/mocking stays in `@playwright/mcp`. |
| **Native Accessibility Tree** | `Accessibility.getFullAXTree` reads Blink's native AX tree (including closed shadow roots). | No public Obj-C API to dump WebKit's AX tree. | DOM-derived JS accessibility snapshot covers standard ARIA, forms, and open shadow DOM; misses closed shadow roots and some browser-native widgets. |
| **Cross-origin `<iframe>` piercing** | CDP OOPIF target attachment crosses origins seamlessly. | Same-Origin Policy blocks main-frame JS from inspecting cross-origin iframes. | Local dev apps rarely need cross-origin iframe driving (exception: embedded Stripe/OAuth frames, which shouldn't be agent-driven anyway). |
| **Device / Viewport / Media emulation** | `Emulation.setDeviceMetricsOverride` (arbitrary DPR, touch, mobile viewport, geolocation). | Renders at the actual GPUI pane size. | Users can resize the pane; `NSAppearance` can toggle light/dark mode; full mobile emulation is out of scope. |
| **Full-page & GPU-layer screenshots** | `Page.captureScreenshot` supports full-document capture and reads compositor output reliably. | `takeSnapshotWithConfiguration:` captures viewport/rect only; WebGL / `<video>` layers can occasionally render blank. | Viewport + element/region rects work cleanly; `--full-page` (if added later) requires scroll-and-stitch with fixed-header caveats. |

---

### 3.4 Security, Isolation, and Consent

An embedded browser holds a developer's highest-value credentials (GitHub, cloud consoles, production admin panels, email). Giving coding agents access to the browser without hard boundaries would be a severe security regression.

1. **Strict Tab Ownership (Default-Deny on User Tabs):**
   - Agents may **only** inspect or drive:
     - Tabs opened by an agent in the **same workspace** via `browser_open`, or
     - A user-opened tab where the user explicitly clicked **"Allow Agent Access"** in the toolbar/menu (a transient, per-tab grant that resets on app restart or when revoked).
   - `browser_tabs` lists only agent-accessible tabs by default (or returns metadata without exposing DOM/screenshot capability on user tabs, refusing any read/action with `403 tab_not_authorized`).
2. **Cookie & Storage Isolation (`WKWebsiteDataStore`):**
   - User-opened tabs keep `WKWebsiteDataStore.defaultDataStore` (all existing user logins work normally).
   - Agent-opened tabs **never** use `defaultDataStore`. Instead:
     - On macOS 14+: use a cached per-workspace persistent agent store via `WKWebsiteDataStore.dataStoreForIdentifier:(deterministic UUID from workspace_id + "tempest-agent")`—keeping dev-app logins alive across reloads while remaining 100% isolated from the user's real cookies, `localStorage`, and IndexedDB. (Cache the `WKWebsiteDataStore` instances in a map on `AppView`—recreating them per tab fragments WebKit networking processes.)
     - On older macOS or when `--ephemeral` is passed: use `WKWebsiteDataStore.nonPersistentDataStore` (memory-only).
   - If the user opts a user-opened tab into agent access, display a clear warning when it uses the default cookie store (`"This tab shares your normal browser logins"`).
3. **Origin & Navigation Guardrails:**
   - **Default policy (`localhost`):** Agent-initiated `browser_open` and `browser_navigate` are allowed without prompting for loopback/local dev origins (`http://localhost:*`, `https://localhost:*`, `http://127.0.0.1:*`, `http://[::1]:*`, `*.localhost`) and `file://` URLs strictly inside the agent's workspace or Tempest's preview dirs.
   - **External origins:** Controlled by config (`browserAutomation.originPolicy`: `"localhost"` default | `"ask"` | `"allowlist"` | `"any"`, plus `allowedOrigins: Vec<String>`). Under `"ask"`, navigating to a new external origin shows an in-pane confirmation banner (`"Allow agent to open https://docs.example.com? [Allow Once] [Allow Origin] [Deny]"`).
   - **Redirect enforcement:** Enforced in `WKNavigationDelegate::decidePolicyForNavigationAction:`—not just on the initial tool call—so a local server redirecting to `file:///etc/passwd` or an unapproved external origin is blocked mid-flight. Dangerous schemes (`javascript:`, `mailto:`, custom schemes) remain unconditionally blocked by `tempest_core::browser::page_may_go_to`.
4. **Visible Indicator & Instant Revocation:**
   - Any agent-controllable tab displays:
     - A subtle colored top accent line (2 px) above the webview and a compact **"Agent"** badge on the tab title (pulsing briefly while a command executes, showing `"Claude is driving"`).
     - A one-click **"Stop"** button in the toolbar that immediately revokes agent control on that tab, cancels any in-flight `browser_wait`, and returns `control_revoked` to the agent.
5. **Script Isolation, Credential Redaction & Prompt-Injection Hygiene:**
   - Picker and agent scripts run in an isolated `WKContentWorld`, invisible to page JS.
   - The `pageWorld` console shim writes only to a bounded, rate-limited, read-only ring buffer (`tempestConsole`: max 4 KB/entry, 500 entries, token-bucket limit) and has zero command authority.
   - `browser_snapshot` and element pick **always redact** `<input type="password">`, `cc-number`, and `one-time-code` values, never read `document.cookie`/`localStorage`, and **omit visually hidden elements** (`display:none`, `visibility:hidden`, `aria-hidden="true"`) by default to reduce hidden prompt-injection vectors.
   - `browser_eval` defaults to running in the isolated world (or can be disabled via `mcpTools.browserEval: false` in `config.json`), and is refused on user-opened tabs with `defaultDataStore`.
   - `browser.sock` is `0600` (current user only). Requests carry the caller's `TEMPEST_AGENT_ID` and `TEMPEST_WORKSPACE_PATH` from `tempest mcp`/`tempest` CLI; `AppView` verifies the agent belongs to a live local workspace before granting access.
6. **Settings Surface (`config.json`):**
   - Extend `McpToolConfig` with `browserControl: Option<bool>` and `browserEval: Option<bool>`, plus an optional `browserAutomation` section (`originPolicy`, `allowedOrigins`, `isolatedProfile`), preserving backwards compatibility with `tempest2` (`#[serde(flatten)]` unknown-key preservation already in `app_config.rs`).

---

### 3.5 Remote (SSH) Workspaces

Per `AI_DOCS/ssh-hosts.md`, SSH host workspaces (`ssh://<machine>/<path>`) run shells and agents on the remote machine via `herdr-core` (`machine/t7`) **without** Tempest hooks, `tempest mcp`, `tempest` CLI, or `TEMPEST_*` env vars, and labels coming back from a remote host are explicitly untrusted (`Hosted::from_terminal` ignores `SHOW`, `SESSION`, `TRANSCRIPT` from remote terminals). Port forwarding into browser panes is currently unbuilt.

How this feature behaves on SSH workspaces:

- **User → Agent (works with one caveat):** A user viewing a reachable URL (e.g., via manual SSH tunnel, Tailscale, or staging) in a browser tab within an SSH workspace can pick an element or region and send the **text payload** to a remote agent tab—`herdr-core`'s `terminal.send` transparently delivers it over the SSH mux to `machine/t7`.
  - **Caveat (Screenshots):** A PNG saved locally at `~/.config/tempest/browser-captures/<uuid>.png` is unreadable on the remote machine. When the target agent's address is remote (`tempest_term::hosted::is_remote(&address)`), the Send-to-Agent bar automatically omits the local screenshot path (showing `"Screenshot omitted on SSH host"`). As an optional Phase 4 enhancement, Tempest can copy the PNG to `/tmp/tempest-captures/<uuid>.png` on the remote host via `hc.exec` (`base64 -d`) before sending.
- **Agent → Browser (local-only for now):** Remote agents cannot reach local `browser.sock` and are intentionally not given `tempest mcp`. This aligns with `AI_DOCS/ssh-hosts.md`'s trust boundary: a remote host cannot drive local `WKWebView` tabs. If Tempest later adds remote MCP and SSH port forwarding, browser RPC can be explicitly opt-in over a forwarded socket with per-host consent.

---

### 3.6 Fit With Tempest 3's Rules & Crate Layout

Checking against `CLAUDE.md`'s five architectural rules:

1. **Main thread only paints and dispatches:** `browser_server.rs` runs its socket accept/read/write loop on a background thread and forwards `BrowserCommand`s into `AppView` via an async channel. `WKWebView` calls (`loadRequest:`, `callAsyncJavaScript:`, `takeSnapshotWithConfiguration:`) must run on the macOS main thread, and all are non-blocking async calls. PNG encoding, file I/O, inbox appends, and blocking `herdr-core` `terminal.send` calls run on `cx.background_executor()`.
2. **Hidden tabs stay cheap:** Picker overlay is injected on demand and removed immediately; console ring buffer is strictly capped (500 entries × ≤4 KB); `didFinishNavigation:` avoids extra polling.
3. **Logic crates do not depend on GPUI:** Note from `crates/tempest-app/Cargo.toml` that `tempest-app` depends on `tempest-core`, **not** `tempest-control`. Therefore, shared wire protocol types (`BrowserRequest`, `BrowserResponse`, error codes) and all headless logic (pick payload formatting, HTML/secret redaction, origin allowlist policy, console ring buffer, snapshot formatting, JS script templates) live in **`tempest-core`**, with both `tempest-control` and `tempest-app` depending on `tempest-core`.
4. **Shared contracts with `tempest2`:** Existing `show_*` tools, 11 agent-control tools, CLI flags, and `config.json` files remain 100% backwards-compatible. New `browser_*` MCP tools and `tempest browser` CLI subcommands follow the exact JSON envelope (`{ ok, code, error, exitCode }`), `--json`, and `--skill` conventions of `tempest-control`.
5. **No GPL dependencies:** Uses existing MIT `objc2` + `block2` and macOS system frameworks (`WebKit`, `AppKit`/`ImageIO` for PNG encoding—zero new third-party dependencies required).

#### Proposed Code Layout

| Crate / File | Responsibility | GPUI? |
| --- | --- | --- |
| `crates/tempest-core/src/browser/` (split from `browser.rs`) | Existing rules + `pick.rs` (payload types, truncation, password redaction, markdown formatter, capture GC), `policy.rs` (origin/scheme/redirect allowlist), `console.rs` (bounded ring buffer), `snapshot.rs` (tree formatting), `protocol.rs` (JSON-RPC wire types & `browser.sock` path helper), `scripts.rs` (embedded JS templates for picker, console shim, snapshot, actions). | No |
| `crates/tempest-core/src/config/app_config.rs`, `paths.rs` | `McpToolConfig::{browser_control, browser_eval}`, `BrowserAutomationConfig`, `Paths::browser_socket()`, `Paths::browser_captures_dir()`. | No |
| `crates/tempest-core/src/commands.rs` | `browser.pick-element` command (`cmd+shift+e`) for palette and keymap customization. | No |
| `crates/tempest-control/src/browser.rs` | `BrowserClient` connecting to `browser.sock` with timeouts and clean `app_not_running` / `tab_not_authorized` errors. | No |
| `crates/tempest-control/src/{mcp,cli,args,format,manual}.rs` | `browser_*` MCP tools (with MCP `image` content block support) + matching `tempest browser <subcommand>` CLI commands + `--skill` docs. | No |
| `crates/tempest-app/src/browser_view.rs` | Upgrade `native::Page` (`WKWebViewConfiguration`, `WKContentWorld`, `WKWebsiteDataStore`, `WKScriptMessageHandler`, `callAsyncJavaScript`, `takeSnapshotWithConfiguration`, `didFinishNavigation`, JS dialog delegates). Add Pick Mode toggle, Send-to-Agent inline bar, and "Agent" / Stop indicator. | Yes |
| `crates/tempest-app/src/app_view/browser.rs` | Tab registry & agent-control grants, `WKWebsiteDataStore` cache, `BrowserCommand` dispatcher, background `terminal.send` delivery for picked elements/regions. | Yes |
| `crates/tempest-app/src/browser_server.rs` | Background Unix socket server (`browser.sock`, `0600`) bridging `tempest-control` requests to `AppView`. | Yes (thin channel bridge) |

---

## 4. Phased Implementation Plan, Risks & Testing

### Phase 0: WebKit Bridge Spike & Foundation (**Size: S**)

- **Deliverables:**
  - Migrate `native::Page::new` to `WKWebViewConfiguration` with `WKUserContentController`, isolated `WKContentWorld`, `WKScriptMessageHandler` (with leak-free teardown), `callAsyncJavaScript` returning `Result<Value, String>`, `takeSnapshotWithConfiguration:` returning PNG bytes (encoded off-main-thread), `didFinishNavigation:`, and optional `WKWebsiteDataStore` selection.
- **Primary Risks:**
  - `objc2` + `block2` lifetime/retain bugs in `WKScriptMessageHandler` and async completion blocks (crash on tab close mid-eval). *Mitigation:* Weak/guarded reply channels + explicit handler teardown in `Page::drop` + rapid open/eval/close stress check.
  - `takeSnapshotWithConfiguration:` behavior on hidden/background GPUI `NativeView` tabs and Retina scale factors. *Mitigation:* Test both visible and hidden tabs explicitly in `examples/webview_spike.rs` before committing to Phase 2 screenshot semantics.
- **Testing:**
  - Extend `crates/tempest-app/examples/webview_spike.rs` to verify isolated `WKContentWorld`, async JS return values, PNG snapshot capture, and clean deallocation.
  - Smoke run against a local `127.0.0.1` fixture with `TEMPEST_CONFIG_DIR` in scratch, `TEMPEST_NO_DAEMON=1`, `TEMPEST_NO_ACTIVATE=1`, `TEMPEST_SMOKE_FRONT=1`, `TEMPEST_OPEN_URL`.

### Phase 1: User → Agent Element & Region Pick (**Size: M**) — *Smallest Useful First Step*

- **Deliverables:**
  - `tempest-core::browser::{pick, scripts}` (overlay JS, payload truncation/redaction, markdown formatting, capture file retention GC).
  - Toolbar **Pick** toggle + `⌘⇧E` reserved keybinding + `Escape` cancel.
  - Unified click (element) + drag (region) Shadow DOM overlay with `↑`/`↓` DOM walk and cropped screenshot capture.
  - Inline **Send-to-Agent** bar below the browser toolbar (note input, smart target agent dropdown, Screenshot toggle, Copy, Send).
  - Background `herdr-core` `terminal.send` delivery + `sanitize_message` + inbox append + SSH remote screenshot omission.
- **Primary Risks:**
  - Page CSS/pointer-event edge cases (iframes, fixed-position overlays, shadow DOM components, drag-vs-click threshold). *Mitigation:* Test on real React/Tailwind/local docs pages; keep `↑`/`↓` parent-child walk for tricky overlays.
  - Terminal TUI truncation if payload is too long. *Mitigation:* Hard 2 KB cap inline + overflow `<uuid>.json` file path.
- **Testing:**
  - `tempest-core` unit tests: HTML truncation, password/CC redaction, curated styles, escape-sequence stripping (`\x1b[201~`), capture retention GC.
  - GPUI harness tests in `crates/tempest-app/src/app_view/browser.rs` (`app_on_repo`): inject synthetic `PageEvent::ElementPicked` and `PageEvent::RegionPicked`, verify Send-to-Agent bar opens, note submits, target agent defaults properly, and `blocked` refusal displays notice without clearing the draft.
  - Smoke run against a local `127.0.0.1` HTML page using `TEMPEST_OPEN_URL` + `TEMPEST_BROWSER_SCRIPT` + `TEMPEST_SMOKE_FRONT=1` to inspect the bar and capture output.

### Phase 2: Agent → Browser Core Loop (`browser.sock` + Read/Navigate/Screenshot/Console) (**Size: M–L**)

- **Deliverables:**
  - `tempest-core::browser::{protocol, policy, console, snapshot}`.
  - `tempest-app/src/browser_server.rs` (`browser.sock`, `0600`, short-path fallback).
  - Per-workspace isolated `WKWebsiteDataStore` for agent tabs + visible "Agent" badge, top border, and **Stop** revoke button.
  - Hardened `pageWorld` console/error shim + rate-limited `tempestConsole` handler.
  - MCP tools (including MCP `image` content blocks in `mcp.rs`) & matching `tempest browser` CLI commands: `browser_tabs`, `browser_open`, `browser_navigate`, `browser_snapshot`, `browser_screenshot`, `browser_console`, `browser_close`.
  - Settings toggles for `mcpTools.browserControl` and origin policy.
- **Primary Risks:**
  - Console shim breaking sites that freeze `console` or stringify cyclic objects. *Mitigation:* Wrap defensively in `try/catch`, use a safe depth/size-bounded serializer, never throw into page code.
  - Stale `browser.sock` after app crash. *Mitigation:* Attempt `connect` before unlinking; if refused, unlink and rebind cleanly.
- **Testing:**
  - `tempest-core` unit tests: origin allowlist (`localhost`, `127.0.0.1`, `[::1]`, redirect rejection, `file://` confinement), console ring buffer bounds, snapshot formatting.
  - `tempest-control` tests against an in-process mock Unix socket verifying MCP tool schemas, base64 image blocks, CLI argument parsing, `--json` output, and `app_not_running` errors.
  - GPUI harness tests in `app_view/browser.rs` dispatching `BrowserCommand`s into `AppView` (verifying beside-pane tab placement, unauthorized user-tab refusal, and Stop button revocation).
  - End-to-end smoke test: start release `tempest-app` with scratch `TEMPEST_CONFIG_DIR`, `TEMPEST_HC_SESSION=tempest3-smoke`, `TEMPEST_DOWNLOADS_DIR` in scratch, `TEMPEST_NO_ACTIVATE=1`, `TEMPEST_SMOKE_FRONT=1`; serve a local `127.0.0.1` page with console errors; invoke `tempest browser open/snapshot/screenshot/console/close --json` and assert structured JSON + valid PNG. Clean up with `HC_SESSION=tempest3-smoke hc server stop` and killing the app PID.

### Phase 3: Agent → Browser Interaction, Waits & Opt-In User Tabs (**Size: M**)

- **Deliverables:**
  - `browser_click`, `browser_type`, `browser_press`, `browser_wait` (`selector`, `text`, `load`, `network-idle`), and opt-in `browser_eval`.
  - `WKUIDelegate` JS dialog (`alert`/`confirm`/`prompt`) auto-handling on agent tabs.
  - Clean stale-ref detection (`ref e12 is no longer in the DOM; run browser_snapshot again`).
  - Explicit toolbar action **"Allow Agent Access"** for opting a user-opened tab into workspace agent control (with cookie-store warning).
- **Primary Risks:**
  - Controlled-input frameworks (React 18/19, Vue, Svelte) ignoring direct `.value = ...` assignments. *Mitigation:* Use prototype descriptor setter + `InputEvent`/`Event` dispatch and test against a real controlled-input fixture.
  - `browser_wait` hanging indefinitely on destroyed tabs or navigations. *Mitigation:* Bound every wait with a hard timeout (default 10 s, max 60 s), cancel on navigation/tab close/Stop button/socket disconnect.
- **Testing:**
  - Local `127.0.0.1` interactive test app (controlled form inputs, async state update after 300 ms, dynamic button that logs a console error, `window.confirm` trigger) driven end-to-end via `tempest browser` CLI in a scratch smoke test.
  - Headless tests for ref staleness, wait cancellation, and opt-in grant lifecycle.

### Phase 4: Follow-Ups & Polish (**Size: S–M, Optional**)

- Multi-pin batch annotations (drop multiple numbered pins with comments on a page before sending once, Codex/Orca style).
- Best-effort React/Vue/Svelte component & dev-server source-location hints.
- Experiment with AppKit `NSEvent` synthesis for `isTrusted: true` clicks on visible tabs if real-world workflows hit JS-event limits.
- Optional remote SSH screenshot upload via `hc.exec` and integration with future SSH port forwarding.

---

## 5. Open Questions for the User

1. **Narrow app socket (`browser.sock`):** `PLAN.md` Phase 4 avoided an app server because `herdr-core` hosts terminals. Since `WKWebView` lives inside `Tempest.app`, are you comfortable with a narrow, local-only `0600` Unix socket (`$TEMPEST_CONFIG_DIR/browser.sock`) dedicated strictly to browser RPC?
2. **Agent cookie/session isolation:** For agent-opened tabs, do you prefer **(a) per-workspace persistent isolated profile** (`WKWebsiteDataStore(forIdentifier:)` on macOS 14+ — stays logged into your local dev app across reloads, never sees your real browser logins; *recommended*), **(b) ephemeral/incognito every time** (`nonPersistentDataStore`), or **(c) sharing the default store**?
3. **Default URL policy for agents:** Should agents default to **localhost / loopback only** (with an inline prompt or Settings allowlist for external hosts; *recommended*), or any `http(s)://` URL?
4. **User → Agent send behavior:** When you pick an element/region and press `Enter` in the Send bar, should it **submit immediately** via `terminal.send` (recommended when you've typed a note), or **paste without pressing Enter** so you can keep editing in the terminal? (Alternatively: `Enter` submits, `⇧Enter` or `⌘Enter` inserts without submitting.)
5. **Single pick vs. multi-pin annotations in Phase 1:** Is single-element / single-region pick the right Phase 1 scope, or is dropping multiple numbered annotations before sending (Codex/Orca style) important enough to pull into Phase 1?
6. **`browser_eval` default:** Should arbitrary JS evaluation (`browser_eval`) be **enabled on isolated localhost agent tabs** (matching Claude Preview MCP & Orca), or **off by default** behind a Settings switch?
7. **Screenshots of background tabs:** If macOS `WKWebView` cannot reliably snapshot an unpainted background tab, should `browser_screenshot` **return an explicit `tab_not_visible` error** (telling the agent to pass `focus: true`), or **temporarily activate/surface the tab**?
8. **Scope boundary vs. external Playwright MCP:** Are you happy treating native `WKWebView` automation as Tempest's built-in visual feedback loop and leaving full CDP/network-mocking/cross-browser E2E testing to external `@playwright/mcp` (no bundled Chromium sidecar)?

---

## 6. References

- **Tempest 3 codebase:**
  - `crates/tempest-app/src/browser_view.rs` (`BrowserView`, `native::Page`, `Delegate`, `PageEvent`, `key_bindings`)
  - `crates/tempest-app/src/app_view/browser.rs` (`sync_browsers`, `show_page`, harness tests)
  - `crates/tempest-app/src/app_view/agents.rs` (`apply_hosted_event`, `labels::SHOW`)
  - `crates/tempest-core/src/browser.rs`, `crates/tempest-core/src/config/{app_config,paths}.rs`
  - `crates/tempest-control/src/{mcp,cli,service,text,inbox}.rs`
  - `PLAN.md`, `docs/phase0-spikes.md`, `AI_DOCS/terminals-and-agents.md`, `AI_DOCS/ssh-hosts.md`, `AI_DOCS/testing-and-smoke-runs.md`
- **Competitors & Protocols:**
  - Orca (`stablyai/orca`, MIT) & docs (`https://orca.dev/docs` — Design Mode element grab `⌘C` / annotate `⌘⇧C`, `orca` browser CLI over Electron `WebContentsView` + CDP)
  - T3 Code (`https://github.com/pingdotgg/t3code`, MIT — built-in preview browser, element picker & region annotations as context chips, `preview_*` tools)
  - OpenAI Codex (`https://learn.chatgpt.com/docs/whats-new.md` — browser annotate mode and Browser Annotation API)
  - Claude Code Desktop (`https://code.claude.com/docs/en/desktop` — built-in Preview MCP `preview_*` tools and `.claude/launch.json`)
  - Playwright MCP (`@playwright/mcp` — `browser_snapshot` accessibility refs `e1`/`e2`, `browser_click`, `browser_console_messages`)
- **Apple WebKit APIs (macOS):**
  - `WKContentWorld` (`pageWorld`, `defaultClientWorld`, `worldWithName:`) & `WKScriptMessageHandler`
  - `WKWebView.callAsyncJavaScript:arguments:inFrame:inContentWorld:completionHandler:`
  - `WKWebView.takeSnapshotWithConfiguration:completionHandler:`
  - `WKWebsiteDataStore` (`defaultDataStore`, `nonPersistentDataStore`, `dataStoreForIdentifier:` macOS 14+)

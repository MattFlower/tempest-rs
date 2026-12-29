# Phase 0 spike results

Machine: Apple silicon Mac, 120 Hz display, release build. Rust 1.100.1,
gpui-kit 0.12.0 (GPUI pre-release 0.3.15), alacritty_terminal 0.26.

## Terminal

`cargo run --release -p tempest-app -- <flags>`; see `crates/tempest-app/src/main.rs`.

| Scenario | Result |
| --- | --- |
| `--bench-echo` (400 keystrokes into `cat`, one session) | key sent → frame painted: p50 5.2 ms, p95 8.9 ms, max 9.3 ms |
| `--bench-echo --background 40` (40 more sessions each printing 5 lines/s) | p50 5.0 ms, p95 8.7 ms, max 9.3 ms |
| Frame cost (snapshot + layout + paint) | p50 0.2–0.3 ms, max 1.2 ms |
| `--bench-cat` 32 MB of coloured text | 210 MB/s, 11 frames painted |
| CPU over the echo run | about 5 % of one core, with or without the 40 background sessions |
| Memory | 109 MB with one session; 247 MB with 41 (about 3.4 MB per session) |

Reading these:

- Echo latency is the wait for the next display frame (0–8.3 ms at 120 Hz)
  plus about a quarter of a millisecond of our own work. The measurement ends
  when the frame is handed to the renderer, not when it reaches the glass.
- Sessions that are not on screen cost parsing only. They raise one wake-up
  and nothing more until something paints them, so 40 of them did not move
  latency or CPU.
- 3.4 MB per background session turned out to be scrollback (see below).
- The same scenarios have not been run against tempest2 yet.

Known gaps in the spike, all Phase 2 work: selection, scrollback scrolling,
mouse reporting, IME, kitty keyboard, synchronized-output timeout, OSC
notifications, images, cursor shapes, configurable font and theme.

**Decision: `alacritty_terminal`.** The comparison with `libghostty-vt` was
not run. The emulator is hidden behind `tempest_term::Snapshot`, so swapping
it later touches one crate. Revisit when inline images come up in Phase 2,
since alacritty has no image protocol.

### Memory per terminal (measured in Phase 2)

`cargo run --release -p tempest-term --example memory`

| State | Resident memory |
| --- | --- |
| Idle terminal, 120×40 | about 340 KB |
| After 2,000 lines of output | about 6.8 MB |

`alacritty_terminal` stores every scrollback row at full width with 24 bytes
per cell, so a 120-column terminal with its 10,000-line scrollback full holds
about 29 MB, whatever the lines contain. Forty long-lived sessions would be
over 1 GB. xterm.js uses 12 bytes per cell, so on this one measure tempest3
is currently worse than tempest2.

**Open.** Options: a smaller default scrollback; storing old rows compactly
ourselves; or `libghostty-vt`, whose page-based storage is denser. Trying
`libghostty-vt` needs Zig 0.15.2 exactly (0.16.0 is installed and is
rejected), which would also become a build requirement. Not yet evaluated.

## Embedded web view

`cargo run --release -p tempest-app --example webview_spike`

The pinned GPUI has a `NativeView` element that composites an `NSView` into
the element tree. It handles the parts tempest2 needed `auto-mask.ts` for:
GPUI popups are drawn above the page, the view is hidden whenever it is not
painted (tab switches keep page state), focus moves between page and GPUI,
and chosen key bindings can be reserved so the page cannot swallow them.
The spike builds and launches; the interactive checks listed at the top of
the example still need a person to try them.

**Decision: WKWebView through `NativeView`, created with `objc2`.** No `wry`.
`NativeView` is macOS-only today, so on Linux the browser and the
webview-rendered viewers wait for upstream support or a platform alternative.

## Snapshots of web views that are not on screen

`cargo run --release -p tempest-app --example webview_snapshot_spike -- VARIANT [--dwell SECONDS] [--out DIR]`

The question: can Tempest screenshot an agent's browser tab nobody is looking
at, without failing and without bringing it forward
(`docs/browser-feedback-loop.md` §5)? Measured on **macOS 27.2.1 (26B131)**,
WebKit 22625.2.8.11.9, Apple M5 Max, 1 Dec 2026. Nothing else was tried.

The example puts a `WKWebView` in a GPUI window through `NativeView`, as
`browser_view.rs` does, and loads a local page (`file://`) with bit strips
the example decodes from each picture: a marker the test writes just before
capturing (DOM and `<canvas>`), a `setInterval` counter, a
`requestAnimationFrame` counter, a second copy of the marker written in a rAF
callback, a `<video>` playing `canvas.captureStream()`, a CSS animation, and
a box faded in by a 300 ms CSS transition that the test starts along with
the marker. Each case writes the marker, waits 1 s (an agent acts, then
looks), and takes `takeSnapshotWithConfiguration:` (`afterScreenUpdates:
YES`) and `createPDFWithConfiguration:` (drawn into a bitmap at 1×). Only
the example's own windows are covered, moved, hidden or minimised; the app
is never activated and its windows never become key.

Cases: **fresh**, the tab was never shown since the page loaded (an agent
opened it in the background); **A**, the tab not selected; **B**, the window
minimised; **C**, the window covered by another window (the example's own);
**D1**, the window moved so that 1 pt of it stays on screen, which is roughly
what AeroSpace does to the windows of a workspace that is not shown; **D2**,
an attempt to move it off every display (macOS clamped it so that 40 × 32 pt
of the title bar stayed on screen, so it behaved like D1); **E**, the app
hidden (`-[NSApp hide:]`); **long**, A and C together for 20 to 45 s.

What a picture showed:

- **live**: current in every respect: the marker, the rAF write, the
  finished transition, a current video frame. The page ran at full speed
  (timers at 10 Hz, rAF at 60 fps, `document.visibilityState` "visible").
- **DOM only**: the marker and the canvas were current, so whatever the DOM
  held was drawn, but the page was paused: timers at about 1 Hz, no rAF,
  CSS animations, transitions and video frozen. The rAF write was missing
  and the fading box had not started: a dialog that fades in after a click
  is caught invisible.

No picture in any run was stale (an old marker), blank or an error.

| Case | Today: view hidden by `NativeView` | 1: painted behind GPUI's content | 1 + `inactiveSchedulingPolicy` none | 2 alone: hidden + occlusion SPI off | 1 + 2 | 1 + 2 + 4: host window |
| --- | --- | --- | --- | --- | --- | --- |
| fresh | DOM only | live | live | DOM only | live | live |
| A | DOM only | live | live | DOM only | live | live |
| C | DOM only | DOM only | DOM only | DOM only | live | live |
| D1, D2 | DOM only | live | live | DOM only | live | live |
| long (20–45 s) | DOM only | DOM only | DOM only | DOM only | live | live |
| E | DOM only | DOM only | DOM only | DOM only | DOM only | **live** |
| B | DOM only | DOM only | DOM only | DOM only | DOM only | **live** |
| Variant | `default` | `behind` | `behind-nosuspend` | `hidden-noocclusion` | `behind-noocclusion`, `all` | `host` |

The control, `selected` (the tab stays selected, nothing changed), was live
in A, D1 and D2 and DOM only in C, E, long and B. `selected` and
`hidden-noocclusion` ran before the rAF-write and transition probes were
added; their cells are classified by `document.visibilityState` and the
timer and rAF counters, which matched the other runs throughout. The window's
`occlusionState` stayed "visible" in D1 and D2: macOS counts a window with a
sliver on screen as visible, so a Tempest window on another AeroSpace
workspace keeps painting today.

Approach 3, `createPDF`, gave the same verdict as the snapshot in every
cell, so it is never better at being current. It differs from a screenshot:
it is the whole document from the top, not the viewport, so the scroll
position is lost and a `position: fixed` banner is printed once at the end
of the document instead of over the viewport; it came out 623 pt wide for a
640 pt view. Canvas, the video frame, a rotated CSS transform, dark mode
(`prefers-color-scheme`) and fonts (Menlo, Georgia with a ligature, emoji)
looked as in the snapshot.

Timings, for a 640 × 276 pt view: a snapshot took 0 to 14 ms (usually 1 to
4), plus 1 to 3 ms to draw into a bitmap. A PDF took 1 to 11 ms plus 2 to
5 ms to rasterise (5 ms for a 623 × 1404 pt document). In the host window the
page had caught up (rAF run, 300 ms transition finished) 322 to 324 ms after
the move; most of that is the transition, which starts only once the page
is visible.

CPU, sampled with `ps` over 2 s for the example, its web content process and
its GPU process (pids from the `_webProcessIdentifier` and
`_gpuProcessIdentifier` SPI). The page is deliberately busy: 60 fps rAF, two
CSS animations, a 30 fps canvas stream into a video.

| Page | App | Web content | GPU |
| --- | --- | --- | --- |
| Live (visible, or kept live while hidden) | 3–4 % | 3–7 % | 3–7 % |
| Paused (DOM only) | 0–1 % | 0 % | 0 % |

A page kept live while hidden costs what a visible one does, per tab.

Notes:

- **Approach 1** keeps the view painted inside its pane with an opaque
  `occlude()` element over it. `NativeView` composites views beneath GPUI's
  content, so the page is behind the cover; this was not checked by
  capturing the screen, which would have needed Screen Recording permission.
- **Approach 2** is `-[WKWebView _setWindowOcclusionDetectionEnabled:NO]`,
  checked first with `respondsToSelector:` for both the setter and
  `_windowOcclusionDetectionEnabled` (it read `YES` before). It is SPI: not
  in the public headers, and Apple can remove or change it in any release.
  It makes C and long live, and does nothing for a hidden view (A today), a
  minimised window or a hidden app.
- **`inactiveSchedulingPolicy`** read 0 (suspend) by default, yet no hidden
  page was ever suspended within 45 s: JavaScript kept running at about
  1 Hz. Setting it to none (2) changed nothing measurable.
- **Approach 4**: an off-screen borderless `NSWindow` at (−30000, −30000),
  with `canHide = NO` and `ignoresMouseEvents`, ordered in with
  `orderFrontRegardless` at startup (it can never become key). For B and E
  the example takes the `WKWebView` out of its `NativeView` container, adds
  it to the host window, waits until the page has caught up, takes the
  snapshot, and puts it back with its old frame. The host window relies on
  approach 2, since it is off screen.
- **D, another Space**, was not tested. Moving our own window to another
  Space needs private CGS calls, and switching Spaces would disturb the
  user. A window on an inactive Space should report itself occluded, as in
  C, which approach 2 covers, but this is an inference.
- The pictures from the runs are not in the repository. They are just what
  the table says: the strips, labels and spinning square, and in "DOM only"
  pictures an empty box where the fade-in should be.

**Recommendation for Phase 2** (`browser_screenshot` of a tab that is not on
screen):

1. Turn off occlusion detection on every agent tab's `WKWebView` when it is
   made, guarded by `respondsToSelector:`. It costs nothing until the page is
   kept live.
2. If the page is already visible to WebKit (`document.visibilityState` is
   "visible"), take the snapshot at once.
3. Otherwise, if the tab's window is on screen (not minimised, app not
   hidden), paint the tab's `NativeView` behind GPUI's content in its pane
   (approach 1). Keep it painted while the agent drives the tab and for an
   idle period after (say 30 s), then let `NativeView` hide it again, so
   that idle agent tabs cost nothing.
4. Otherwise (window minimised, app hidden, or anything that leaves the
   window not visible), move the view into the off-screen host window
   (approach 4) for the snapshot, and back.
5. After 3 or 4, wait until the page is visible and two rAF callbacks have
   run (`callAsyncJavaScript`), then let transitions settle (up to 1 s), then
   take the snapshot with `afterScreenUpdates: YES`.
6. If the snapshot errors or times out (5 s), try once more in the host
   window. If that fails too, rasterise `createPDF` and crop it to the
   viewport (`scrollX`, `scrollY`, `innerWidth`, `innerHeight`), and say in
   the result that it is a PDF render, with fixed elements out of place.
   Return an explicit error only if this fails as well. Never return a
   single-colour picture of a page whose DOM has visible content: treat it as
   a failed snapshot.
7. If the page cannot be made live (the SPI is gone and the window is
   covered, say), return the DOM-only snapshot with `page_paused: true` in
   its metadata rather than failing: the DOM is current, but animations may
   not have run.

Set `inactiveSchedulingPolicy` to none on agent tabs as cheap insurance
against suspension later than the 45 s measured here, and leave other tabs
alone.

**What was built (24 Dec 2026).** Steps 3 and 4 were first built for
screenshots only, and step 3 only reaches tabs of the worktree in front: the
panes of any other worktree, or behind a panel, are not rendered at all. Now
every agent action goes through `BrowserView::keep_live`: a page whose pane is
not drawn moves to the off-screen window (`Page::park`) and a 100 ms keeper
moves it back (`Page::return_home`) when the pane is drawn again, or 30 s after
the last action. Painting behind the front tab remains, and spares a tab in a
drawn pane the move.

**Risks:**

- **The SPI can go in any macOS update.** Then C, long, other Spaces and the
  host window fall back to "DOM only". The `host` variant checks itself and
  exits with status 1 unless every picture it would hand an agent is live,
  and unless the SPI could be turned off. Run it after each macOS update and
  before a release:
  `cargo run --release -p tempest-app --example webview_snapshot_spike -- host --dwell 10`.
  It needs a logged-in GUI session, so it cannot run in CI, and a harness
  test cannot do it, since `NativeView::new` fails in test windows. If the
  SPI goes, a host window left 1 pt on screen (as in D1) might still count
  as visible; that is untested.
- **WebKit's rendering of a hidden page is policy, not contract.** Here
  `afterScreenUpdates: YES` drew the current DOM in every case, even for a
  hidden view in a minimised window; the blank-pixels caveat in
  `docs/browser-feedback-loop.md` §3 did not reproduce. Older macOS versions
  (13, 14) were not tried. The same check catches this changing.
- **Moving the view between windows** happened while GPUI was not drawing
  the window (minimised, or hidden). In the product it must not coincide
  with a `NativeView` layout pass, and focus, IME and first responder must be
  left as they were.
- **CPU**: every tab kept live costs as much as a visible tab. The idle
  timeout in step 3 is what keeps this bounded.

## Code editor

`cargo run --release -p tempest-app --example editor_spike -- [FILE]`

| File | Editor state built | Steady frames reached | RSS |
| --- | --- | --- | --- |
| Generated Rust, 20,000 lines, 455 KB | 0.3 ms | 95 ms after open | 131 MB |
| tempest2 `src/bun/index.ts`, 3,341 lines | 0.1 ms | 107 ms after open | 122 MB |

gpui-component's editor has tree-sitter highlighting, line numbers, folding,
search and replace, indent guides, line decorations, inline spacers (usable
for comment threads), diagnostics, and provider traits for hover, completion,
definition, code actions, semantic tokens and document colours. Its own
documentation says it targets viewing and simple editing up to about 50K
lines, which matches how the in-app editor is used. It has no Vim mode. The
same crate ships a virtualized read-only diff view with review comments.

**Decision: build on gpui-component's editor and diff view**, add our LSP
client behind its provider traits, and write the small Vim layer on top.
The Monaco-in-a-webview fallback is not needed. Not yet tried: wiring a real
language server, and how much of a Vim layer the editor's public API allows.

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

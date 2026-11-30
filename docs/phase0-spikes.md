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
- 3.4 MB per background session is more than the grid should need; find out
  where it goes in Phase 2.
- The same scenarios have not been run against tempest2 yet.

Known gaps in the spike, all Phase 2 work: selection, scrollback scrolling,
mouse reporting, IME, kitty keyboard, synchronized-output timeout, OSC
notifications, images, cursor shapes, configurable font and theme.

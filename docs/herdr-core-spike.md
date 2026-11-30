# Spike: herdr-core as the session daemon

2026-11-30. Question: use [herdr-core](https://github.com/herdrdev/herdr-core)
(`hc`, Apache-2.0) to keep terminals alive instead of our own `tempest-ptyd`?

**Decision: yes.** herdr-core becomes the session backend. `tempest-ptyd` and
`tempest-proto` are parked and will be deleted once agents run on herdr-core
(milestone M2). An in-process PTY remains as the fallback when `hc` is absent.

Tested against `hc` 0.1.22 under a scratch session (`HC_SESSION=tempest-spike`),
so nothing touched the real terminals.

## What was measured

`cargo run --release -p tempest-ptyd --example backend_bench -- --file BIG --hc SOCKET`

| Backend | Echo p50 | Echo p95 | 33 MB flood |
| --- | --- | --- | --- |
| PTY in this process | 31 µs | 48 µs | 155–168 MB/s |
| `tempest-ptyd` | 60 µs | 103 µs | 141–151 MB/s |
| `hc` (framed attach) | 135 µs | 196 µs | 112 MB/s |

Echo is the time from writing one byte to getting it back, with no UI. A
frame at 120 Hz is 8,300 µs, so every backend's overhead is noise.

With 40 terminals each holding 2,000 lines and printing a line every 0.2 s,
and no viewer attached:

| | |
| --- | --- |
| Memory, core and holder together | 57 MB idle, 196 MB with 40 terminals (about 3.5 MB each) |
| CPU | 0.16 s over 10 s (1.6 % of one core) |
| Attach, first byte of the repaint | 0.3 ms with no history, 1.7 ms with 2,000 lines (145 KB) |

## What settled it

1. **Hidden terminals can cost the app nothing.** Core keeps each terminal's
   screen and history and repaints a viewer in a couple of milliseconds. So
   the app needs an emulator only for terminals that are on screen: attach
   when a tab is shown, detach when it is hidden. With our own daemon the app
   had to keep parsing every terminal, or replay a raw one-megabyte ring. This
   answers the original complaint (many sessions make everything slow) better
   than anything in the plan did.
2. **Hook events have somewhere to go while Tempest is closed.** A child
   process inside an `hc` terminal, which is what an agent hook is, can report
   status by writing OSC 7501 to `/dev/tty`, and attach details with
   `terminal.label` using the `HC_TERMINAL_ID` and `HC_TERMINAL_SOCKET` it
   inherits. Core recorded `working`, then `blocked` with `kind=permission`,
   a turn counter and a timestamp, with no app connected. That replaces the
   daemon's hook journal, and "done, not yet seen" becomes a comparison of the
   turn counter with the last one the app showed.
3. **It covers work we had not started.** Sending to an agent with a hold
   while the user types, waiting for a turn, reading a screen without
   attaching, parent and child terminals, and other machines over SSH are
   all in core's API. Phase 4's control service becomes mostly a façade.
4. **It survives its own updates.** Holder processes own the PTYs, so `hc
   update` keeps terminals running. Ours needed daemon generations for that.

## What it costs

- A dependency on a young project (first commit 2026-10-16, API marked
  preview). Its API is growth-only, enforced by a test against the last
  released schema.
- A separate binary. Development requires `hc` on `PATH`; bundling it is a
  Phase 10 question.
- The environment a program gets is core's login environment with our
  overrides on top, not exactly what we pass.
- Core sets `TERM_PROGRAM=ghostty` unless overridden.

## Still to prove, in Phase 4

- **Hooks under a sandbox.** If an agent runs hooks where `/dev/tty` cannot be
  written, status must travel another way. Fallback: the hook sets a label
  through the socket, and the app reads status from labels.
- **MCP without a front door.** The plan is a stdio bridge (`tempest mcp`)
  named in each agent's MCP config instead of an HTTP address. It forwards to
  the app when one is running, and otherwise answers `initialize` and
  `tools/list` from a cache and fails tool calls cleanly. No port or token has
  to stay stable, so no long-lived process is needed.
- **Which session.** Development uses its own `HC_SESSION`. Whether released
  builds share the default session (so `hc ls`, the herdr TUI and phone
  clients see Tempest's agents) is a decision for cutover.

## Notes for whoever touches the client

Things the API docs do not make obvious, found while writing `tempest-hc`:

- In framed mode events arrive on their own channel, as a stream of JSON
  messages one per line. One frame can hold several (a status change and
  the turn it ended arrive together) and a message may be split across
  frames. Parse lines, not frames.
- The sink for an attach, and the channel number for a subscription, must
  be registered when the reply is decoded, on the reader thread. Stream
  frames can follow the reply in the same read.
- `terminal.kill` on a terminal started with `rm` can answer `not_found`,
  because the record is removed before the reply is built. The kill worked.
- The first paint begins with a cancel and a soft reset, so whatever the
  viewer's emulator held before is replaced.
- Tests start their own core under a scratch `XDG_STATE_HOME` in `/tmp`
  (socket paths must be short) and stop it at the end.

## Phase 4 findings

- Claude Code reports its own status through OSC 7501 (it shows up as
  `app: claude-code`). `tempest-hook` reports as well, from the hooks, so
  the two overlap. Both use the same words and the turn counter only moves
  when an agent leaves `working`, so the overlap is harmless; the hooks are
  still what carry the session id and transcript path.
- A real Claude launched from the app reported `idle` at session start and
  its session id arrived as the `tempest.session` label.
- A core started from inside another Claude Code session inherits that
  session's environment, and an agent launched in it then believes it is a
  child session ("Transcript saving is off"). That is an artifact of
  testing from within Claude Code, not of normal use.
- Codex 0.172, Antigravity 1.5.20 and Pi 1.3.0 were each launched from the
  app. Codex accepted the hooks with the trust hashes its own probe
  reported; Antigravity took them from the injected directory; Pi's
  extension reported the session file. All three showed `idle` at start.
- Only the tab on screen starts its program: a tab opened behind another
  starts when it is first shown.
- The `tempest` command line and `tempest mcp` reach herdr-core through
  `HC_TERMINAL_SOCKET` when run inside a terminal. A real Claude launched
  with `tempest agent launch` reported idle (`agent wait` exited 0) and
  listed the `tempest` MCP server with its 12 tools; the app gave it a tab
  when the core announced it.
- `terminal.send` takes a few seconds by design (it waits for the keyboard
  to be quiet), so `agent send` is not instant.

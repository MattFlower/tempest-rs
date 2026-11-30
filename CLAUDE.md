# Tempest 3

Rust + GPUI rewrite of Tempest (`~/code/tempest2`, Bun/TypeScript). macOS first.
`PLAN.md` is the plan and its decisions; `PORTING.md` tracks what has been
ported and the last tempest2 commit synced. Read both before starting work,
and run the sync routine (PLAN.md section 5) at the start of each session.

## Layout

- `crates/tempest-core`: config, pane tree, session state, secrets, VCS detection. No UI dependency.
- `crates/tempest-proto`: the daemon's wire protocol and file layout. Part of it is frozen for ever; see the module docs.
- `crates/tempest-ptyd`: the session daemon that keeps terminals alive when the app quits.
- `crates/tempest-term`: PTY, terminal emulator, paint-ready snapshots. No UI dependency.
- `crates/tempest-app`: the GPUI application. `examples/` holds the Phase 0 spikes.
- `docs/phase0-spikes.md`: benchmark results and the technology decisions they led to.

## Rules

1. The main thread only paints and dispatches. I/O goes to background executors.
2. Terminal output never reaches the main thread until paint: reader thread →
   emulator behind a lock → one coalesced wake-up → snapshot during paint.
   A terminal that is not painted must cost parsing only.
3. Logic crates do not depend on GPUI, so tempest2's tests can be ported and run headless.
4. External contracts match tempest2: `tempest` CLI, MCP tools, `TEMPEST_*`
   variables, hook payloads, config files on disk.
5. No GPL dependencies (Zed's `editor`, `terminal` and `vim` crates are GPL).

## Commands

```sh
cargo run --release -p tempest-app                    # the app (data in ~/.config/tempest3-dev)
cargo run --release -p tempest-app -- --bench-echo --background 40
cargo test --workspace
cargo fmt --all && cargo clippy --workspace --all-targets
```

Rust is pinned in `rust-toolchain.toml`; GPUI is pinned through `gpui-kit`.
Upgrade either deliberately, between phases.

Commits that port a tempest2 change carry a `Tempest2-Sync: <sha>` trailer.

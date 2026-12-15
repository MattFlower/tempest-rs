### Fixed

- **Architecture Gardener queue, triage reliability, and shell environment.**
  Fixed three issues that could stop **Run Gardener** from producing any
  survivors:
  - Hotspot scanning no longer queues Rust `pub mod` declarations on crate and
    module roots (such as `lib.rs` declaring top-level submodules) that cannot
    pass the Gardener's own public-export gate, letting actionable refactoring
    candidates surface at the top of the queue.
  - Gardener triage now enforces structured JSON output with Claude (falling
    back cleanly on older Claude releases and retrying once without tools if a
    reply omits JSON) instead of failing with "No JSON object found in the
    agent's reply."
  - Triage decisions now check documented intent and public-contract
    constraints even when no edit is proposed, cool down deferred candidates
    until their files change so sweeps advance through the queue, redact
    credentials from triage summaries and cooldown quotes, and report the
    actual reason on non-coincidental drops instead of "dropped as
    coincidental".
  - Gardener prepare scripts, verification commands, and compiler-witness
    checks now inherit your login shell `PATH` so tools such as `cargo` and
    `npm` work when **Run Gardener** is started from the macOS app bundle.

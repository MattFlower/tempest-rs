# Scheduled Work and `launchd`

How Tempest 3 schedules coding agents so they fire with Tempest closed, without
adding a resident scheduler process or a server inside the app.

## Architecture

- **Shared `launchd` layer (`tempest-core::launchd`)**: Holds the channel label
  prefix (`com.tempest.app` for `CHANNEL=stable`, `com.tempest.app.dev` for dev
  builds), `gui/<uid>` domain resolution, `launchctl print` parsing,
  `kickstart -k`, `bootstrap`, `bootout`, and atomic `0600` XML plist writing.
  Both the phone daemon (`tempest-core::companion`) and Scheduled Work reuse
  this module rather than duplicating `launchctl` handling.
- **Platform trait (`tempest-core::schedule::platform::SchedulerBackend`)**:
  Keeps `launchd` behind a small trait (PLAN.md decision 5) so Linux
  (`systemd --user` timers) can be added later without changing the schedule
  store, CLI, or UI. Tests and non-macOS builds use `NoopScheduler`.
- **No resident process**: Each enabled schedule is a per-user LaunchAgent
  plist at `~/Library/LaunchAgents/<channel-prefix>.schedule.<id>.plist` whose
  `ProgramArguments` invoke:

  ```
  <tempest> schedule run <id> --scheduled
  ```

  at the schedule's `StartCalendarInterval` times. Disabling or deleting a
  schedule boots it out (`launchctl bootout`) and removes the plist.

## Channel Separation & Isolation

- **Stable channel**: labels `com.tempest.app.schedule.<id>`, data directory
  `~/.config/tempest`, herdr-core session `tempest`.
- **Dev channel**: labels `com.tempest.app.dev.schedule.<id>`, data directory
  `~/.config/tempest3-dev`, herdr-core session `tempest3-dev`.
- `LaunchdScheduler::ensure_owned_label` refuses any label outside the
  backend's own channel prefix (and rejects path separators or `..`), so a
  development build can never inspect, modify, or boot out a released channel's
  schedules.
- **Environment in plists**: `EnvironmentVariables` is omitted when using the
  channel's default data directory and session; `TEMPEST_CONFIG_DIR` and
  `TEMPEST_HC_SESSION` are written only when explicitly overridden (for example,
  in a scratch test). **Keychain secrets are never written into a plist** — at
  run time `tempest schedule run` resolves them via `AgentLauncher` the exact
  same way `tempest agent launch` does.

## Storage

Files live under Tempest 3's data directory (separate from tempest2's
`scheduled-work.json`):

- `schedules.json`: schema `version`, `maxConcurrentRuns` (default `2`), and
  `schedules` array. Display reads are lenient (unknown keys preserved via
  `#[serde(flatten)]`; corrupted entries skipped); mutations run inside
  `ScheduleStore::transact` under `schedules/locks/store.lock`, refuse to
  overwrite malformed JSON, preserve opaque entries from newer versions
  verbatim, and roll back `launchd` side effects on save failure.
- `schedules/history.jsonl`: atomically rewritten JSONL of `RunRecord` entries
  (time, scheduled slot, trigger `scheduled|catch-up|manual`, outcome
  `launched|failed|skipped-overlap|skipped-concurrency-cap|skipped-duplicate`,
  worktree path, agent id, error/warning), protected by
  `schedules/locks/history.lock` and capped at 500 entries for UI/CLI display.
- `schedules/state/<id>.json`: durable per-schedule catch-up slot state
  (`lastScheduledSlotMs`), kept independent of the 500-entry display history cap
  so frequent schedules never evict catch-up deduplication state for rarer ones.
- `schedules/locks/<id>.lock`, `schedules/locks/concurrency.lock`, and
  `schedules/reservations/<run_id>.lock`: `flock` files protecting against
  concurrent invocations and reserving concurrency slots across slow worktree
  creation/prepare scripts without holding `concurrency.lock` for the full run.
- `schedules/logs/<id>.log`: LaunchAgent stdout/stderr target.

## Run Lifecycle (`tempest schedule run <id>`)

1. **Per-schedule overlap lock**: non-blocking `flock` on
   `schedules/locks/<id>.lock`. If held, records `skipped-overlap` and exits.
2. **Wake catch-up (`--scheduled` only)**: computes the most recent local
   calendar slot `prev_slot` via `ScheduleCadence::prev_run_ms` (matching
   `launchd.plist(5)` `Day` OR `Weekday` semantics and handling DST spring gaps
   and autumn folds).
   - If `prev_slot` predates `enabled_at` (with 1-minute granularity) or was
     already recorded in `schedules/state/<id>.json` (or history), skips
     (`skipped-duplicate`) so at most one catch-up run ever executes per missed
     slot.
   - If `now - prev_slot > 120 s` (Mac slept past one or more intervals and
     launchd fired once on wake), marks the run `trigger = catch-up`.
3. **Concurrency gate & slot reservation**: acquires
   `schedules/locks/concurrency.lock` (10 s timeout) only long enough to query
   active scheduled terminals plus live reservation files in
   `schedules/reservations/`, verify capacity, and claim an exclusive `flock`
   reservation file (`schedules/reservations/<run_id>.lock`). `concurrency.lock`
   is then released before slow worktree creation, prepare scripts, or agent
   launch; the reservation lock stays held until the agent is registered in
   herdr-core (or the run exits/crashes).
4. **herdr-core connection**: if `hc` is missing or unreachable, records
   `outcome = failed` in history and posts a best-effort macOS notification via
   `osascript` (suppressed when `TEMPEST_NO_NOTIFY=1`).
5. **Active-terminal checks**: queries herdr-core for live Tempest terminals
   carrying `tempest.schedule`. A live terminal counts as active while its
   reported state is `working`, `blocked`, or unset (`None`), and stops
   counting once hooks report `idle`/`done`/`error`.
   - Active terminal for the same `schedule_id` → `skipped-overlap`.
   - Total active scheduled terminals ≥ `maxConcurrentRuns` (unless `--force`) →
     `skipped-concurrency-cap`.
6. **Target worktree**: uses the existing local worktree, or creates a fresh
   worktree via `WorktreeManager::create_worktree_from_base` (expanding
   `{date}`, `{time}`, `{datetime}`, `{timestamp}`, `{name}` with collision
   suffixing and running the repository's prepare script). SSH host paths are
   always refused clearly.
7. **Agent launch**: launches through `Control::launch` (same path as
   `tempest agent launch`) with `tempest.schedule` and `tempest.schedule-run`
   labels so the agent receives hooks, MCP tools, Keychain env vars, and a tab
   when Tempest is open or next opens.

## Permission Safety

Unattended runs default to `PermissionMode::Default`. Because interactive
`claudeArgs` defaults to `["--dangerously-skip-permissions"]`, `AgentLauncher`
explicitly strips permission-bypass flags (`--dangerously-skip-permissions`,
`--permission-mode`, Codex `--full-auto` / `--dangerously-bypass-approvals-and-sandbox`
/ `approval_policy`, Antigravity `--dangerously-skip-permissions`) whenever
`LaunchParams::permission_mode` is `Some(...)`, and only re-applies permissive
flags when the user explicitly opts in per schedule (`auto-edit` or `bypass`,
both accompanied by a plain warning in the CLI and UI).

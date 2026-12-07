# Scheduled Work, `launchd` and `systemd`

How Tempest 3 schedules coding agents so they fire with Tempest closed, without
adding a resident scheduler process or a server inside the app: per-user
LaunchAgents on macOS, per-user systemd timers on Linux. Everything below the
backends (storage, run lifecycle, locks, catch-up, permissions) is shared.

## Architecture

- **Shared `launchd` layer (`tempest-core::launchd`)**: Holds the channel label
  prefix (`com.tempest.app` for `CHANNEL=stable`, `com.tempest.app.dev` for dev
  builds), `gui/<uid>` domain resolution, `launchctl print` parsing,
  `kickstart -k`, `bootstrap`, `bootout`, and atomic `0600` XML plist writing.
  Both the phone daemon (`tempest-core::companion`) and Scheduled Work reuse
  this module rather than duplicating `launchctl` handling.
- **Platform trait (`tempest-core::schedule::platform::SchedulerBackend`)**:
  Keeps the OS scheduler behind a small trait (PLAN.md decision 5) so the
  schedule store, CLI, and UI do not know which one is in use.
  `default_scheduler()` returns `LaunchdScheduler` on macOS,
  `SystemdScheduler` (`tempest-core::schedule::systemd`) on Linux, and
  `NoopScheduler` elsewhere and in UI harness tests (`live = false`).
  `SCHEDULER_NAME` ("launchd" or "systemd") names it in the UI and CLI. The JSON field is
  still `launchdLabel` on both: it is an external contract.
- **No resident process**: Each enabled schedule is a per-user LaunchAgent
  plist at `~/Library/LaunchAgents/<channel-prefix>.schedule.<id>.plist` whose
  `ProgramArguments` invoke:

  ```
  <tempest> schedule run <id> --scheduled
  ```

  at the schedule's `StartCalendarInterval` times. Disabling or deleting a
  schedule boots it out (`launchctl bootout`) and removes the plist.

## Linux: `systemd --user` timers

`SystemdScheduler` mirrors `LaunchdScheduler` step for step:

- **Units**: `~/.config/systemd/user/<label>.service` and `<label>.timer`
  (`$XDG_CONFIG_HOME` respected), where `<label>` is the same channel label
  the plist would have. Written atomically with `0600`, like plists.
  - The service is `Type=oneshot`, `ExecStart=` the same argv (each argument
    double-quoted, `%` and `$` doubled so systemd passes them through),
    `Environment=` lines from `plist_environment` (so the same rule: only
    non-default `TEMPEST_CONFIG_DIR` / `TEMPEST_HC_SESSION`, never secrets),
    and stdout/stderr `append:` to `schedules/logs/<id>.log`.
  - `KillMode=process`: a run may start herdr-core, which hosts the agent's
    terminal and must outlive the oneshot. herdr-core (0.1.18) already moves
    its server into a transient unit of its own (`hc-serve-*.service`), so
    this is a guard: with the default `control-group`, anything a run starts
    that stays in the service's cgroup is killed when the run ends.
  - The timer has one `OnCalendar=` per calendar dictionary, in local time.
    launchd fires when `Day` **or** `Weekday` matches, while one systemd
    expression requires both, so a dictionary with both becomes two
    `OnCalendar=` lines (`on_calendar`). Weekday `0` and `7` are both `Sun`.
    `AccuracySec=1s` keeps the firing time well inside the 120 s catch-up
    threshold.
- **Catch-up**: `Persistent=true` fires once at the next start of the user
  manager (login) for slots missed while the machine was off; systemd also
  fires once on resume for slots elapsed during suspend. `tempest schedule run
  --scheduled` then classifies the run with the same `decide_catch_up` logic
  as on macOS.
  - The stamp that `Persistent=` keeps
    (`~/.local/share/systemd/timers/stamp-<timer>`) would make a timer that is
    stopped and started again fire at once for every slot it was stopped
    through: a resumed pause, or an edit moving the time. `install` therefore
    removes the stamp between `daemon-reload` and `enable --now`, and
    `uninstall` removes it too. Install only happens on a user action, so no
    real catch-up is lost.
- **Install**: snapshot both unit files (an unreadable file aborts), `show`
  the timer (an error aborts before anything changes), `disable --now` it if
  it was enabled or active, write both files, `daemon-reload`, forget the
  stamp, `enable --now <label>.timer`. Any failure after the snapshot puts the
  old files back (or removes new ones), reloads, and re-enables the old timer
  if it was in force, reporting rollback failures alongside the first error.
- **Uninstall**: snapshot, `show`, `disable --now`, remove the timer then the
  service (a failed unlink restores the files and re-enables the timer),
  then a best-effort `daemon-reload`.
- **Status**: `systemctl --user show` of the timer and service. `loaded` is
  "timer enabled or active"; `state` is `running` while the service runs,
  else the timer's `SubState` (`waiting`, `elapsed`, ...); `last_exit` is the
  service's `ExecMainStatus` once it has run. `list_installed` reads
  `<prefix>*.timer` from the units directory.
- **Only while logged in**: like LaunchAgents, user timers run only while the
  user's systemd manager is up (a login session), unless the user turns on
  lingering (`loginctl enable-linger`). Tempest does not do that for them.
- **Failure notifications**: `SystemFailureNotifier` uses `notify-send`
  (best effort; the user manager normally has the session bus).
- **Tests**: `SystemdScheduler::custom(dir, prefix, false)` writes units in a
  scratch directory and never runs `systemctl`; `with_ops` injects a fake
  `SystemctlOps` for the rollback tests. One test installs a real every-minute
  timer, waits for it to fire and removes it, only with
  `TEMPEST_TEST_SYSTEMD=1`.

## Channel Separation & Isolation

- **Stable channel**: labels `com.tempest.app.schedule.<id>`, data directory
  `~/.config/tempest`, herdr-core session `tempest`.
- **Dev channel**: labels `com.tempest.app.dev.schedule.<id>`, data directory
  `~/.config/tempest3-dev`, herdr-core session `tempest3-dev`.
- `LaunchdScheduler::ensure_owned_label` (and the same check in
  `SystemdScheduler`) refuses any label outside the backend's own channel
  prefix (and rejects path separators or `..`), so a development build can
  never inspect, modify, or boot out a released channel's schedules.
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
- `schedules/logs/<id>.log`: LaunchAgent (or systemd service) stdout/stderr target.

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
   `outcome = failed` in history and posts a best-effort notification via
   `osascript` on macOS or `notify-send` on Linux (suppressed when
   `TEMPEST_NO_NOTIFY=1`).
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

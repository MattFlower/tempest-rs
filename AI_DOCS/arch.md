# Architecture checks and the Gardener

`tempest arch` tracks dependencies between repository-owned modules. The policy lives in
`.tempest/architecture.toml`. The baseline in `.tempest/ratchet.json` records specific existing
violations. Both belong in Git. Source analysis and the Gardener run in `tempest-core`, without
the app or a terminal session.

## Establishing a baseline

```sh
tempest arch init --deterministic --dry-run --mermaid proposed.mmd
tempest arch init --mermaid architecture.html
tempest arch check --require-tight
```

Init proposes modules from static imports, directory prefixes and 180 days of non-merge
co-change history. Commits touching more than 30 paths contribute no co-change weight.
The deterministic pass uses greedy modularity, recognizes conventional entrypoints and
keeps the allowed dependency directions acyclic. An installed Claude or Codex can refine
names, directions and remediation from compact metadata. Failed refinement keeps the
deterministic result. A dry run prints the policy. A named Mermaid output is written even
during a dry run. Init normally freezes existing exceptions. `--no-freeze` skips that write.

Each `[[modules]]` entry has a name, repository-relative path globs, public entrypoint
globs, allowed module names in `allow_deps`, and a `remediation` sentence to show contributors.
Set `verify_cmd` to the repository's normal build and test command before gardening.

## Checking and moving code

`arch check` reports forbidden module edges, imports bypassing an entrypoint, and new or
growing file or module cycles. `--base REV` compares the current tree with that revision's
ratchet. Editing the ticket's ratchet cannot grandfather its own violation.
`arch ratchet --tighten` removes obsolete allowances or reduces cycle budgets.
`arch ratchet --freeze` deliberately accepts the current debt.

Change Review adds new violations to **Fix**, together with the import location and remediation.
Verified written intent or a verified alternative reading can put one under **Ask first**.
The checker cannot overrule a measured violation's existence or cause. See `change-review.md`.

`arch move FROM TO --dry-run` previews a file move and import rewrites. Omit `--dry-run` to
apply it. Paths are worktree-relative. The graph resolves Rust Cargo targets, module declarations
and use paths, plus static JavaScript and TypeScript imports, exports, literal dynamic imports
and TypeScript aliases. Runtime-generated module paths require separate verification.

## Picking a candidate

`arch scan --json` returns evidence, source hashes and a reference checklist for each candidate.
`--witness` also runs offline Cargo checks for compiler-confirmed unused declarations.
The default churn window is 90 days. Three signals enter the queue.

- **DeleteDead** finds unreachable internal files or unused internal declarations. Roots and test
  entrypoints are protected. Qualified imports, aliases and barrel re-exports contribute reference sites.
- **BreakRatchetEdge** selects a live legacy dependency or a two- or three-member cycle touching
  the top churn quartile.
- **ExtractSharedContract** requires files in different modules, four shared non-bulk commits,
  co-change Jaccard similarity of at least 0.35 and no existing legal public contract between them.

Ranking multiplies recent commits by the signal weight (3, 2 or 1 respectively) and divides by
caller fan-out, with a minimum divisor of one. Stable IDs break ties.

## Running and reviewing a garden

```sh
tempest arch garden --dry-run --max-candidates 3
tempest arch garden --max-candidates 1 --json
```

The preview scans a temporary clean trunk checkout without calling an agent. A live run asks read-only
Claude about written intent, public or wire contracts, the proposed edit and evidence of shared
logic. Quoted text must occur within 15 lines of its citation. A commit-message citation uses
`git:<full-sha>` from the five recent commits touching the candidate. Coincidental or empty
proposals, verified intentional structures, and deferred public-contract or oversized plans go
into `.tempest/arch-cooldown.json` under their content hash so sweeps move on until the files change.

The Gardener in `tempest-core` scans and edits local Git worktrees at a pinned trunk commit
(`origin/HEAD`, then local `main`, `master`, or `HEAD`). The core host-worktree API takes a
host runner. Its production SSH transport and load measurements live above core in
`tempest-control`; the local Gardener does not request remote placement. The default
cap is two open gardening worktrees. Codex runs headless at high effort with workspace-write
access. Its packet includes the proposed move, source references and module remediation.
The run produces no agent completion notification.

1. Count non-mechanical files (default limit eight). Check existing tests and assertions,
   skips and public exports. Policy and ratchet edits are reserved for Tempest.
2. Check the specific target. The selected legacy edge or cycle must disappear, the dead
   declaration or file must be removed, or both co-changing sites must acquire a common legal entrypoint.
3. Reject new boundary or cycle debt, growing outgoing module fan-out, aggregate complexity
   growth across changed files and a new function complexity spike above 15.
4. Execute the pinned verification command. A Cargo workspace falls back to `cargo test --workspace`,
   and a package with a test script falls back to `npm test`. Verification has a 30-minute limit and must leave the source diff intact.
5. Run Change Review with both Claude and Codex. Both reviews must complete. A **Fix** triggers
   one narrow builder turn, a fresh pass through all four deterministic gates and a second review.
   A remaining **Fix** or serious **Ask first** discards the worktree. Limited and unrated
   **Ask first** notes travel with the result.

There is one correction for an initial Gates 1–4 failure. The post-review recheck gets no
correction. A discarded worktree is removed and its candidate enters cooldown at that HEAD.
A survivor keeps its short title and tightened ratchet. Open its `review.html` to see provenance,
gate results, residual quotations and semantic changes before collapsed hash-verified moves
and path-only import edits. The page shows the exact commands. `tempest arch apply PATH`
commits the reviewed tree, including its tightened ratchet, and fast-forwards the primary
checkout (or `--worktree DEST`) at the reviewed base. `tempest arch dismiss PATH` records a
content-keyed cooldown in the primary checkout. Both commands remove the surviving worktree
and its branch after success and refuse a survivor edited since review.

Run reports and change evidence live under `~/tempest/arch-runs/<run-id>/`. Use `--runs-dir`
to change the destination or `--html-out` for a copy of the latest surviving page. Each report records
every deterministic attempt and Change Review ID. All arch commands accept `--worktree PATH`.

## In the app

The **Architecture** screen (`tempest-panels/src/architecture_view.rs`, wired in
`tempest-app/src/app_view/architecture.rs`) shows these same flows. The `architecture.open` command
opens it from the activity bar, the palette or a repository's context menu. Like Change Reviews, it
covers everything right of the activity bar. It shows the worktree in front. A Gardener worktree
stands for its repository, so choosing one opens its review.

Each job is one call in `tempest_core::arch::workbench` on the background executor, with the CLI's
defaults: the shared parse cache, `~/tempest/arch-runs` for new runs and Tempest's worktree folder.
The view calls them through the `ArchBackend` trait so panel tests can substitute a fake.

- **No policy.** **Bootstrap Architecture** runs `init` as a dry run with a diagram (AI-refined, or
  **Deterministic Only**), noting `init::policy_state` (a digest of the policy and ratchet files, or
  their absence) first. The proposal page draws the Mermaid graph inline, lists the modules parsed
  from an editable TOML editor and shows the legacy counts. Once editing pauses, `init::measure`
  recomputes the counts and diagram for the edited text, and Confirm waits for it, so the baseline
  shown is the one frozen. Only **Confirm & Freeze Ratchet** writes anything. It calls
  `init::adopt`, which parses the edited text, refuses if the policy files are no longer in the
  noted state (another window or terminal wrote them), then writes the text and freezes the debt it
  measures. A failed freeze restores the previous policy. **Propose Again** reopens this flow for a
  configured repository.
- **Dashboard.** `workbench::health` runs `check_workspace` with `require_tight`. Its violations
  are the health list, and `stale_ratchet` shows **Tighten Ratchet**. The counters come from
  `ratchet.json`, and the open Gardener worktrees from `gardener::gardening`. The queue is
  `gardener::queue`: the scan the Gardener itself makes, of a clean checkout of trunk with the
  primary checkout's cooldowns. So a row's candidate id and content hash are the ones a run and a
  **Dismiss** (`gardener::dismiss_candidate`) use, even on a feature worktree with local edits.
  The cap and churn window shown are trunk's policy (`gardener::trunk_policy`), which the Gardener
  uses, falling back to the local policy before it reaches trunk. **Re-scan** (and the refresh
  command) reloads the page in front: the dashboard from whether a policy exists, a survivor's review
  from its worktree. A newer scan always wins over an older
  one, and candidates dismissed on screen stay out of scans that read the cooldown first.
- **Gardener runs.** `gardener::garden_with` is `garden` with an optional single candidate and a
  progress callback (`GardenStage`). The view keeps each run in a process-wide map keyed by the
  repository's primary checkout (whichever worktree started it), which is where the sidebar's
  Gardening rows open the screen. A `GardenSignal` global is bumped when a run starts and ends, so
  every open screen on the repository shows it and refreshes its lists. A single candidate is run
  by its id and content hash, and `garden_with` refuses it if trunk's copy has changed since. Closing the screen does not stop the run. Reopening it shows progress, and the end
  of a run is reported once. A sweep takes as many candidates as there are free slots, but at least
  one. The Gardener reads the policy at trunk, so a policy that was just confirmed must be committed first.
- **Survivors.** The sidebar groups worktrees named `arch-<run id>` (`is_gardener_worktree`,
  no disk access) under **Gardening** with `open/max_open_worktrees`. `AppCore::gardening` reads
  the cap, the Gardener branches checked out (hidden worktrees included, as the Gardener counts
  them) and the receipts off the main thread on every periodic sidebar scan, so runs that end with
  the screen closed, or from the CLI, show up. The review page calls `survivor_details`. It reads
  the receipt and its `run.json` (the receipt records where, so `--runs-dir` runs keep their gates
  and Ask first notes; a report whose run id, base or candidate differ from the receipt is ignored), computes the ratchet delta against the base's `ratchet.json`, and
  classifies the change again against a temporary checkout of the base. When the worktree no
  longer holds the tree the gates passed (`edited`), the page says so instead of showing the gates,
  and offers neither Apply nor Dismiss (`finish_survivor` refuses both, so edits are not lost with
  the worktree) until the edits are undone. Semantic patches are shown first. Verified moves and path-only
  import updates stay collapsed. A move links to its destination line (`ReviewDiff::move_targets`),
  and a deleted file (`ReviewDiff::deleted`) is not linked. **Apply** and **Dismiss** call `finish_survivor`, whose checks (an unedited survivor, an
  unmoved destination) apply as in the CLI. The job holds the screen until it ends and reports
  `SurvivorFinished` even if the screen closed. The app then lets the worktree go
  (`forget_worktree`), closes detached windows of it and moves any other window showing it elsewhere, and shows the outcome as a notice
  when the screen is gone. A refusal stays on screen.

## Evaluating the pipeline

```sh
cargo run --offline -p tempest-core --example arch_eval -- --smoke-self-test
cargo run -p tempest-core --example arch_eval -- --repo REPO --cases cases.json --out results
cargo run --offline -p tempest-core --example arch_eval -- --grade-only --out results
```

A case manifest is a JSON array of objects with `id`, `base` and `kind`. Use `clean_control` or
`intentional_coupling` for Slice A, `historical_refactor` for Slice B (the revision before the fix),
and `active_hotspot` for Slice C. The harness verifies the revision before extracting an archive,
replays up to 200 first-parent commits into a separate repository with churn windows anchored
at the case revision, strips evaluation labels
and detaches the checkout without a remote. Independent judges receive the transformation
claim and patch in the survivor checkout. Long patches include a truncation flag and the full changed-file list. They grade behavior, intent and structural value. Both must agree to award
meaningful-and-preserved credit.

Grade-only replays saved runs, judgments and command traces for the saved manifest (or an explicit `--cases` manifest). Upstream or parent-repository
lookups disqualify a case. The report counts each stage, false PRs among Slice A controls,
regressions among survivors and meaningful-and-preserved precision. The targets are at most
5%, zero and at least 85% respectively. The synthetic smoke test exercises all three slices,
including the narrow fix round and contamination scoring. Real corpus measurements and
human review times require separate runs.

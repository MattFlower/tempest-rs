# Change Review

A review of a worktree's change before a pull request: `tempest review`, and
the MCP tools `start_change_review` / `wait_for_change_review`. This page is
about what is easy to get wrong when changing it. The research behind the
design is in `~/code/accelerate-docs` (code-review notes) and Limitless's
review evals.

## What it is for, and what it must not become

Reviewers want to report something. Left alone they report nitpicks, defects
that were there before the change, and things not in the change at all, and
they rate the same finding differently from run to run. Everything here
exists to stop that reaching the author:

- **Reviewers report facts, never severity.** Each finding carries a
  consequence and a trigger from fixed lists, where the defect comes from, and
  the code that shows it (`change_review/prompt.rs`). Wording a prompt
  differently did not make reviewers rate alike, so they are not asked to rate.
- **Code decides severity and whether a finding is shown**
  (`change_review/decide.rs`): a consequence × trigger table gives the
  severity; a finding not tied to a changed line, pre-existing, minor or about
  style is **withheld**: kept in the report, counted, and not shown unless
  asked for (`--all`).
- **Must fix takes two reviewers.** The only measured gain in the research is
  the union of two independent reviews. A finding both reported, at major or
  worse, with its quoted code found in the file, is Must fix. One reviewer's
  word is Worth a look, at most five (`MAX_UNCONFIRMED`); the rest are
  withheld as unconfirmed.
- **An empty report is a normal answer**, and the prompt, the report and the
  instructions to agents all say so.

Do not add: a severity field for reviewers to fill in, majority voting among
more reviewers, running code as a filter on findings, or deleting a finding
that fails a check (demote it; the research found each of the first three made
results worse, and deletion costs recall).

## The parts

- `tempest-core/src/change_review/`: no UI, no herdr-core.
  - `scope.rs`: what changed since the merge base with trunk (committed or
    not), by changed line. Rules (`CLAUDE.md`, `AGENTS.md`) are read from the
    **base** commit, so a change cannot write the rule it is judged by.
  - `prompt.rs`: the reviewers' prompt and the pairing prompt.
  - `decide.rs`: severity, scope and evidence checks, pairing, tiers.
  - `mod.rs`: `run_review` runs two reviewers in parallel through the headless
    runner Code Review's guides use (`pr/understanding.rs`), then a pairing
    call (falling back to text similarity), and saves the report under
    `change-reviews/<id>.json` in the data directory, readable by the user
    only.
- `tempest-control/src/review.rs`: what agents are offered. `run` (the
  installed agents, the user's settings and Keychain), `report_json`, the two
  MCP tools and the instruction text.
- `tempest-app/src/app_view/change_review.rs`: the commands Review Changes
  and Show Last Change Review. The review runs on a background thread; the
  report is written as Markdown (`change_review/page.rs`) beside the saved
  report and opened in the Markdown viewer if its worktree is still the one in
  front. One review per worktree at a time, across windows. No request is
  passed (the app does not know what the change was for), so missing
  requirements are not looked for from here.

## Reviewers

Claude and Codex when both are installed, else the one there is, twice.
Antigravity reviews only when named (`--agent antigravity`): headless, it is
started with `--print` alone and has no read-only mode, so on an installation
set to accept edits it could change the files under review. Claude runs in
plan mode and Codex in a read-only sandbox.

Reviewers never see the conversation that wrote the change, only the diff,
the base's rules and the request.

## The setting

`changeReview` in `config.json` (`ChangeReviewMode`), Settings → Agents →
Change Review. Unset means `whenAsked`.

| Value | Tools listed | Instructions |
|-------|--------------|--------------|
| `off` | no | none |
| `whenAsked` | yes | run it when the user asks; never unasked |
| `always` | yes | run it before opening a pull request |

The setting changes what agents are *told*; nothing blocks `gh pr create`.
It is read when an agent's MCP server starts, so it applies to agents started
afterwards. `tempest review` in a terminal works whatever it says: that is the
user's own command. With every other MCP tool switched off, the server is
still registered for an agent unless Change Review is off too
(`agents.rs`, `mcp()`).

Not offered on SSH hosts: the reviewers and the repository are on the Mac.

## Why two tools

A review takes minutes; an MCP client gives a tool call about one (Codex 60
seconds, Antigravity three minutes). `start_change_review` returns at once
with an id; `wait_for_change_review` blocks for at most 50 seconds and answers
`running` until the review is done. The review runs on a thread of the MCP
server (`Reviews` in `review.rs`), which lives as long as the agent's session:
a review does not outlive the session that asked for it, but a finished
report is on disk and `wait_for_change_review` reads it from there under any
server. A worktree has one review running at a time.

What agents get back leaves out withheld findings *and* the reviewers' own
summaries, which may mention them: an agent shown a minor finding tends to
act on it.

## Testing

Stand-in agents are shell scripts on a scratch search path
(`change_review/tests.rs`, and `review_in_scratch` in `tempest-control`'s
`cli.rs`); the MCP tools are tested with a stand-in runner (`review.rs`). For
a real run without touching real data:

```sh
TEMPEST_CONFIG_DIR=<scratch> TEMPEST_KEYCHAIN_SERVICE=tempest3-review-scratch \
  ./target/debug/tempest review --request-file request.txt
```

## Measuring it

`crates/tempest-core/examples/review_eval.rs` runs Change Review on changes
whose defects are known and prints what the author would have been shown
(grading is `change_review/eval.rs`). Run it before and after any change to
the prompt, the severity table, the cap or the tiers, and decide by the
numbers:

```sh
cargo run --release -p tempest-core --example review_eval -- \
    --cases ~/code/limitless/evals/review/cases.json --repo ~/code/limitless \
    --out <scratch dir> --split dev --jobs 2
```

- **Cases** are Limitless's review cases: a base and head commit, the request,
  and for `real` cases the adjudicated defects (file and line range). A finding
  is a defect when it names the same file and a line within five of the
  defect's. `evals/change-review/tempest-cases.json` holds a few merged
  Tempest pull requests, unaudited: use them to see how much is shown, not to
  count false blocks.
- **Held-out cases are never loaded.** They exist to check a decision once,
  and anything tuned on them stops being a check. Decide on `--split dev`.
- **What it reports:** required defects under Must fix, shown at all, and
  reported at all (the gaps are what pairing and the filter cost); on clean
  changes, reviews with a Must fix (false blocks) and findings shown per
  review; with `--repeats N`, how often the same defect got the same severity.
- **Each case runs in a scratch repository** made from its two commits alone,
  with `evals/` removed, so reviewers cannot read the answers or the commits
  that later fixed the defects.
- **Cost:** every review is two real agent runs of several minutes. `--limit`
  and `--ids` keep a run small; reports are saved as they finish, so a stopped
  run resumes, and `--grade-only` regrades what is saved without running
  anything. The whole dev split is 49 cases.

## Not built yet

Re-review of only the fix, actions on a finding in the app (open its line,
send it to an agent), a request for reviews started in the app, SSH hosts,
Jujutsu workspaces without a colocated git repository.

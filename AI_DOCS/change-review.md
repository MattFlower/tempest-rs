# Change Review

A review of a worktree's change before a pull request: `tempest review`, and
the MCP tools `start_change_review` / `wait_for_change_review`. This page is
about what is easy to get wrong when changing it. The research behind the
design is in the research repository (`MattFlower/agentic-dev-research`, once
named accelerate-docs): `research/automated-code-review` for the sources, and
`research/change-review-measurement` for what was measured here, with a table
of which source each decision came from. Limitless's review evals are the
cases it was measured on.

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
- **The report is made to be fixed unread.** The owner hands it to an agent.
  Two things go wrong then: a fix undoes something written that way on
  purpose, and fixes for what the change did not cause make the change grow.
  So what passes the rules above is **checked** by a third run
  (`prompt::check_prompt`), which answers three questions of fact about each
  finding: does it hold, did this change cause it, and does anything written
  (a comment, a test asserting that very behaviour, the docs or rules, the
  request) say the behaviour is meant, quoted with its place.
  `decide::settle` places the finding from those answers; the checker's own
  `hand_off` is not read.
  - **Fix**: holds, caused by the change, nothing written against it.
  - **Ask first**: holds and caused by the change, but something written says
    it is meant, or (a second question, `prompt::reading_prompt`, asked only
    of what would otherwise be fixed) it is a defect only under one reading
    of the request where another reading, under which the code is right, is
    defensible. The passage and the other reading are shown. The quotation goes to the owner; agents are told to change
    nothing. The quotation is looked up where the checker says it is
    (`Sources::verify_citation`, sharing the exact matcher and lookup path with
    `Sources::has_quote`) and the report records informational provenance
    (`CitationProvenance`: `request`, `base`, `base_removed`, `reviewed_only`,
    `diff_span`, `base_unavailable`, `unavailable`, `unverified`) for both
    intent quotations and alternative-reading passages:
    - **Ordered ellipsis matching & short qualifiers:** Quotations using `...`
      or `…` require at least one substantial fragment (`>= 12` characters,
      preserving legacy substring matching so passages starting after `\n` in a
      raw string literal still match) and *every* nonempty fragment in order
      without overlap. Short fragments (`< 12` characters, such as `Never` or
      `not`) enforce word/grapheme boundaries for spaced scripts (so `not` is
      not matched inside `nothing`, `cannot`, or `not_found`, while preserving
      normal punctuation, Markdown emphasis like `_not_`, comment
      normalization, and unspaced scripts like CJK). Architecture citations
      keep `architecture::verified`'s own doc/comment matcher unchanged.
    - **Independent versions, hunk boundaries, and partial sources:** Worktree
      file contents and each diff hunk (`@@`-delimited) are searched
      independently so matches never stitch incompatible versions or cross hunk
      boundaries (including in the oversized-file `reviewed_match` fallback),
      while preserving removed-line evidence (`base_removed`) and legitimate
      within-hunk contiguous `diff_span` matches. When only partial diff rows
      could be inspected (such as an oversized file exceeding the read cap),
      positive hits in visible rows are kept and misses report `unavailable`
      rather than `unverified`, preserving the distinction from missing files,
      fully inspected deleted text files (`unverified` on miss), and deleted
      binary files (`unavailable`).
    - **Request vs file source labels:** Bare `request` and request-prefixed
      labels (`request (paragraph 2)`, `request: ...`, `request, ...`) are
      reserved exclusively for the owner's review request; a repository root
      file literally named `request` must be cited explicitly as `./request:12`
      (or `./request`). Neither side silently searches the other on a miss.
    - **Informational provenance & safety boundaries:** It accounts
      conservatively for removed lines, renamed or moved text, and unavailable
      base git data, never claims authorship from a path comparison, and keeps
      the plain-file worktree boundary (never following external paths,
      symlinks, or `.git` paths). Provenance only informs the owner; it never
      moves a finding or grants automatic Fix permission. Older saved reports
      without provenance fields still render cleanly.
    The third way in: the code that is wrong is **older than the change, and
    the change adds a new way to reach it** (`Cause::NewPath`: a new command
    that feeds an old unredacted sink). Whether that is the change's defect
    is a policy, not a fact: the cases' own review counts it as one, and
    independent judges called the same shape pre-existing. Fixing it means
    changing code the change did not write, so the owner decides.
  - **Follow-up**: holds, and the same input reached the same result before
    the change, with nothing written saying it is meant. See below.
  - **Withheld**: does not hold or could not be confirmed (`unconfirmed`),
    or is older and meant (`pre_existing`).
- **The checker can withhold only on something written.** Its opinion that a
  behaviour is reasonable is not an intent, and the prompt says so. Measured,
  that is what kept it from dropping real defects.
- **Claude checks** when installed, else the first reviewer. Measured, Codex
  is the better finder and Claude the better checker (below).
- **A finding the check did not answer stays under Fix, marked not checked**,
  with a note; of those, one reviewer's word is listed five times at most
  (`MAX_UNCONFIRMED`). At most 40 findings are checked, eight to a run, the
  runs at once, and eight more that may be follow-ups. An answer, to the
  check or to the reading question, about a finding that run was not given
  is a slip and is dropped.
- Two reviewers finding the same thing no longer decides where it goes, only
  the order: it comes first, and the report says who found it.
- **An empty report is a normal answer**, and the prompt, the report and the
  instructions to agents all say so.

Do not add: a severity field for reviewers to fill in, majority voting among
more reviewers, running code as a filter on findings, deleting a finding
that fails a check (demote it; the research found each of the first three made
results worse, and deletion costs recall), or a way for the checker to
withhold a finding without quoting something written.

## Follow-ups

Real problems the change did not cause (`Tier::FollowUp`,
`change_review/follow_ups.rs`). The user says what becomes of each: a new
session, a ticket, a fix here, or nothing. Easy to get wrong:

- **They never hold up the change.** Ask first is "decide before the pull
  request"; a follow-up can wait. A new way to reach old code
  (`Cause::NewPath`) is therefore Ask first and not a follow-up: the change
  ships that exposure.
- **Only what was checked is offered.** Findings of major severity that the
  rules withhold as pre-existing, out of scope or beside the change get a
  check too (`MAX_FOLLOW_UPS_CHECKED`); unanswered, they stay withheld, and
  a note says so when that check did not finish. Only as many are taken as
  can be matched against past decisions with what is under Fix, so that
  nothing checked has missed that match. If the checker says the change
  caused one after all, it goes to Ask first, since the rules and the
  checker disagree, and the report says that rather than citing a quotation.
  Minor findings are not offered: they are mostly the change's own.
- **Agents are told only its name** until the user chooses
  (`followUps` in `report_json`, title and file on one line;
  `handle_follow_up` gives the rest). An agent shown a problem tends to fix
  it. A ticket body has each part escaped whole and a session prompt quotes
  every line (a bare carriage return counts as one), so a reviewer's text
  cannot add structure or instructions outside the quotation.
- **A choice is remembered**, one file each in `change-review-follow-ups/`,
  by repository (the main checkout's path, so all its worktrees share it). Before
  the check the pairing prompt is asked which findings are ones already
  decided. Those are checked last, so that they do not use up the follow-up
  checks, and are withheld as `already_decided`. Reviewers
  word one problem differently each time, so nothing simpler matches; a wrong
  match hides a real problem, which is why they are counted and not dropped.
- **Tempest does not file the ticket; the agent does**, told where: the
  repository's issue tracker (Linear or ptrack) when it has a team key in its
  settings, else GitHub. Many
  follow-ups are possible leaks, so for a security finding the agent is told
  to ask again before filing one that others can read (marked security, or a
  secret or private data leak). A fix here is remembered only once the agent
  names its commit, so a session that stops first does not hide it.
- **An older problem is withheld as meant** only when the quotation that
  says so is found; otherwise it is offered.

Not measured yet. Of the 46 findings judged that used to be withheld as
pre-existing, 12 were real, 29 judgement calls and 5 wrong, so about one in
four is clearly worth doing.

## Re-review

A review of a change that has a saved review is a **re-review**
(`change_review/rereview.rs`). A second whole review words everything
differently, so it surfaces fresh small findings all over the change, the
agent fixes those too, and the change grows each round, for the minutes and
money of the first review again. Easy to get wrong:

- **What a review was of is a git tree, not a commit.** A review covers
  uncommitted work, so `scope::reviewed_tree` writes the tracked files as
  they are on disk into the repository as a tree, through an index of its
  own (`GIT_INDEX_FILE`), and the report keeps its id (`reviewedTree`). The
  user's index, branches and stashes are not touched. Nothing refers to the
  tree, so git prunes it in time (two weeks by default); then the next review
  is of the whole change. The saved snapshot (`snapshot.rs`) is not used for
  this: it is capped and skips clean-filtered files.
- **New findings come only from the edit.** Reviewers and the focused pass
  are given the diff from that tree to the worktree
  (`prompt::rereview_prompt`, `focused_fix_prompt`), with the whole change to
  read as context. The prompt is not relied on: `assess` is given the edit
  as the change (`ChangeScope::since`), so a finding must be tied to a line
  the edit touched, and one reviewer's to a line it wrote, exactly as in a
  whole review. What is not is withheld as `outside_fix` whatever else is
  true of it, and is **not** offered as a follow-up: the follow-up check
  would send it to Ask first when the checker says the change caused it,
  which is the second opinion on reviewed lines this exists to stop.
  A fix that broke something is a finding like any other and goes through
  the check, the reading and the harm questions; the reading and harm
  prompts still describe the whole change, as measured.
- **A line of the edit named as the cause is not proof the edit caused it.**
  `assess` checks where the named line is, not that it causes anything, so a
  reviewer can restate an old concern against a line the fix happened to
  touch (the focused pass did, three times, in the first real run). So in a
  re-review the check prompt has a fourth question (`CHECK_SINCE`,
  `since_review`): would the problem be there if the edit were undone? An
  answer of `there_before` is a withholding, so it takes a quotation: the
  lines of the file **as it was reviewed** that do it, found in
  `git show <tree>:<path>` (`rereview::was_reviewed`). Then the finding is
  withheld as `outside_fix`. Without the quotation found, it is placed as if
  the question had not been asked. A finding the checker dates before the
  whole change (`cause: before`) is still a follow-up. The first three
  questions keep their measured wording; the fourth is unmeasured.
- **Earlier findings are obligations.** Each one the earlier review put under
  Fix or Ask first is carried into the new report (`Finding::carried`) in the
  tier it had, with its check, and an answer: `resolved`, `still_present`,
  `cannot_tell`, or `unchanged`. The checker is asked from the code
  (`prompt::standing_prompt`, at the check's model and effort, while the
  reviewers run). **That the flagged lines changed is never an answer:** on
  Reval's revision histories that proxy called 73% of still-present concerns
  resolved (arXiv 2611.23275).
- **`resolved` is a withholding, so it takes a quotation.** The checker must
  quote the code that now prevents the problem (or a line the edit removed),
  and it must be found where it says (`Sources::has_quote` over the edit).
  Otherwise the finding stays where it was as `cannot_tell`; so does one the
  checker did not answer for, and a note says so. A resolved finding is
  demoted, not deleted: withheld as `resolved`, counted, named on the page.
- **A finding whose file the edit did not touch is not asked about**
  (`unchanged`). It stays open. If the agent fixed it in another file it is
  still listed, and the instructions tell the agent to say so to the user
  and change nothing more. File, not line: a fix is rarely on the flagged
  line. Asking about every finding on every round would be the alternative.
- **Follow-ups are carried as they were**, never re-asked, so the newest
  report still lists what the user has to choose for. One chosen for since
  (under any earlier review's id; matched by its words, which carrying keeps)
  is withheld as already decided. What the earlier review withheld is not
  carried. Architecture findings are made afresh from the graph each time,
  and matched to the earlier ones by title and file.
- **The whole change is reviewed, and the report says why**
  (`Round::full_because`), when there is no earlier review of the worktree,
  the earlier one recorded no tree, the merge base differs, the commit it was
  of is not `HEAD` or an ancestor (a rebase, an amended commit), the tree is
  gone, or it was asked for (`tempest review --full`, `full` on
  `start_change_review`). The app's Review Changes has no way to ask yet.
- **With nothing edited since, no agent runs.** The earlier findings are
  carried as they were and a note says so.
- **A re-review with no request uses the earlier review's**: it is the same
  change. The app passes none.
- **Each report records its round** (`ReviewReport::round`): the round's
  number, the review it follows, files and lines the edit added and removed,
  earlier findings resolved and still open, new findings under Fix and Ask
  first. The report's own additions and deletions are still the whole
  change's. Read down a chain of reports, this is how much fixing grew the
  change; nothing collects it yet.

What a re-review runs: the two reviewers and (with Codex) the focused pass,
each on the edit alone; the pairing call only if both report something; one
checker run per eight earlier findings in edited files; then the check, the
reading and the harm questions for the new findings alone. Models and effort
are as pinned. It was not made one reviewer: the reviewers were measured as
a pair, and there are no fix rounds to measure another arrangement on.

One real run (2026-12-17, Claude and Codex, a 28-line change and a 3-line
fix that left some findings open and broke `tail(path, 0)`): the first
review took 143 s; the re-review 162 s and, run again, 335 s. All twelve
earlier findings were answered rightly (5 resolved, 7 still present) and the
fix's own defect was found both times. So on a small change a re-review is
**not** cheaper: every agent run has a floor of a minute or two whatever it
is shown, and the re-review adds the standing check. What it saves grows
with the change, and is unmeasured. In the first of those runs the focused
pass, which was not yet told what the earlier review had found, reported
three earlier findings again in other words; told, it reported none.

Not measured otherwise. The eval cases have no fix rounds, so how often
`resolved` is wrong, how often a fix's own defect is found from the edit
alone, and what a re-review costs beside a whole review are all unknown. A
reviewer may still report an earlier finding again in other words when the
edit rewrote its lines (it is told what is known and asked not to); the two
are not merged.

## The parts

- `tempest-core/src/change_review/`: no UI, no herdr-core.
  - `scope.rs`: what changed since the merge base with trunk (committed or
    not), by changed line. Rules (`CLAUDE.md`, `AGENTS.md`) are read from the
    **base** commit, so a change cannot write the rule it is judged by.
  - `second_opinion.rs`: opt-in shadow trial that asks `gpt-6.1-terra`
    (medium) independently about eligible focused Follow-ups in newly added
    tracked files after normal settlement, logging metadata only to
    `change-review-second-opinion.jsonl`.
  - `prompt.rs`: the reviewers' prompt, the pairing prompt and the check's.
  - `decide.rs`: severity, scope and evidence checks, pairing, and where a
    checked finding goes.
  - `rereview.rs`: the earlier review a review follows, what it left owing,
    and what the round did ("Re-review" above).
  - `mod.rs`: `run_review` runs two reviewers in parallel through the headless
    runner Code Review's guides use (`pr/understanding.rs`), then a pairing
    call (falling back to text similarity), then the check, and saves the
    report under
    `change-reviews/<id>.json` in the data directory, readable by the user
    only.
- `tempest-control/src/review.rs`: what agents are offered. `run` (the
  installed agents, the user's settings and Keychain), `report_json`, the three
  MCP tools and the instruction text.
- `tempest-app/src/app_view/change_review.rs`: the commands Review Changes
  and Show Last Change Review. The review runs on a background thread; the
  report is written as Markdown (`change_review/page.rs`) beside the saved
  report and opened in the Markdown viewer if its worktree is still the one in
  front. One review per worktree at a time, across windows. No request is
  passed (the app does not know what the change was for), so missing
  requirements are not looked for from here.

## Reviewers

Beside the two reviewers, **where Codex is one of them, Codex makes a
focused pass** (`prompt::focused_prompt`): find each filter the change adds
or alters and construct inputs that get past it; find each output path and
check whether it skips a filter other paths apply. It is given no diff and
no request. General review, by every reviewer measured, missed those defects
(a secret in another form, text cut before it is filtered, a new output that
skips redaction); this pass, by Codex, found five of eight that nobody had
found, and by Claude none, which is why only Codex runs it. Its findings
join Codex's own (so the other reviewer's can pair with them), are rated
major whatever the input takes (`RawFinding::focused`), must still be tied
to the change, and go through the check like any other. It may repeat a
finding Codex's general review also made; the two are not merged.

Claude and Codex when both are installed, else the one there is, twice.
Antigravity reviews only when named (`--agent antigravity`): headless, it
runs in its plan mode with a short list of shell commands allowed, and `git`
is one of them, so it is not held to reading the way the others are. Claude
runs in plan mode and Codex in a read-only sandbox. The checker runs the
same way as a reviewer.

Each stage's model and effort are pinned (`settings.rs`), never the user's
own defaults: Claude reviews, checks, pairs and asks the reading question
on Opus at `high`, and asks the harm question on Haiku at `high`; Codex
runs `gpt-6.2-astra` at `medium`, whatever the user's `~/.codex/config.toml`
names. Models are named
by id, because an alias such as `haiku` can be pointed elsewhere in the
user's settings. Why these: "Models and effort" below.

Every Codex run of a review, a replayed stage and the second opinion
included, uses neither the user's saved memories nor Codex's session history
(`-c features.memories=false` and `--ephemeral`, added in `settings.rs`).
With `memories = true` in `~/.codex/config.toml`, a reviewer is told about
`~/.codex/memories` and searches it, so what it reads would depend on whose
machine it runs on; and a saved review session can become input to later
memories. This is for repeatable reviews: no result was seen to change
because of a memory (2026-12-26). `--no-read-memories` does the same, but an
older Codex may reject a flag it does not know. PR understanding shares
`agent_invocation` and gets neither option from it.

Reviewers never see the conversation that wrote the change, only the diff,
the base's rules and the request.

## The setting

`changeReview` in `config.json` (`ChangeReviewMode`), Settings → Agents →
Change Review. Unset means `whenAsked`.

| Value | Tools & command offered | Instructions |
|-------|-------------------------|--------------|
| `off` | no | none |
| `whenAsked` | yes | run it when the user asks; never unasked |
| `always` | yes | run it before opening a pull request |

The setting changes what agents are *told*; nothing blocks `gh pr create`.
It is read when an agent's MCP server starts (and when the agent tab is
launched for Antigravity and Pi), so it applies to agents started afterwards.
`tempest review` in a terminal works whatever it says: that is the user's own
command. With every other MCP tool switched off, the server is still registered
for an agent unless Change Review is off too (`agents.rs`, `mcp()`).

### On SSH hosts

A review asked for by an agent on a host runs on that host, in the `tempest
mcp` (or `tempest review`) of its helpers: the repository is there, and the
reviewers are the Claude and Codex installed there, signed in as they are
there. Nothing of it goes through the Mac.

- **The setting** is the Mac's. It travels as `TEMPEST_CHANGE_REVIEW` (`off`,
  `whenAsked`, `always`) in the environment of the agent or shell tab, as
  `TEMPEST_MCP_TOOLS` does. Missing or not understood, it is `off`
  (`agents::host_change_review`): a host never offers what the Mac did not
  say. An agent launched from the host by another gets the same value.
- **Keys** (`review::HostKeys`): with **Send Keychain keys to agents** on, the
  calling agent was given its own kind's variables. `tempest` keeps them in
  memory before it takes them out of its environment, and gives them to
  reviewer and checker runs of that same kind only. So a Claude that is signed
  in only by a forwarded `CLAUDE_CODE_OAUTH_TOKEN` can review when Claude
  asked, and not when Codex did. A `config.json` on the host cannot widen that:
  the lists of names in it are not used there (`HostKeys::name_in`).
- **Reviewers that are installed but not signed in** are therefore ordinary
  there: the other one's review stands, and it checks too. Claude is the
  checker wherever it is installed (`choose_checker`), so without that every
  finding would come back unchecked. Here and on the Mac alike, a reviewer that
  finished takes over when the checker failed its own review, or when it was
  not a reviewer (`--agent codex`) and answers nothing at all. A note says so,
  and `checker` names whoever did answer. A checker that finished its review
  and then fails a check is not replaced: that is a slow or broken step, not an
  agent out of reach.
- **Reports** are under `~/.local/share/tempest/change-reviews/` on the host
  and are not copied to the Mac. `tempest review show` on the host reads them.
- **`worktree`**, and `--worktree` of `tempest review`, may be given as
  `ssh://<this machine>/path`, as the other tools and `TEMPEST_WORKTREE_PATH`
  name it (`review::worktree_here`). Another machine's is refused.
- **What a reviewer does not get** is the calling terminal's
  `TEMPEST_BROWSER_TOKEN`: it is taken out for every headless run
  (`understanding::STRIPPED_ENV`), as it is for an agent launched from a host.
- **Follow-ups**: a worktree cannot be made from a host, so `session` gives the
  prompt for the user to start one with; and which tracker a repository's
  tickets go to is in the Mac's settings, so `ticket` has the agent ask the
  user and never takes GitHub for granted. Settings the host has itself for the
  repository are not looked at: they may name a team it has since left.
- The app's own **Review Changes** and **Show Last Change Review** are still
  not offered for host folders (`app_view/hosts.rs`, `LOCAL_ONLY`).

## Invoking via `/tempest:change-review`

When Change Review is not `off`, on this Mac or on an SSH host, Tempest exposes a command so users can trigger the exact same agent-driven
change review without typing a prose prompt, without touching any agent's
user-level config (`~/.claude`, `~/.codex`, `~/.gemini`, `~/.pi`):

- **Claude Code:** `tempest mcp` advertises the MCP `prompts` capability
  (`prompts/list` / `prompts/get` with prompt name `change-review` and an
  optional `request` argument). Claude Code mounts server prompts as
  `/<server>:<prompt>`, so `/tempest:change-review [optional note]` appears
  natively in Claude Code's slash-command picker (including `--resume` and
  `--teleport`) with no extra flags or plugin files.
- **Antigravity (`agy`):** Tempest writes a private per-session plugin at
  `.agents/plugins/tempest/{plugin.json,skills/change-review/SKILL.md}` inside
  the injected `--add-dir` directory. Antigravity namespaces plugin skills as
  `/tempest:change-review` in its `/` picker (matching both `/tempest` and
  `/change-review`). The skill's `description` explicitly instructs Antigravity
  to activate it only when invoked or asked, so it does not auto-trigger in
  `whenAsked` mode.
- **Pi:** When Change Review is enabled, Tempest loads a dedicated
  content-hashed extension (`pi-change-review-<hash>.ts`, mode `0600`; on an SSH
  host written under `~/.local/share/tempest/runtime/`) via a second `-e` flag
  (separate from `pi-tempest-extension.ts`, so `off` mode and user
  shell/Keychain env vars can never activate or alter it).
  It registers `/tempest:change-review` via `pi.registerCommand`, baking in the
  resolved `tempest` binary path and the `MAX_COMMAND_REQUEST_CHARS` cap. Its
  handler sends a user message (`pi.sendUserMessage`, queued as `followUp` if Pi
  is mid-turn) instructing Pi to use the MCP tools if configured, or run
  `<tempest> review --json --request-file -` otherwise, following the same
  `AGENT_HOW` rules.
- **Codex:** Codex CLI's TUI hard-codes `/` commands (rejecting unknown `/...`
  entries before reaching the model or hooks), has removed `~/.codex/prompts`,
  does not yet surface MCP `prompts/list` in its `/` menu, and has no CLI flag
  or `-c` override to add skill roots without writing into `~/.codex` or
  `~/.agents/skills`. `tempest mcp` still exposes the standard MCP
  `change-review` prompt (ready if Codex adds MCP prompt support) and tells the
  agent in its `initialize` instructions to run Change Review immediately when
  the user writes `tempest:change-review` (without a leading `/`).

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
`cli.rs`). In `tests.rs`, `Agents::review` asks for the whole change, since
most tests review one scratch repository several times; `review_again` asks
as a user does, and is what the re-review tests use; the MCP tools are tested with a stand-in runner (`review.rs`). For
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
- **What it reports:** required defects under Fix, shown at all (Fix or Ask
  first), and reported at all; on clean changes, reviews with anything under
  Fix and findings shown per review; with `--labels`, how much of the Fix
  list is a defect the change brought, how much is no defect, and how many
  such defects are not under Fix; with `--repeats N`, how often the same defect got the same severity.
- **Every run is of the whole change** (`ReviewRequest::full`): the cases
  have no fix rounds, and a repeat must not become a re-review.
- **Each case runs in a scratch repository** made from its two commits alone,
  with `evals/` removed, so reviewers cannot read the answers or the commits
  that later fixed the defects.
- **Cost:** every review is two real agent runs of several minutes. `--limit`
  and `--ids` keep a run small; reports are saved as they finish, so a stopped
  run resumes, and `--grade-only` regrades what is saved without running
  anything. The whole dev split is 49 cases.
- **A finding at no recorded defect is not thereby wrong.** The cases record
  serious defects and few small ones, and a "clean" case is clean of serious
  ones only: read closely, six clean cases held ten real minor defects.
  `--labels FILE` gives the grader judgements made by reading the code
  (`eval::Judgement`: file, lines, verdict, severity, whether the change
  brought it, and the titles of findings known to make that claim). With them
  every finding is counted by what it turned out to be and by where the
  report put it, which keeps apart a finding where there is no defect, a
  small defect rated as a serious one, and a serious one rated too low. A
  finding nobody judged counts as not judged. Several claims often sit on the
  same lines with different verdicts, and then only a judgement that names the
  finding's title settles it: judge findings, not places.
  A judged finding is one of the recorded defects only if its judgement says
  which (`recorded`); a finding nobody judged is still matched by place, and
  the summary says how many were matched each way.
- **Per-required-defect credit evidence (`change_review/eval.rs`):** alongside
  the unchanged historical totals (`foundFix`, `foundShown`, `foundReported`),
  each graded review (`CaseGrade`) and `Summary` records a `credit` breakdown
  (`named`, `locationOnly`, `missed`) at **Fix**, **shown** (Fix or Ask), and
  **reported** (any tier), plus `requiredDefects` listing each required
  defect's `defectIndex`, per-level status and matching finding IDs, and every
  matching finding with its tier and basis (`named` vs `location_fallback`),
  reusing `eval::defect_match_basis` / `eval::is_defect` in all paths. Each
  required defect is counted once per level, preferring `named` over
  `location_fallback`; an explicit judgement naming `(file, title)` for a
  different defect (or no recorded defect) blocks location fallback. Unlabeled
  location-only credit records match basis only and never infers that an
  unlabeled claim is wrong. Repeats keep their 1-based `repeat` and `reportId`
  identity (`eval::grade_slots`), and missing or unreadable reports are flagged
  separately in CLI output and `summary.json` (`expectedReviews`,
  `missingReviews`, `missingRequiredDefects`, `missingReports`), including
  under `--grade-only`.
- **Linking offline executable repair results (`--repairs FILE`,
  `change_review/eval_repairs.rs`):** Tempest **never** executes
  repository-supplied checks or untrusted test commands. An external offline
  repair harness writes a JSON file matching `eval_repairs::RepairOutcomesFile`
  (`schemaVersion: 1`):
  ```json
  {
    "schemaVersion": 1,
    "outcomes": [
      {
        "caseId": "case-001",
        "repeat": 1,
        "reportId": "cr-...",
        "defectIndex": 0,
        "findingIds": ["F1", "F2"],
        "attemptId": "attempt-1",
        "model": "optional-label",
        "evidenceKind": "executable",
        "baseline": "fail",
        "positiveControl": "pass",
        "repair": "partial",
        "pathsPassed": 1,
        "pathsTotal": 2,
        "pathOutcomes": [
          { "path": "path_a", "status": "pass" },
          { "path": "path_b", "status": "fail" }
        ],
        "regressions": "none",
        "regressionCount": 0
      }
    ]
  }
  ```
  `review_eval --grade-only --repairs FILE` validates the schema (rejecting
  `evidenceKind: "model_approval"`, unsupported schema versions, duplicate
  `attemptId`s, and contradictory path/regression counts), links outcomes by
  `(caseId, repeat, reportId, defectIndex, findingIds)`, isolates any
  mismatched `reportId`, unknown `findingIds`, or missing-report references in
  `repairs.unlinked`, and keeps review credit, baseline failure, positive
  control, post-repair outcome (`verified`, `partial`, `failed`, `no_edit`,
  `unscored`, `missing`), unrelated regressions (`none`, `detected`,
  `missing`), and `defectsMissingEvidence` strictly separate in CLI output and
  `summary.json` (`repairs`).
- **Opt-in dev-only accepted-pair capture (`--capture-pairs`,
  `change_review/eval_capture.rs`):** disabled by default
  (`ReviewRequest::eval_capture == None`) and never enabled by live review
  entry points (`tempest review`, MCP, app UI, PR Auto-Review). When opted in
  during a full `dev`-split offline evaluation run, `decide::decide_tracking`
  observes each accepted pair's original reviewer slots (`slotA`, `slotB`), the
  winning `leadReviewer` at `decide`'s existing lead selection, and each side's
  individual `grounded` flag and private `failureScenario`, tracks slots
  through initial sorting, and maps `preSortId` to the final post-settlement
  `findingId` via `pre_to_final`. Captures are written atomically with mode
  `0600` inside `<eval_dir>/captures/<case_id>.<repeat>.json` (`0700`,
  `O_NOFOLLOW`), leaving `ReviewReport`, `summary.json`, report notes,
  telemetry, and logs untouched and byte-identical to stock. Before saving the
  dev capture's `ReviewSnapshot`, `snapshot::augment_snapshot_for_eval_capture`
  also preserves exact reviewed bytes for both original sides (`side_a.file`,
  `side_b.file`) of every visible (`Fix`, `Ask`, `FollowUp`) accepted pair so
  unchanged files cited only by the non-lead reviewer are present for native
  `pair_evidence` extraction. It is strictly bound to the recorded
  `report.reviewedTree` Git tree OID (failing closed on missing, arbitrary-ref,
  non-tree, or unavailable OIDs — never falling back to `HEAD` or reading live
  working-copy bytes/attributes), excludes withheld-only paths, and enforces
  path validation, complete `git check-attr --source <tree_oid>` clean-filter
  responses, regular-blob (`100644`/`100755`) mode checks, strict UTF-8 /
  no-NUL text checks, and the existing per-file (512 KiB) and total (4 MiB)
  snapshot byte budgets; ordinary/live review snapshots remain untouched.
  Invalid scope (non-`dev` split such as `heldout` or `legacy`, non-full /
  re-review, `--raw`, invalid `caseId` or `repeat`, relative or symlinked
  capture paths, overlap with Tempest's data directory, the reviewed worktree,
  or the source `--repo` checkout, or resuming over existing reports without
  matching pair captures) fails closed before running reviewers.
- **Offline paired regression evidence (`examples/pair_evidence.rs`):**
  an example-only offline evaluator (zero provider calls; zero changes to live
  behavior, prompts, report/grade schemas, permissions, pairing/credit,
  re-review, defaults, or UI) consuming `review_eval --capture-pairs` dev v1
  captures together with the saved full v2 `ReviewReport` and matching
  `ReviewSnapshot`:
  ```sh
  # Extract visible pairs (Fix, Ask, Follow-up) and exact snapshot sources:
  cargo run -p tempest-core --example pair_evidence -- extract \
      --eval-dir <scratch eval dir> --case <case_id> [--repeat 1] \
      --out <private dir>/extracted.json [--summary-json]

  # Export a digest-bound joint verifier job (retaining all visible paired files):
  cargo run -p tempest-core --example pair_evidence -- export-verifier \
      --eval-dir <scratch eval dir> --case <case_id> [--repeat 1] \
      [--finding-ids F4,F1 | --candidates-only] \
      --out <private dir>/job.json [--summary-json]

  # Ingest a saved offline verifier result bound to exact jobDigest & snapshotDigest:
  cargo run -p tempest-core --example pair_evidence -- ingest-verifier \
      --eval-dir <scratch eval dir> --case <case_id> [--repeat 1] \
      --job <private dir>/job.json --verifier-result <private dir>/result.json \
      --out <private dir>/ingested.json [--summary-json]
  ```
  Explicit file flags (`--capture FILE --report FILE --snapshot FILE [--case ID] [--repeat N]`)
  are supported as an alternative to `--eval-dir`. Validation fails closed on
  non-`dev` splits, re-reviews, mismatched/stale/ambiguous IDs, reviewer slots,
  pre-sort vs final settled `findingId` mismatches, or missing/empty/truncated
  snapshot files; both `skipped`-with-zero and `model`-with-zero accepted pair
  captures extract cleanly (while `export-verifier` refuses empty selections).
  All visible tiers (`Fix`, `Ask`, `FollowUp`) are retained as visible pairs and
  verifier inputs (while `Withheld` pairs are counted and excluded), and
  `sources` always retains exact snapshot contents for all visible paired files
  in the same report even when exporting a subset. `ingest-verifier` enforces
  the research `joint-verify-v1` contract via typed `Deserialize` +
  `deny_unknown_fields` (rejecting repeated JSON object keys inside `reply` and
  `rawReply`, wrong key sets, invalid verdicts, `test`/`reason` mixing, and
  quotes that are not verbatim contiguous 12–240 character substrings of an
  exact supplied file), keeps secondary evidence strictly separate from
  immutable lead accounts and authorization, marks only qualifying `Fix`
  candidates (`Fix`, checked `holds == yes`, `grounded`, `same_file`,
  `non_security`) for study (`isResearchCandidate` / `markedForStudy`), and
  emits downstream comparison arms (`leadOnly`, `leadPlusTest`,
  `leadPlusTestAndReason`). All outputs are written atomically with mode `0600`
  inside a private `0700` user-owned directory (refusing any existing
  non-private directory without modifying its permissions), refusing any
  pre-existing `--out` file (preserving existing bytes), symlinks, real Tempest
  data directories, and the reviewed worktree; `jobDigest` binds the full
  deterministic extracted context (including `pendingAsks`, slots, tiers, and
  eligibility) alongside the verifier selection, mapping, and prompt;
  stdout/stderr and error messages never echo private source, scenarios,
  titles, requests, or quotes.
- **Other ways to review** can be measured on the same cases: `--agent
  antigravity`, and `--raw codex-review` or `--raw claude-code-review` for
  those commands as they ship, graded by their own ratings.

### Measuring one stage

`crates/tempest-core/examples/stage_eval.rs` runs one stage again on saved
reports (`review_eval`'s), with any agent, model and effort, and grades its
answers against `--labels`: `--stage check` asks the checker about the
findings the report's checker was asked about, in the same batches, and
places each on the answers alone; `--stage reading` and `--stage harm` keep
the saved check's answers and ask only that question. It saves what each
batch printed and cost (Claude's price and tokens, from its JSON envelope),
resumes, regrades with `--grade-only`, and `--compare OTHER_OUT` says how
often two runs answered alike. Run the setting in use twice first: the
difference between those two runs is the noise anything else is judged
against.

`review_eval` measures a reviewer the same way, with the later stages held:
`TEMPEST_REVIEW_{CLAUDE,CODEX}_MODEL`/`_EFFORT` set a model or effort for
every run of that agent, `TEMPEST_REVIEW_{CLAUDE,CODEX}_REVIEWER_MODEL`/
`_EFFORT` for the reviewers and the focused pass alone, and
`TEMPEST_REVIEW_ANTIGRAVITY_MODEL` picks Antigravity's model.

### Harm ranking replay

Harm ranking runs after the reading stage and before `decide::settle` sorts and
renumbers findings (`F1`, `F2`, …). Replaying `--stage harm` from a saved
report therefore has two distinct modes (`change_review/replay.rs::harm_plan`):

- **Exact replay (`exact`):** New reports record `harmStage` (`HarmStageRecord`)
  on disk with only lightweight identifiers and flags — each weighed finding's
  pre-sort `inputKey`, final post-sort `findingId`, 0-based `batch` index,
  whether the original run applied an answer (`answered`), `batchSize`, and any
  `failedBatches`. No finding prose, quotes, or source text are duplicated, and
  `tempest-control`'s `report_json` omits `harmStage` so visible CLI/MCP/page
  outputs stay unchanged. Replay sends the recorded pre-sort keys in their
  original order and batch membership, maps answers back to final `findingId`s
  (avoiding key collisions when pre-sort and final IDs overlap), and preserves
  records of originally unanswered entries (including empty harm stages).
- **Legacy reconstruction (`reconstructed`):** Older reports without
  `harmStage` are reconstructed from final tier and check evidence without
  selecting on `harm` or `harmWhy`:
  - keeps `check.reading` (fixing the stock `before_questions` bug that reset
    open readings to `one` and dropped open-reading Ask findings);
  - recovers location-based Ask findings (`Tier::Ask` where `placed(check)` is
    `Tier::Fix` because `may_be_follow_up` disagreed with the checker before
    `settle` cleared `withheld_as`), Follow-ups (`Tier::FollowUp`), and
    non-carried `AlreadyDecided` Follow-ups that production weighed before
    `settle` withheld them;
  - excludes `Tier::Fix`, other `Tier::Withheld` reasons, unchecked findings,
    and carried non-architecture or resolved architecture findings from earlier
    rounds;
  - enforces production caps (`MAX_FOLLOW_UPS_CHECKED` for location-based Asks
    and `MAX_WEIGHED = MAX_CHECKED + MAX_FOLLOW_UPS_CHECKED` total).
- **Mismatch detection:** `harm_plan`, `validate_harm_saved`,
  `validate_stage_placed`, and `compare_stage_runs` validate report metadata
  completeness, finding-ID sets, replay mode (`exact` vs `reconstructed`),
  stage, saved mismatches, batch coverage, prompt keys, and final-ID mappings:
  - For `--stage check` and `--stage reading`, `validate_stage_placed` checks
    that flattened batch `asked` keys and effective finding IDs cover the
    expected report sequence once, in order, with direct final-ID keys (no
    missing, extra, duplicate, reordered, empty, or mismatched-`findingIds`
    batches). Failed batches (`error` set) remain valid when their `asked` keys
    cover the expected sequence, distinguishing an unanswered finding from one
    never asked. Legacy saved runs without optional `stage`, `mode`, or
    `expected_ids` fields still validate cleanly when their placements and
    batches match the report.
  - `compare_stage_runs` surfaces saved `mismatches` on either side,
    contradictory `expected_ids`, shared omissions against recorded
    expectations, and internal batch/placement inconsistencies even on legacy
    runs. Its `ComparisonResult::status()` distinguishes `Complete`,
    `LegacyUnverified` (neither legacy side recorded `expected_ids`, so key
    overlap alone cannot establish completeness without the source reports),
    and `Incomplete`, never presenting incomplete overlap as unqualified
    agreement.
  - During `stage_eval --compare`, both the primary run and the `--compare` run
    are independently validated against the same report-derived inputs (even if
    one side only carries saved `mismatches`), rejecting invalid report stems
    with path components and saved `case` values inconsistent with the report
    stem before grading either side. `stage_eval` prints exact vs reconstructed
    counts and exits non-zero on any replay or comparison mismatch. Saved run
    JSON continues writing snake_case `expected_ids` on disk while accepting
    camelCase `expectedIds` as a deserialization alias.
- **Remaining fidelity limitations:**
  - Older reports without `harmStage` cannot recover original pre-sort keys,
    pre-sort `asked_about` ordering (including the interleaving of `to_check`
    and `to_follow` or the influence of prior `Harm::Serious` sorting on
    report order), original batch boundaries across >8 weighed findings, or
    whether `Harm::Unrated` came from a failed/omitted answer vs an explicit
    `unrated` reply.
  - Because `check` and `reading` stages do not yet record `stage` input
    manifests, `--stage check` and `--stage reading` continue to select from
    final report findings in report order (and `to_read` does not distinguish
    location-based Asks from `to_check` inputs on legacy reports).
  - Exact replay reproduces the prompt keys, order, and batching sent to
    `prompt::harm_prompt`, but still replays against the reconstructed scratch
    worktree rather than historical model nondeterminism or original process
    wall-clock conditions.

### Models and effort (2026-12-12)

Measured on the 17 dev cases, one review each, every shown finding judged by
two read-only judges. A setting was taken only where it matched Opus at
`xhigh` within the difference between two `xhigh` runs.

- **Check** (247 judged findings): Opus at `high` placed findings as `xhigh`
  did (60% of Fix genuine, the same serious and required defects under Fix,
  agreeing with `xhigh` about as often as `xhigh` agrees with itself) for 57%
  of the cost and in 40% of the time. Opus at `medium` and Sonnet at `high`
  cost little less again and let a few more judgement calls and non-defects
  into Fix. Fable at `xhigh` found one serious defect more, at 2.7 times the
  cost and six minutes a batch.
- **Harm question:** every model rated the same findings serious, within
  `xhigh`'s own noise; Haiku costs about 3% of Opus.
- **Reading question:** was kept on Opus at `xhigh`, then moved to `high`
  with the other Opus stages on 2026-12-14, accepting the cost below. Opus at every effort
  sends to Ask first the real defects whose fix would reach beyond what was
  asked, so the person decides whether the change grows; Sonnet at `high`
  leaves them under Fix, at half the cost, with Fix otherwise as clean, and
  was not taken for that reason.
  Opus below `xhigh` leaves about five more judgement calls under Fix. Haiku
  sends most findings, serious ones too, to Ask first.
- **Reviewers:** Opus at `high` found as many defects as `xhigh` and
  reported about 30% fewer findings. Fable as Claude's reviewer found no
  more. Gemini 4 Carbon (any effort) beside Claude showed less than half the
  required defects that Codex beside Claude did; Carbon at high in Claude's
  place beside Codex matched Opus beside Codex, but Antigravity's allowance
  ran out within one run and four of its reviews failed.
- **Codex model** (two runs of each, 2026-12-12 and 2026-12-15, Opus at
  `xhigh` beside it): `gpt-6.2-astra` showed more of the required defects
  (11 and 10 of 16, against 9 and 8 for `gpt-6.3-astra`), put more of them
  under Fix (5 and 7, against 4 and 3) and put about half as many more small
  defects the change brought under Fix (69 and 63, against 45 and 42), with
  Fix as clean (75–79% genuine either way). 6.3 reports about 10% fewer
  findings and a quarter fewer in the focused pass. Codex's model is pinned
  to 6.2 so that a new Codex default does not change reviews before it is
  measured; a model a user's Codex cannot run makes that reviewer fail, as a
  retired Claude model would.
- Pairing and matching against decided follow-ups are not measured yet.

### What the check was measured to do (2026-12-06)

The check's prompt was run over all 211 findings Claude + Codex reported on
a 17-case subset, each finding already judged by two readers ("genuine" =
real and caused by the change). Of the 77 findings the old rules showed, 43
were genuine (56%), 29 judgement calls, 1 older than the change, 2 not
defects. With Claude checking, 48 go to Fix, 36 of them genuine (75%), none
older and none not a defect. With Codex checking, 62 and 38 (61%): it found
a stated intent for 22 of 199 findings and marked 167 to fix.

Claude's check held back 12 of 107 genuine findings over all 211: nine to
Ask first with a quotation (the request or a comment states an intent the
finding says is wrong, which is the owner's call) and three as older than
the change. It never marked a genuine finding as not holding. What it cannot
catch: judgement calls where nothing is written either way ("is this worth
doing at all"); 10 of the 48 are those.

**The second question** (is the finding a defect only under one reading of
the request?) came from reading the 25 judgement calls that still reached
Fix on fresh runs: about half rested on an open reading of the request, the
rest were true but rare or diagnostic-only. Asked of the 82 findings under
Fix in the wording now built in, it moved 28 to Ask first: 17 judgement
calls, 1 non-defect, 9 genuine defects (7 minor, 2 major, one of them a
recorded defect) and 1 the judges split on. The Fix list went from 66% to
83% genuine (45 of 54), with 8 judgement calls left. The answer varies from
run to run: an earlier run, with the companion question below in the same
prompt, moved 15 (12 judgement calls, 3 genuine), and the two runs agreed on
67 of 82 findings. A companion
question (does the program do something wrong or is only a message affected;
does it need a rare condition) was **rejected on the numbers**: "rare"
removed 28 genuine findings for 19 judgement calls, "diagnostic only" 14 for
10. Do not add a likelihood or cost question to the check.

**With the focused pass built in** (fresh runs, 247 checked findings
judged): findings matching 13 of the 16 required defects reached the check,
against 5 without the pass; Fix was 116 findings, 66% genuine; Ask first 80.
Three required defects were withheld as "behaved so before": each a new
route to an old weakness. Telling the checker to count a new route as the
change's brought two back but let 4 of the 5 truly older findings into Fix,
so it was not kept. The three-way cause question now built in, replayed over
the same findings, lets nothing older into Fix, moves 16 findings to Ask
first (4 genuine, two of them required defects; 9 judgement calls; 2 older),
and leaves Fix at 100 findings, 71% genuine. Two of the three withheld
required defects stay withheld: other, older paths already emit the same
text, and the checker holds to that.

**Ask first is ordered by what leaving a finding would cost**
(`prompt::harm_prompt`, `Check::harm`): the checker is asked, of the
findings headed there (and Follow-ups), whether the worst realistic outcome is serious
(a leak, lost data, money or an irreversible action, a safety check passed,
work silently skipped) or limited, grounded in a realistic, reachable trigger.
Serious ones come first and say so; it moves nothing out of the list, and if
the step fails the list is in its usual order. Because findings are renumbered
after ranking (`decide::in_order`) and again when carried into a re-review
(`rereview::carry`), `prompt::harm_prompt` requires self-contained explanations
without peer finding IDs, and `decide::standalone_harm_why` deterministically
omits `harmWhy` whenever a standalone finding ID token (`F1`, `f12`, …) appears
— including on carried findings from earlier reports — without guessing
replacements in prose. Tier, severity, harm rating, ordering, claim, evidence
and carried identity stay intact, and outputs (`page::serious_if_left`, CLI,
JSON, UI) render `Serious if left` cleanly without a dangling colon when
`harmWhy` is omitted. Measured on the 80 Ask first findings of the fresh run: 24
were called serious, among them 4 of the 6 required defects there and both
other genuine findings the judges rated major; 9 of the 11 genuine ones the
judges rated minor were called limited. Nothing the reviewers report
separated them (77 of 80 were "major" by the table). The prompt also asks
how the problem is reached (ordinary, unusual, deliberate); that answer did
not separate anything and is not used.

The full account is in the research repository (`agentic-dev-research`,
`research/change-review-measurement`). Not measured yet: the check as built
in, on fresh runs over the whole dev split, and how much applying a review's
fixes grows a change (each re-review's report now records it, "Re-review"
above, and nothing has collected it).

### What the dev split showed (2026-12-04)

All 49 dev cases, one review each (Claude and Codex), with the report as it
was then (**Must fix**: both reviewers; **Worth a look**: one reviewer, five
at most), before the rule below:

**These recall figures are too high.** They match a finding to a recorded
defect by place (same file, within five lines), and judging findings by what
they claim showed that this roughly doubles apparent recall: on a 17-case
subset the same reviewers showed 8 of 16 required defects by place and 5 by
claim. The grader now matches by claim where a finding has been judged
(`--labels`), and the 49 cases have not been regraded that way. What the
judged subset showed, and what followed from it, is in the research
repository (`agentic-dev-research`, `research/change-review-measurement`).

| | Result |
|---|---|
| Required defects reported by a reviewer | 38 of 51 (75%) |
| Required defects shown at all | 22 of 51 (43%) |
| Required defects under Must fix | 13 of 51 (25%) |
| Clean changes with a Must fix | 2 of 16 |
| Findings shown per clean change | 1.2 |
| Findings shown at no known defect, per defective change | 5.1 |

Codex found every defect that was found; Claude found half of them and none
that Codex missed, so Claude's part is confirmation. Replaying other rules
over the saved reports (no new agent runs):

- **Reordering the cap does nothing.** No recorded feature of a one-reviewer
  finding (severity, consequence, trigger, origin, reviewer, security,
  evidence length) predicts a known defect: all sit near 15%, and every
  ordering tried landed inside the range of a random shuffle (19 to 28 of 51).
- **Where it points does.** A one-reviewer finding on a line the change added
  was a known defect 36 times in 197 (18%); on the unchanged lines a diff
  shows around a change, 3 in 70 (4%). Hence the rule now in `decide.rs`: one
  reviewer's finding is withheld (`beside_change`) unless it, or its cause,
  is on a line the change wrote. Replayed, that gave 23 of 51 shown, 0.9
  shown per clean change and 4.2 unlabelled per defective one. It has not
  been confirmed by a fresh run, and the replay could not see `caused_by`
  lines, which the rule also accepts.
- **Rejected on the numbers:** no cap (30 of 51 shown, 8.5 unlabelled per
  review); letting an "unusual" trigger keep its severity (5 of 16 clean
  changes blocked); rating unmet requirements with an unusual trigger minor
  (one false block fewer, one real defect fewer).

Not yet measured: severity agreement across repeats (`--repeats`).

A case whose commit is missing from `--repo` is refused. Some dev cases'
heads are pull-request commits that a plain checkout does not have: fetch
them by id into a scratch `git clone --shared` and point `--repo` at that.

## Not built yet

Actions on a finding in the app (open its line, send it to an agent), a
request for reviews started in the app and a way to ask there for a review of
the whole change, both for folders on SSH hosts too, Jujutsu workspaces without a colocated git
repository. For re-review: fix rounds in the eval harness, merging a new
finding with the earlier one it repeats, and collecting the rounds' numbers.

## Architecture policy

When the checkout or its review base has `.tempest/architecture.toml`, the review also checks tracked source dependencies against the base revision’s ratchet. Those findings reach the intent checker alongside reviewer findings. Rust fixes their cause and existence from the dependency graph. Only verified written intent or a verified passage supporting another reading can move one to Ask first. An unavailable checker or the unchecked single-reviewer cap leaves it under Fix.

## Second-opinion shadow trial (opt-in)

An opt-in shadow trial (`change_review/second_opinion.rs`) measures whether an independent route check should revisit confirmed focused Follow-ups in newly added files. It is **off by default** and never changes visible reports, ordering, saved follow-up decisions, or instructions to fixing agents.

- **How to opt in:** turn on **Second-opinion shadow trial for follow-ups** under **Settings → Agents → Change Review**, or set `"changeReviewSecondOpinion": true` in `config.json`.
- **When it runs:** only after normal settlement (`decide::settle`) and saving on **complete first reviews** (no earlier saved review for the same worktree and base, and both reviewers, focused pass when run, pairing, all main check findings, and all reading findings finished cleanly). Re-reviews, `--full`/fallback re-runs of an already-reviewed change on the same base, incomplete reviews, carried findings, and architecture checks are skipped.
- **Eligibility:** focused Follow-ups (`tier == follow_up`, `focused == true`) in newly added tracked files of the reviewed diff (`git diff -M`, so renames and untracked files outside the diff are excluded) whose first check answered `holds=yes`, `cause=before`, and `intent!=stated`. Prior owner decisions have already been moved to `Withheld` (`already_decided`) by `decide::settle` and are excluded. Complete first reviews with a fresh snapshot and zero eligible findings skip the model call and are counted as `empty` reviews; stale snapshots are recorded as `stale_snapshot` even when zero findings qualify.
- **Independent check:** runs `codex exec --sandbox read-only --skip-git-repo-check --ephemeral -c features.memories=false` with `gpt-6.1-terra` at `medium` effort, using the standard read-only checker context, request, and candidate claims plus the route comparison question (`prompt::route_check_prompt`), without the first checker's verdict. Uses normal checker batch limits (`CHECK_BATCH` / `MAX_CHECKED`) and timeout (`CHECK_TIMEOUT`). Never falls back to another agent or model automatically.
- **Recording and isolation:** a confirmed new route (`new_path`) or faulty edit (`change`) that would place in **Ask first** or **Fix** is recorded only as `would_ask`; other valid answers are recorded as `keep_follow_up`, leaving the Follow-up untouched. Missing answers, malformed answers, stale snapshots (worktree `HEAD` or tracked tree changed before the call or differed when the call finished), timeouts, unavailable models, and runner errors are isolated under `failureKind` separately from negative decisions.
- **Local metrics and privacy:** appended to `change-review-second-opinion.jsonl` (mode `0600`, rotated at 10 MiB to `.1`) in Tempest's data directory. Stores only review and finding IDs, model/effort, route classification (`holds`, `cause`, `intent`, `rawTier`), proposed action, elapsed time, isolated failure kinds, empty-review records, and subsequent owner decisions (`session`, `ticket`, `here`, `discard`, `undo`) recorded via `handle_follow_up` or `tempest review follow-up` while the trial remains enabled. Never writes source code, file paths, prompts, requests, ticket references, or raw responses.
- **How to inspect results:**
  - `tempest review second-opinion [--json]` — summarizes recorded complete first reviews (including empty reviews), eligible follow-ups, `would_ask` vs `keep_follow_up`, route classifications, isolated failures, elapsed-time median/max, and matched subsequent owner decisions.
  - `tempest review second-opinion status [--json]` — reports opt-in state, pinned model/effort, log path, and record counts.
  - `tempest review second-opinion clear [--json]` — deletes the local shadow trial log.

## Local oMLX hybrid backend (`changeReviewBackend`, TEM-225)

Change Review defaults to the **Paid frontier** pipeline (`changeReviewBackend: "paid"`, or unset) with zero behavioral change. Users can toggle to **Local oMLX (`Qwen4` hybrid)** (`changeReviewBackend: "localOmlx"`) at any time without restarting under **Settings → Agents → Change Review**, via `tempest review backend [paid|local-omlx] [--endpoint <url>] [--model <id>]`, or per run via `tempest review --backend local-omlx`.

- **Exact stage routing when `localOmlx` is enabled:**
  - `Stage::Check` (and re-review standing checks) run against the configured loopback oMLX server directly (`POST /v1/chat/completions`, default `http://127.0.0.1:8989`, default model `Qwen4-35B-A3B-8bit`), using `prompt::local_route_check_prompt` (`CHECK` + `CHECK_ROUTE`) / `prompt::local_standing_prompt`, bounded read-only `base/`, `reviewed/`, and `head/` tools (`read_file`, `grep_code`, `list_files`, `diff_file` restricted to Git-tracked files in `head/`, skipping `.gitattributes` clean-filtered files fail-closed across reads, listings, greps, diffs, and context bundles, rejecting deleted or plain directories in `diff_file`, and blocking `..`, `.git`, and escaping symlinks), `reasoning_effort = "low"`, `tool_thinking_budget = 2048`, `final_thinking_budget = 4096`, `max_tool_turns = 4`, `max_calls_per_turn = 8`, fixed-key JSON Schema (`minItems = maxItems = expected_keys.len()`, `"key": {"enum": expected_keys}`), and a mandatory `role: "user"` synthesis turn before requesting JSON.
  - `Stage::Harm` runs directly against local oMLX with `reasoning_effort = "off"`, `thinking_budget = 0`, `temperature = 0.0`, and fixed-key JSON Schema.
  - Independent response validation enforces a JSON object root (rejecting array-wrapped verdicts), exact top-level and per-item properties (`additionalProperties: false`), required `hand_off`, exact finding keys, and exact enum values. Bearer keys are redacted from both errors (before truncation) and successful model replies.
  - Discovery (reviewers + focused pass), `Stage::Pair`, `Stage::Reading`, and `second-opinion` stay on paid frontier models.
- **Auth keys & config locking:** API keys are never persisted in `config.json`; any legacy `changeReviewLocalOmlx.apiKey` is migrated into Keychain (`OMLX_API_KEY`) and scrubbed from `config.json` (and first-launch copies/backups). Tempest reads `OMLX_API_KEY` from Keychain (`SecretStore`), the `OMLX_API_KEY` environment variable, or `~/.omlx/{settings,config}.json` only after verifying a valid loopback endpoint, and preserves rejected invalid endpoints on disk across unrelated saves until explicitly fixed or cleared. Concurrent CLI (`tempest review backend`) and app config writes serialize via `config.json.lock`, and app saves merge `changeReviewBackend`, `endpoint`, and `model` per-field so external CLI edits survive.
- **Sequential execution & preflight/fallback:** local standing, `Stage::Check`, and `Stage::Harm` batches execute sequentially (`concurrency = 1`), serialized across concurrent reviews, processes, Tempest profiles, and equivalent loopback spellings (`localhost`, `127.0.0.1`, `[::1]`, explicit `:80`) via a shared per-user advisory lock under `~/.cache/tempest/omlx-locks/`. Before running local stages, Tempest preflights `GET /v1/models/status` (refusing HTTP 3xx redirects and non-loopback endpoints). If oMLX is unreachable, the configured model cannot be served, or all/some local batches fail, Tempest falls back cleanly (or retries only the failed batches) on paid frontier models and records a visible note in `report.notes`.
- **Report provenance & telemetry privacy:** `ReviewReport::stages` (`StageProvenance`) records the backend, provider, model, effort, loopback endpoint (when local), and any `fallbackReason` for standing checks, `Stage::Check`, and `Stage::Harm`, displayed in Markdown reports, CLI text output, and `ChangeReviewView`. Redacted telemetry exports pseudonymize custom local model IDs (such as filesystem paths) to `oMLX (model-N)`.


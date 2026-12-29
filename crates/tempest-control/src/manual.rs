//! The command line's help, and the manual agents read (`tempest --skill`).

pub const HELP_TEXT: &str = r#"Tempest CLI — control coding agents and worktrees in Tempest

Usage:
  tempest repo list [--json]
  tempest worktree list [--repo <id|name>] [--json]
  tempest worktree create [name] [--repo <id|name>] [--branch <branch>] [--use-existing-branch]
      [--title <text>] [--from-pr <n|owner/repo#n|url>] [--from-issue <n|owner/repo#n|url|TEM-9>]
      [--place <auto|here|host>] [--agent <claude|codex|pi|antigravity|vibe>] [--prompt <text>] [--prompt-file <path|->]
      [--model <model>] [--effort <level>] [--plan-mode] [--omlx] [--label <name>]
      [--from <id>] [--no-header] [--focus] [--no-notify] [--json]
  tempest worktree title <title> | --clear [--worktree <id|name|path>] [--json]

  tempest agent launch <claude|codex|pi|antigravity|vibe> [prompt]
      [--prompt <text>] [--prompt-file <path|->] [--worktree <id|name|path>]
      [--model <model>] [--effort <level>] [--plan-mode] [--omlx] [--label <name>]
      [--from <id>] [--no-header] [--focus] [--no-notify] [--json]
  tempest agent list [--worktree <id|name|path>] [--all] [--json]
  tempest agent send <id> [message] [--from <id>] [--no-header] [--raw] [--now] [--no-enter] [--stdin] [--json]
  tempest agent reply [message] [--from <id>] [--no-header] [--now] [--stdin] [--json]
  tempest agent read <id> [--lines <N>] [--raw] [--json]
  tempest agent inbox [id] [--limit <N>] [--pending] [--json]
  tempest agent wait <id> [--timeout <sec>] [--for <any|idle|needs-input|exit|message>] [--json]
  tempest agent whoami [--json]

  tempest arch init [--worktree <path>] [--deterministic] [--dry-run] [--no-freeze] [--mermaid [<out.mmd|out.html>]] [--json]
  tempest arch apply <gardener_worktree> [--worktree <destination>] [--json]
  tempest arch dismiss <gardener_worktree> [--json]
  tempest arch garden [--worktree <path>] [--max-candidates <n>] [--dry-run] [--runs-dir <path>] [--html-out <path>] [--json]
  tempest arch scan [--worktree <path>] [--limit <n>] [--witness] [--json]
  tempest arch check [--worktree <path>] [--base <rev>] [--require-tight] [--json]
  tempest arch ratchet [--worktree <path>] (--freeze | --tighten) [--json]
  tempest arch move [--worktree <path>] <from> <to> [--dry-run]

  tempest review [--base <ref>] [--worktree <path>] [--request <text> | --request-file <path|->]
      [--agent <claude|codex|antigravity|vibe>]... [--full] [--all] [--json]
  tempest review show <review-id> [--all] [--json]
  tempest review follow-up <review-id> <id> [session|ticket|here|discard|undo] [<reference>] [--json]
  tempest review stats [--unredacted] [--json]
  tempest review stats status [--json]
  tempest review stats export [path] [--unredacted] [--json]
  tempest review stats clear [--json]
  tempest review second-opinion [--json]
  tempest review second-opinion status [--json]
  tempest review second-opinion clear [--json]

  tempest run fan-out --prompt <text> --agent <agent[:model[:effort]]> --agent <...>
      [--prompt-file <path|->] [--base <trunk|head|branch>] [--name <name>]
      [--repo <id|name>] [--place <auto|here|host>] [--from <id>] [--no-header] [--json]
  tempest run list [--repo <id|name>] [--json]
  tempest run show <run-id> [--json]

  tempest browser list [--json]
  tempest browser open <url> [--focus] [--ephemeral] [--json]
  tempest browser navigate <tab_id> <url|back|forward|reload> [--json]
  tempest browser snapshot <tab_id> [--selector <css>] [--max-depth <n>] [--interactive-only] [--json]
  tempest browser screenshot <tab_id> [--ref <eN> | --selector <css> | --rect x,y,w,h] [--save <path>] [--json]
  tempest browser console <tab_id> [--level all|error|warn|log] [--since <seq>] [--clear] [--json]
  tempest browser click <tab_id> (--ref <eN> | --selector <css> | --x <x> --y <y>) [--json]
  tempest browser type <tab_id> (--ref <eN> | --selector <css>) <text> [--clear] [--submit] [--json]
  tempest browser fill <tab_id> (--ref <eN> | --selector <css>) <text> [--submit] [--json]
  tempest browser press <tab_id> <key> [--ref <eN>] [--json]
  tempest browser wait <tab_id> [--selector <css>] [--text <str>] [--load] [--network-idle] [--timeout <ms>] [--json]
  tempest browser ask-user <tab_id> <reason> [--url <url>] [--timeout <sec>] [--json]
  tempest browser eval <tab_id> <expression> [--json]
  tempest browser close <tab_id> [--json]
  tempest browser forward <port> [--json]
  tempest browser forwards [--json]
  tempest browser unforward <port> [--json]

  tempest sessions [list] [--json]       Terminals and agents running in the background
  tempest sessions stop <id> | --all     Stop one, or all of them (works while Tempest is closed)

  tempest cloud status [--json]
  tempest cloud list [--source <cloud|managed>] [--archived] [--json]
  tempest cloud show <id> [--source <cloud|managed>] [--json]
  tempest cloud events <id> [--source <cloud|managed>] [--json]
  tempest cloud create [prompt] [--prompt <text>] [--prompt-file <path|->] [--source <cloud|managed>]
      [--title <text>] [--repo <url>] [--branch <rev>] [--repo-token-env <var>] [--model <model>]
      [--agent <id>] [--env <id>] [--json]
  tempest cloud send <id> [message] [--source <cloud|managed>] [--stdin] [--json]
  tempest cloud approve <id> <tool_use_id> [--json]
  tempest cloud deny <id> <tool_use_id> [--reason <text>] [--json]
  tempest cloud interrupt <id> [--json]
  tempest cloud archive <id> [--source <cloud|managed>] [--json]
  tempest cloud agents [--json]
  tempest cloud environments [--source <cloud|managed>] [--json]

  tempest schedule list [--repo <id|name>] [--enabled | --paused] [--json]
  tempest schedule add <name> --agent <claude|codex|pi|antigravity|vibe> --prompt <text>
      (--hourly <min> | --daily <HH:MM> | --weekdays <HH:MM> | --weekly <day@HH:MM> | --calendar <spec>)
      [--repo <id|name>] [--worktree <id|name|path> | --new-worktree <pattern> [--base-branch <branch>]]
      [--model <model>] [--effort <level>] [--permission-mode <default|plan|auto-edit|bypass>]
      [--prompt-file <path|->] [--paused] [--json]
  tempest schedule edit <id|name> [options] [--json]
  tempest schedule remove <id|name> [--json]
  tempest schedule enable <id|name> [--json]
  tempest schedule disable <id|name> [--json]
  tempest schedule run <id|name> [--scheduled] [--force] [--json]
  tempest schedule history [id|name] [--limit <N>] [--json]

  tempest --skill | manual    Print the concise agent-readable manual
  tempest --help  | help      Show this usage summary

Wait exit codes:
  0 = idle (or exited for --for exit)   2 = needs_input   3 = exited
  4 = unsupported                       5 = message       124 = timeout   1 = error
"#;

pub const SKILL_MANUAL: &str = r#"# Tempest CLI (`tempest`) — Agent Control Manual

`tempest` lets an agent (or script) running inside Tempest create worktrees,
launch other coding agents in new tabs, have two-way conversations with them,
wait for them to finish or ask a question, and read their output.

It talks to the local session daemon (herdr-core) that hosts Tempest's
terminals, over that daemon's private Unix socket. Nothing is exposed to the
network, and it works whether or not the Tempest window is open. Agent
operations (`list`, `send`, `read`, `wait`) apply only to coding-agent tabs
(`claude`, `codex`, `pi`, `antigravity`, `vibe`); targeting a plain shell tab is
refused. An agent's ID is the ID of its terminal: it stays the same for as
long as the agent runs, including across restarts of the Tempest app.

## Caller Context (Zero-ID Defaults)

Inside every Tempest terminal, Tempest sets environment variables automatically:
- `TEMPEST_WORKTREE_PATH` / `TEMPEST_WORKTREE_NAME` / `TEMPEST_REPO_ID`
  (also set as `TEMPEST_WORKSPACE_PATH` / `TEMPEST_WORKSPACE_NAME`, their names before
  worktrees were called that)
- `TEMPEST_AGENT_ID` / `TEMPEST_AGENT_KIND` (in agent tabs)
- `TEMPEST_PARENT_AGENT_ID` (when this agent was launched by another agent)

Because of these defaults, running `tempest agent launch codex "review this"`
targets your current worktree and attaches your agent ID automatically.

## Commands

### Repositories & Worktrees
- `tempest repo list [--json]`
- `tempest worktree list [--repo <id|name>] [--json]`
- `tempest worktree create [name] [--repo <id|name>] [--branch <branch>] [--use-existing-branch] [--title <text>] [--from-pr <n|url>] [--from-issue <n|url|TEM-9>] [--place <auto|here|host>] [--agent <claude|codex|pi|antigravity|vibe>] [--prompt <text>] [--model <model>] [--effort <level>] [--plan-mode] [--omlx] [--focus] [--no-notify] [--json]`
  - `--repo` defaults to your current worktree's repository (or the sole repo).
  - `--title` is what the sidebar calls it, in place of the name: a few words saying what it is for.
  - `--from-pr` checks out a GitHub pull request into `tempest/pr-<n>` (name optional; skips the repository prepare script for safety).
  - `--from-issue` creates a branch named from a GitHub issue, a Linear issue or an issue in ptrack, a self-hosted tracker (`TEM-9` or its URL), links the issue to the worktree, and builds a quoted issue prompt if `--agent` is passed without `--prompt` (name optional).
    - Connect Linear first in the app's Settings → Linear, or set `LINEAR_API_KEY`. Connect ptrack in Settings → ptrack, or set `PTRACK_URL` (its address, such as `http://localhost:7878`) and `PTRACK_API_KEY`.
    - Both can have a `TEM-9`. Alone, it is in the tracker chosen in the repository's settings; with none chosen, in the one that is connected, or Linear when both are. `linear:TEM-9` and `ptrack:TEM-9` name one, and so does a URL.
  - `--place` says which machine it is made on. `auto` (the default) is this Mac unless the Mac is busy and an SSH host that takes new worktrees (Settings → SSH Hosts), and that the repository's own settings allow (Repository Settings), has room and already keeps a clone of the repository; `here` is always this Mac; a host's name is that host. A worktree on a host has an `ssh://host/path` path and its agent runs there; it starts from the remote's default branch, so unpushed commits are not in it.
  - If the worktree is made but its agent cannot be started, it exits `1` and still prints the worktree, with the error on standard error. With `--json` that is `worktree` beside `"ok": false`, `"code": "agent_launch_failed"` and `launchError`, the reason. Its name is taken now, so do not create it again: use `tempest agent launch` with `--worktree <path>`. `"agentMayBeRunning": true` means it is not known whether it started: look first for the agent ID that `launchError` names in `tempest agent list --all`.
  - `--plan-mode` is Claude-only.
  - `--omlx` launches the agent through `omlx-cli launch` to use locally hosted oMLX models (supported for `claude`, `codex`, `pi`, and `vibe` on this Mac).
- `tempest worktree title <title> | --clear [--worktree <id|name|path>] [--json]`
  - Gives a worktree (yours by default) a short descriptive title, shown in the sidebar in place of its name. Nothing else about it changes.
  - Give your worktree one once you know what the work is. From an agent's tab, a title the user chose themselves is kept.

### Agents
- `tempest agent launch <claude|codex|pi|antigravity|vibe> [prompt] [--prompt <text>] [--prompt-file <path|->] [--worktree <id|name|path>] [--model <model>] [--effort <level>] [--plan-mode] [--omlx] [--label <name>] [--from <id>] [--no-header] [--focus] [--no-notify] [--json]`
  - Launches the agent in a new tab using Tempest's normal per-invocation hooks and keychain env vars.
  - Runs in a background tab without stealing UI focus unless `--focus` is set.
  - Pass `--no-notify` to suppress turn-completion notifications (and Dock/Attention badge counts on completion) — useful for delegated helper sessions such as code reviews whose results you handle yourself. Permission prompts that need user input still notify.
  - `--model` and `--effort` map to each CLI's native flags (Claude `--model/--effort`, Codex `--model/-c model_reasoning_effort`, Pi `--model/--thinking`, Antigravity `--model/--effort`, Mistral Vibe `--model/--thinking`).
  - An error can say that the agent may be running all the same (with `--json`, `"agentMayBeRunning": true`), as when the answer to its launch was lost. Look for the agent ID it names in `tempest agent list --all` before you launch another.
  - `--plan-mode` is Claude-only.
  - `--omlx` launches the agent through `omlx-cli launch` to use locally hosted oMLX models (supported for `claude`, `codex`, `pi`, and `vibe` on this Mac); `--model` is forwarded to `omlx-cli`.
- `tempest agent list [--worktree <id|name|path>] [--all] [--json]`
  - Lists agent tabs with live `running`, `activityState`, `activityCapabilities`, `parentAgentId`, and `lastSenderAgentId`.
- `tempest agent send <id> [message] [--from <id>] [--no-header] [--raw] [--now] [--no-enter] [--stdin] [--json]`
  - Sends a message to a running agent.
  - Automatically prepends a sender header with your agent ID and worktree so the recipient knows who sent it and how to reply (suppress with `--no-header` or `--raw`).
  - Safe delivery:
    - The message is pasted into the target's terminal and submitted. If a person has an unsent draft there, delivery waits until they send or clear it; it never cuts into typing.
    - If the target is `working`, the message is typed in anyway, and the agent takes it up when its turn allows (agents queue input typed while they work).
    - If the target is at a permission prompt (`needs_input`), the message is refused with an error rather than typed into the prompt. Pass `--now` to type it anyway (e.g. answering the prompt with `--raw --now "y"`), or wait and send again.
    - If your message starts with `-` (e.g. a flag-like string), place `--` before it or pipe via `--stdin`.
- `tempest agent reply [message] [--no-header] [--now] [--stdin] [--json]`
  - Replies to `lastSenderAgentId ?? parentAgentId` with your agent ID header attached.
- `tempest agent inbox [id] [--limit <N>] [--pending] [--json]` (alias: `messages`)
  - Reads verbatim the messages agents sent you (or another agent, when `id` is given), newest last. Use it when a message scrolled past or arrived while you were busy.
- `tempest agent read <id> [--lines <N>] [--raw] [--json]`
  - Reads the last `N` lines (default `100`) of rendered terminal output (`--raw` keeps ANSI escapes).
- `tempest agent wait <id> [--timeout <sec>] [--for <any|idle|needs-input|exit|message>] [--json]`
  - Waits until the agent finishes its turn, needs input, sends you a message, or exits (default `--for any`, `--timeout 300`, `0` = no timeout). Use `--for message` or `--for exit` on Pi or hookless agents.
- `tempest agent whoami [--json]`
  - Prints your own `agentId`, `kind`, `worktree`, `parentAgentId`, and `lastSenderAgentId`.

### Change Review (before a pull request)
- `tempest arch init` proposes modules from imports, directory structure and 180 days of Git co-change. It writes the policy and freezes existing exceptions. Use `--dry-run` to preview, `--deterministic` to skip agent refinement, or `--no-freeze` to keep your current baseline. `--mermaid` prints the diagram. An explicit .mmd or .html path exports it even during a preview.
- `tempest arch garden --dry-run` previews ranked candidates. A live run keeps only worktrees that pass the structural checks, repository verification and cross-vendor Change Review. The run JSON gives the retained worktree and HTML review page.
- `tempest arch scan` ranks dead files or symbols, recorded dependency violations in frequently changed files, and cross-module co-change. `--witness` adds diagnostics from an offline Cargo check. `--json` includes the evidence and source references.
- `tempest arch check` checks workspace imports and cycles against `.tempest/architecture.toml`. Use `--base <rev>` to check new violations against the ratchet at that revision. A violation exits with status 1.
- `tempest arch ratchet --freeze` records current exceptions. `--tighten` removes resolved exceptions. Check for unused allowances with `arch check --require-tight`.
- `tempest arch move <from> <to> --dry-run` lists the files a source-file move would change. Omit `--dry-run` to move the file and rewrite imports. Paths are relative to the worktree.

- `tempest review [--base <ref>] [--worktree <path>] [--request <text> | --request-file <path|->] [--agent <claude|codex|antigravity|vibe>]... [--backend <paid|local-omlx>] [--full] [--all] [--json]`
  - Reviews everything the worktree has changed since it left trunk (or `--base`), committed or not. Two reviewers that have not seen your conversation look for defects independently; it takes a few minutes and blocks until done.
  - Pass what the change is for with `--request` (the user's own words, not your summary of what you did): requirements are checked against it.
  - After the reviewers, a checker reads the code for each finding: does it hold, did this change cause it, and does anything written (a comment, a test, the docs, the request) say the behaviour is meant. **Fix**: it holds, this change caused it and nothing says it is meant. Fix these, and only what each describes. **Ask first**: it holds and this change caused it, but something written says it is meant, or it is a defect only under one reading of the request, or the code that is wrong is older than the change, which only adds a new way to reach it, or the rules had withheld it as not the change's and the check says it is; the quotation is shown where there is one. Change nothing for these: tell the user and let them decide. Anything minor, pre-existing, not part of the change or not confirmed is counted and not shown: leave it alone unless the user asks.
  - "No findings" is a normal result. Do not re-run a review to look for more.
  - **After fixing, the next review is a re-review.** When the worktree has an earlier review of the same change, the reviewers look for new findings only in what was edited since, and the checker says of each earlier finding under Fix or Ask first whether it is resolved or still present (one whose file was not edited is carried forward as it was, unasked). The report says what the round did: lines the fix added and removed, earlier findings resolved and still open, new findings. A resolved finding needs nothing further. The whole change is reviewed instead, and the report says why, when there is no earlier review, after a rebase or an amended commit, or with `--full`. Use `--full` only when the user asks: a whole review after fixing raises new small findings all over the change.
  - `--agent` names the reviewers (at most two; by default Claude and Codex when both are installed, else the one there is, twice; Antigravity and Mistral Vibe only when named). On an SSH host the review runs there, with the agents installed and signed in on that host. There `--worktree` also takes `ssh://<this host>/path`. From the Mac, a folder on a host cannot be named.
  - Run a review when the user asks for one (including `/tempest:change-review` in Claude Code, Antigravity, Pi, and Mistral Vibe, or `tempest:change-review` in Codex), or when Tempest's MCP instructions tell you to before a pull request. Do not run one unasked otherwise: whether agents review before pull requests is the user's setting (Settings → Agents → Change Review, `changeReview` in `config.json`). Where that setting offers them, the MCP tools `start_change_review` and `wait_for_change_review` (and MCP prompt `change-review`) run the same review without blocking for all of it.
- `tempest review backend [paid|local-omlx] [--endpoint <url> | --clear-endpoint] [--model <id> | --clear-model] [--json]`
  - Inspects or switches the persisted Change Review backend between `paid` (default frontier pipeline across all stages) and `local-omlx` (runs `Stage::Check` and `Stage::Harm` sequentially against a local loopback oMLX server, keeping Discovery, `Stage::Pair`, `Stage::Reading`, and `second-opinion` on paid frontier models; falls back to paid with a report note if oMLX or the configured model is unavailable).
- `tempest review show <review-id> [--all] [--json]`
  - Shows an earlier review again; `--all` lists what it withheld.
- `tempest review follow-up <review-id> <id> [session|ticket|here|discard|undo] [<reference>] [--json]`
  - **Follow-ups** are problems a review found that the change did not cause. The user decides what to do with each; ask, and never choose for them. With no action it shows one in full. `session` and `ticket` say what to start or where to file it (the repository's tracker, Linear or ptrack, when it has a team key there in Repository Settings, else GitHub); run it again with the worktree's name or the ticket's address to record it. `here` is for a fix in this session, in a commit of its own; run it again with the commit's hash once it is made. `discard` drops it. What is chosen is remembered and later reviews do not raise it again; `undo` forgets it.
- `tempest review stats [--unredacted] [--json]`
  - Summarizes local opt-in PR Review and Change Review statistics (redacted by default; opt in under Settings → Diagnostics → Review statistics).
- `tempest review stats export [path] [--unredacted] [--json]`
  - Writes a redacted JSON bundle and companion Markdown debrief you can share manually or inspect in a Tempest session to improve PR Review and Change Review.
- `tempest review stats status [--json]` / `tempest review stats clear [--json]`
  - Reports opt-in status and event counts, or clears the local statistics log.
- `tempest review second-opinion [status|clear] [--json]`
  - Inspects or clears local metadata from the opt-in Change Review second-opinion shadow trial (`changeReviewSecondOpinion: true` in `config.json` or Settings → Agents → Change Review; off by default). Records only review/finding IDs, model/effort (`gpt-6.1-terra` medium), route classifications, proposed `would_ask` moves, timings, isolated failures, empty reviews, and subsequent owner decisions in `change-review-second-opinion.jsonl`, never altering visible reports or instructions.

### Multi-Agent Fan-Out Runs
- `tempest run fan-out --prompt <text> --agent <agent[:model[:effort]]> --agent <...> [--prompt-file <path|->] [--base <trunk|head|branch>] [--name <name>] [--repo <id|name>] [--place <auto|here|host>] [--from <id>] [--no-header] [--json]`
  - Creates one sibling worktree per contestant from the exact same resolved base commit (`trunk` by default, `head` for the current worktree's HEAD, or a branch/ref), runs the repository's prepare script in each, launches each agent with the identical prompt, and records the run in `fan-out-runs.json` for side-by-side comparison.
  - Requires 2 to 5 `--agent` specs (the same agent kind may appear more than once with different models/efforts) and respects the global concurrent-agent cap (`maxConcurrentAgents`, default 8).
  - `--place` says which machines the contestants go to. `auto` (the default) puts each on this Mac until it is busy, then on an SSH host that takes new worktrees (Settings → SSH Hosts), that the repository's own settings allow (Repository Settings), has room, and keeps a clone of the repository that has or can fetch the base commit; `here` keeps them all on this Mac; a host's name puts them all on that host. A contestant on a host has an `ssh://host/path` worktree path and its agent runs there.
  - A contestant whose agent could not be started has a launch error (`launchError`). It says so if that agent may be running all the same, and names its ID.
  - If a worktree cannot be made, the run ends there, and only the contestants before it are saved. The error also names each agent of theirs that may be running although its launch failed (with `--json`, `"agentMayBeRunning": true`).
  - Refused on SSH host folders.
- `tempest run list [--repo <id|name>] [--json]`
  - Lists recorded fan-out runs, newest first.
- `tempest run show <run-id> [--json]`
  - Shows details and contestants for one fan-out run.

- `tempest --skill` (alias: `tempest manual`)
  - Prints this manual.

### Scheduled Work (macOS launchd, works with Tempest closed)
- `tempest schedule list [--repo <id|name>] [--enabled | --paused] [--json]`
  - Lists configured schedules with next run time, last outcome, and LaunchAgent status.
- `tempest schedule add <name> --agent <claude|codex|pi|antigravity|vibe> --prompt <text> (<cadence>) [options] [--json]`
  - Cadence (one of): `--hourly <0-59>`, `--daily <HH:MM>`, `--weekdays <HH:MM>`, `--weekly <sun..sat>@<HH:MM>`, or repeatable `--calendar month=M,day=D,weekday=W,hour=H,minute=M`.
  - Target: `--worktree <id|name|path>` (existing local worktree) or `--new-worktree <pattern> [--base-branch <branch>]` (`{date}`, `{time}`, `{datetime}`, `{timestamp}`, `{name}`). SSH hosts are not supported.
  - Permission mode: `--permission-mode default` (default; normal approval prompts), `plan` (Claude only), `auto-edit` (Claude/Codex/Mistral Vibe), or `bypass` (Claude/Codex/Antigravity/Mistral Vibe — unattended full access).
  - Installs a per-user LaunchAgent plist in `~/Library/LaunchAgents` under this build's channel prefix (`com.tempest.app.schedule.<id>` or `com.tempest.app.dev.schedule.<id>`). Never stores Keychain values in plists.
- `tempest schedule edit <id|name> [--name <name>] [--repo ...] [--worktree ... | --new-worktree ...] [--agent ...] [--model ... | --clear-model] [--effort ... | --clear-effort] [--permission-mode ...] [--prompt ... | --prompt-file ...] [<cadence>] [--enabled | --paused] [--json]`
- `tempest schedule enable <id|name> [--json]` / `tempest schedule disable <id|name> [--json]`
- `tempest schedule remove <id|name> [--json]`
- `tempest schedule run <id|name> [--scheduled] [--force] [--json]`
  - Acquires an overlap lock, makes at most one catch-up run after Mac sleep, enforces the concurrency cap (default 2 active scheduled runs; `--force` bypasses the cap), creates the worktree (including prepare script) if configured, launches the agent into herdr-core, and appends to run history.
- `tempest schedule history [id|name] [--limit <N>] [--json]`
  - Shows recent run records (time, trigger, outcome, worktree, agent id, error).

### Browser Driving (Own Worktree Only)
- `tempest browser list [--json]` — Lists browser tabs in your current worktree.
- `tempest browser open <url> [--focus] [--ephemeral] [--json]` — Opens a visible isolated browser tab beside you (local dev origins by default).
- `tempest browser navigate <tab_id> <url|back|forward|reload> [--json]` — Navigates an agent-driven tab.
- `tempest browser snapshot <tab_id> [--selector <css>] [--max-depth <n>] [--interactive-only] [--json]` — Returns an accessibility-style tree with element refs (`e1`, `e2`, ...), quoted as untrusted page content.
- `tempest browser screenshot <tab_id> [--ref <eN> | --selector <css> | --rect x,y,w,h] [--save <path>] [--json]` — Captures a PNG screenshot.
- `tempest browser console <tab_id> [--level all|error|warn|log] [--since <seq>] [--clear] [--json]` — Reads console messages and failed fetch/XHR requests (quoted as untrusted page content).
- `tempest browser click <tab_id> (--ref <eN> | --selector <css> | --x <x> --y <y>) [--json]` — Clicks an element.
- `tempest browser type|fill <tab_id> (--ref <eN> | --selector <css>) <text> [--clear] [--submit] [--json]` — Types or fills text into an input/textarea/select/contenteditable.
- `tempest browser press <tab_id> <key> [--ref <eN>] [--json]` — Presses a keyboard key.
- `tempest browser wait <tab_id> [--selector <css>] [--text <str>] [--load] [--network-idle] [--timeout <ms>] [--json]` — Waits for a DOM/text/load/network-idle condition.
- `tempest browser ask-user <tab_id> <reason> [--url <url>] [--timeout <sec>] [--json]` — Hands the tab to the user (e.g. for login/2FA/origin approval) until they click Hand back to agent.
- `tempest browser eval <tab_id> <expression> [--json]` — Evaluates JS (localhost/loopback by default; remote origins require Settings opt-in).
- `tempest browser close <tab_id> [--json]` — Closes an agent-opened tab.
- `tempest browser forward <port> [--json]` — (SSH host worktrees) Forwards `127.0.0.1:<port>` on your host to this Mac's loopback (unprivileged ports `1024..=65535`). `browser open` and `browser navigate` on a host worktree also set up forwards automatically for loopback URLs.
- `tempest browser forwards [--json]` — Lists active port forwards belonging to your worktree.
- `tempest browser unforward <port> [--json]` — Stops a port forward belonging to your worktree by its host port.

## `agent wait` Exit Codes

| Exit Code | Status | Meaning |
| --- | --- | --- |
| `0` | `idle` | Agent finished its turn and is idle (or exited when `--for exit`). |
| `1` | `error` | Invalid arguments, agent not found, non-agent target, or the session daemon is unreachable. |
| `2` | `needs_input` | Agent paused for user approval or input. |
| `3` | `exited` | Agent process exited while waiting for idle/needs_input. |
| `4` | `unsupported` | This agent cannot report the requested activity state (see table below). |
| `5` | `message` | The agent being waited on sent a reply/question back to you (body printed to stdout/JSON). |
| `124` | `timeout` | Timeout elapsed before a target state was reached. |

## Agent Activity Coverage (Honest Limits)

| Agent | Working / Idle | NeedsInput | Notes |
| --- | --- | --- | --- |
| `claude` | Yes | Yes | Full hook coverage. Supports `--plan-mode`. |
| `codex` | Yes* | Yes* | *Requires Codex hook trust probe; if the probe fails or `codexArgs` overrides hooks, `wait` exits `4` (`unsupported`). |
| `antigravity` | Yes* | **No** | No permission-prompt hook: pending approvals appear as `working`, and `--for needs-input` exits `4`. *Skipped if temp dir sorts before worktree path. |
| `vibe` | Yes | Yes | Full hooks (`session_start`, `pre_agent`, `post_agent`, `pre_tool`, `post_tool`, `notification`, `session_end`) and MCP tools via injected plugin. |
| `pi` | **No** | **No** | Pi only reports `session_start` for resume. `agent wait` exits `4` (`unsupported`) except with `--for exit` or `--for message`; use `agent read` or ask Pi to call `tempest agent reply`. |

## Two-Way Conversation Patterns

### 1. Synchronous delegate + handle questions
```sh
ID=$(tempest agent launch codex "Review the diff in src/auth.ts and list bugs" --json | jq -r .agent.id)
tempest agent wait "$ID" --timeout 300 --json
# Exit 0 -> idle: read its output
tempest agent read "$ID" --lines 80
# Exit 5 -> it called `tempest agent reply "<question>"`: answer it and wait again
tempest agent send "$ID" "Keep backward compatibility with v1 tokens"
tempest agent wait "$ID" --timeout 300
```

### 2. Asynchronous multi-agent coordinator
Launch several workers without blocking on `wait`, and tell them to report back with `tempest agent reply "<summary>"`. When they reply:
- Their message arrives in your session with a `[Tempest message from ...]` header, and is kept in `tempest agent inbox`.
- Reply to any specific worker with `tempest agent send <worker-id> "..."`.
"#;

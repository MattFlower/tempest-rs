# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

Versions up to 0.26.0 are the Bun and Electrobun app (the `tempest`
repository); from the next one Tempest is the Rust and GPUI rewrite kept
here. `PORTING.md` has the full account of what was carried over and how.

## Unreleased

Unreleased entries live as individual files in [`changelog.d/`](changelog.d/) so parallel pull requests do not conflict. They are folded into this file when cutting a release.

## [0.64.0] - 2027-01-01

### Added

- **Tempest can notify your iPhone when an agent needs you.** When an agent waits for your input or finishes a turn, the phone you paired in **Settings → Phone** can show a notification, even with Tempest closed on the Mac. They go through your own iCloud account, so the Mac and the phone must be signed in to the same one, and the text is encrypted so that only your paired phones can read it. Nothing is sent about an agent you are looking at, several agents stopping together make one notification, and it goes away once the agent has been dealt with. Notifications are off until you turn them on from the phone, which needs a version of the phone app that has them; there you also choose what to be told about, and quiet hours.
- **Agents on SSH hosts can archive their own worktree.** When you ask an agent that runs on a host to archive its worktree, the `archive_worktree` tool now deletes it on that host, closes its tabs and takes it out of the sidebar; before, the tool refused. As on this Mac, the branch is kept, a linked ticket may move to Done, and nothing is deleted while other tabs are busy or work would be lost until you agree to it. The repository's archive script does not run on hosts.
- Pi, Antigravity, and Mistral Vibe sessions now detect pull requests they opened directly from their tool calls and results (both locally and on SSH hosts), so pull requests opened by those agents continue to receive your New pull requests defaults without turning them on for pull requests they only mentioned.

### Fixed

- Archiving or deleting a Git worktree (including from the Archive and Delete dialogs, "Keep this one", automatic PR archiving, agent archiving, and on SSH hosts) could treat a worktree as clean and delete local edits to tracked files marked with `git update-index --assume-unchanged` or `--skip-worktree`, because `git status` leaves them out. Tempest now compares marked files that exist on disk against the index (including inside submodules and nested repositories) and warns or keeps the worktree when any differ, while still ignoring files omitted from disk by a sparse checkout.
- **Deleting a worktree on an SSH host together with its branch no longer loses work that arrives in the meantime.** Before, the branch was deleted by name, so a commit made on the host after the confirmation appeared was lost, a checkout or rebase started in another worktree at that moment could be undone, and a branch recreated under the same name could lose its tracking settings. Tempest now deletes the branch only if it still points to the commit it had when Tempest checked it and no other worktree has just checked it out or started rebasing it. It waits briefly for another worktree that is in the middle of a checkout or index update. Otherwise it keeps the branch and tells you why. This also covers **Delete with Branches** when keeping one contestant of a fan-out run, and cleaning up an unused ticket worktree.
- **Deleting a worktree on an SSH host that has other worktrees of its repository inside it**, such as in `.claude/worktrees`, is now refused before any of its tabs are closed, and Tempest says which ones are inside. Before, those in an ignored folder were deleted with it without a warning. A worktree whose repository cannot be read, such as one that was moved, is refused in the same way.
- Keeping one contestant of a run no longer closes the tabs of another on an SSH host that cannot be deleted, because it has other worktrees inside it or got changes while Tempest was asking. It is skipped, and Tempest says why.
- **Archiving a worktree now narrows the window in which a newly created nested worktree can be deleted with it.** Tempest now checks the worktree's own repository last and looks for nested worktrees again immediately before each removal step, keeping the outer worktree (or its folder if Jujutsu already forgot the workspace) whenever one appears in the meantime. Previously it stopped checking before the Git or Jujutsu removal commands started, which left a gap, especially for worktrees with submodules and for Jujutsu workspaces.
- Archiving a Jujutsu workspace in a colocated repository (one with both `.jj` and `.git`) no longer deletes a Git worktree located inside its folder. Tempest now checks Git's worktrees as well as Jujutsu's before removing the workspace, keeping it and naming the worktree inside.
- **Automatic archiving no longer removes a worktree that switched to another branch while archiving.** When a pull request was merged or closed, Tempest checked that the worktree was still on the pull request's branch only before running the repository's archive script. If the script or something else switched the worktree to another branch (or detached `HEAD`) pointing at a commit in the pull request, Tempest removed the worktree anyway. Tempest now checks the branch again right before removing the worktree and keeps it, with a notice, when it is no longer on the pull request's branch.
- Retrying from the Archive or Delete worktree dialog after the worktree could not be removed (for example, when it was locked) no longer runs the repository's archive script a second time once the script has already succeeded. If the archive script itself failed, retrying still runs it again.
- An agent that asks for its worktree to be archived is now told of every busy tab when two terminals have the same ID, and cannot confirm a warning that another terminal was given.
- The check of submodules on an SSH host before a worktree is deleted or archived no longer sends raw Git errors back from the host, still counts damaged reflog entries as damaged, and no longer mistakes an initial commit whose subject resembles a reflog entry for a damaged log.
- **Worktrees are now matched to their own pull request when the branch was pushed under another name or to a fork.**
  - A branch pushed under another remote name (through a `remote.<name>.push` refspec, `push.default = upstream`, or `git push -u <remote> <local>:<remote-name>`) is looked up by that remote name in the sidebar, Session panel, **View PR in Browser** and PR Review. Before, Tempest could match a worktree to somebody else's pull request from a branch sharing the local name, or fail to find its own. Branches that only track the trunk they were created from continue to match by their own name.
  - The sidebar also checks each repository a worktree's branch is pushed to, so open pull requests in a fork, or from a fork into `origin`, show up. Before, it checked only `origin` unless a session listed them. Discovered fork pull requests are hidden when you switch branches.
  - Forks are compared by their full name (`owner/repo`) rather than only by account, so a pull request from another repository under the same account with the same branch name is no longer mistaken for the worktree's own. Forks renamed on GitHub continue to match even if the local remote still uses the old name.
  - Creating a local branch at an already-pushed commit no longer hides the pushed pull request, and under `push.default = current` or `matching` a same-second push tie resolves to the local branch name.
- **Pull request branch matching now includes worktrees on SSH hosts and follows the same fork rules as on this Mac.** Previously, a host worktree was missed until the background branch scan finished (or whenever that scan failed), and a local worktree on the same branch could be chosen in its place. Background branch scans, the Session panel, and **View PR in Browser** for host folders also matched branches against `origin` by name alone; they now check which repository the host branch is actually pushed to.
- **Update PR** (both locally and on SSH hosts) now pushes to the branch's configured push remote and remote branch name, verifies that this destination matches the linked pull request before pushing, and refuses when push configuration is unreadable, ambiguous, or targets a non-branch ref such as `refs/for/main`.
- **View PR in Browser** for numeric or otherwise ambiguous branch names (such as `123`, `#123`, or `+123`) now inspects matching candidates instead of stopping at a newer unrelated fork pull request, and background pull request lookups now drop stale results if a branch's push mapping changes while GitHub is being queried.
- **PR Review now finds the right local checkout of a pull request and keeps it up to date.**
  - A worktree checked out for another repository's pull request with the same number is no longer taken for this one's, for example in a clone with both a fork and an upstream remote. PR Review now verifies which repository the checkout belongs to, including for Jujutsu review checkouts.
  - It checks each worktree's live branch, so it no longer keeps matching a worktree you switched to another branch, or a Jujutsu workspace after its checked-out commit was no longer in its history.
  - Worktrees added, removed or linked while a pull request is loading are taken into account before it is shown, so a removed checkout is never briefly shown.
  - Changes to local repositories or branch labels update the checkout in place, without discarding a GitHub load in progress or making extra GitHub requests. The blast-radius scan starts over when a full refresh finds a different checkout.
  - Jujutsu merge working copies match by the bookmarks of both parents, a literal `?` or `*` at the end of a bookmark is kept, parent folder names containing `:` no longer make Git find an enclosing repository, and branch names that are not valid UTF-8 no longer match a similar pull request branch.
- **A worktree checked out from a pull request no longer briefly loses its pull request link when a sidebar refresh finishes late.** The sidebar reloads pull request checkouts from disk every 15 seconds. When a refresh began before a pull request was checked out, renamed, or archived and finished afterward, it put the older set back until the next refresh, which could stop branch pull request discovery from matching a newly checked-out worktree or bring back an archived worktree's entry.
- Fixed late pull request discovery acting on cached GitHub check and review results when **Merge when ready** is enabled; open and draft pull requests now fetch fresh status before acting.
- Fixed failed `gh pr create` commands in Claude and Codex sessions (such as when a pull request already exists) and MCP `create_pull_request_review` or PR body links from being attributed as newly opened pull requests.
- Fixed resumed agent sessions skipping their post-exit pull request scan if they had previously been scanned while inactive.
- Shell tabs opened in a folder on an SSH host now put `~/.local/share/tempest/bin` first on `PATH` after the shell's start-up files run whenever matching Tempest helpers are installed on that host, so running `tempest` (such as `tempest review` or `tempest agent launch`) works by name without manually editing shell configuration. Previously, only agent tabs received the helper directory on `PATH`, while shell tabs started with no `PATH` change and reported `command not found`. Hosts with missing, outdated, or unsupported helpers continue to start the machine's plain shell unchanged.
- **Automatic pickup no longer checks out a ticket on an SSH host when Tempest cannot confirm which machine that host's name leads to.** If herdr-core could not be asked for its list of hosts, returned a list that could not be read, or no longer listed a host by that name, checkout went ahead on whatever machine that name reached. Tempest now stops before sending anything to the host, tries another eligible host (or this Mac if the ticket can run here), and reports why if none can take it.
- Automatic ticket pickup now tells you which branch was kept when it rolls back an SSH host worktree or recovers an interrupted claim and the ticket's branch has moved (for example, after a prepare script committed on it before the agent failed to launch), or when the commit it started from was not recorded. The notice stays visible in the banner even when more than three tickets fail at once.
- Automatic ticket pickup and **Move Worktree to Host** now forget the previous repository's pull request state and watches—and, for **Move Worktree to Host**, the previous linked ticket—when creating a worktree on an SSH host at a path another repository previously used, while keeping pickup's own linked ticket and leaving other listed worktrees untouched.
- **Automatic fan-out placement no longer uses a clone on an SSH host whose remote has changed.** Before checking for or fetching the run's base commit, automatic fan-out placement now confirms that the remembered clone on a host is still the same repository (rather than a fork or another project put at the same path) and re-checks it before creating each contestant's worktree. When the clone no longer matches, that host is passed over and contestants go to another eligible host or stay on this Mac. Explicitly naming a host with `--place <host>` continues to use that host's clone, matching `tempest worktree create --place <host>`.
- **Agent launches, terminal start-up and fan-out runs now hide credentials in their errors.** This covers errors shown in the app, saved on fan-out contestants and in Agent Runs, and returned by `tempest agent launch` or `tempest worktree create --agent`, both when a launch is refused and when it may have started. Passwords and tokens are also hidden when a URL wraps across lines, when an error quotes a saved Keychain value on its own, and when an SSH host name or error code itself looks like a token. A secret found in one contestant's prepare, worktree or launch error is hidden in the others' as well, and terminal escape sequences are removed.
- **Scheduled Work and saved runs no longer show or keep credentials.**
  - Passwords, query tokens and other secrets from failed prepare scripts or launch errors are hidden in the app and in `tempest schedule history`, `tempest schedule list --json`, `tempest run list` and `tempest run show`. Older records that contain them are rewritten on disk when loaded.
  - `tempest schedule run` and the errors of `tempest schedule add`, `edit`, `enable`, `disable` and `remove` hide them too, as do failure notifications, schedule names and saved worktree paths. A secret recognized in one field of a record is also hidden where it appears on its own in another.
- **Passwords given on a command line are hidden in more forms** wherever Tempest hides passwords in text it shows or gives to agents: short options, as in `mysql -psecret`, `sshpass -p secret` or `redis-cli -a secret`; `--user=...` and `curl -u`, also attached (`-u<user:password>`), quoted, split over several lines, after `--next`, or run through `env`, `sudo` or `timeout`; and the same password repeated elsewhere in a captured `curl` trace.
- **Messages about SSH hosts and the folders on them now hide sign-ins, passwords and tokens.** This covers repository, clone and folder paths, and errors from Git, remote commands, `herdr-core` and the connection itself: when checking a clone, adding or removing a folder, searching or formatting files, uploading images or prompts, or when a prepare script cannot be started. Addresses written with JSON Unicode escapes (such as `\u0040` for `@`) or broken up by terminal escape sequences are recognized, and a sign-in whose password contains something like `password=` is hidden whole.
- **Sources in the Session panel now hide secrets that are not part of an address**, such as `Authorization` headers, API keys and other key-value credentials, both in what is shown and in the links that open when you click. Percent-encoded and YAML-quoted forms are recognized, and a secret found in one row is also hidden in the others.
- **Tightened key redaction in Change Review reports and PR understanding guides.** Previously, only exact copies of variables from Settings → Environment were replaced with `[REDACTED]` in failed reviewer errors; keys exported in the shell (such as `OPENAI_API_KEY` on an SSH host), keys quoted in a successful reviewer or checker reply, keys in errors reported inside a normal exit during PR guide generation or Ask, and keys broken up by terminal escape codes, line breaks, or JSON escaping could still be saved or shown. Tempest now strips both Keychain variables and secret-named shell environment variables—even when broken up or JSON-escaped—from Change Review replies, checker results, PR guide and Ask answers, and errors returned from normal exits.
- Architecture Gardener run reports and app messages now redact signed URLs, passwords in URLs, token-like URL paths, cookies, private keys, and other secrets from failed prepare scripts, verification commands, and run errors using the same secret filter as worktree prepare scripts. Previously, signed addresses like `https://example.com/file?X-Amz-Signature=...` and `https://user:password@host/` were saved and shown in full.
- When an agent asks for its worktree to be archived, what it is told no longer contains credentials: passwords and tokens are hidden in the names of busy tabs, unsaved files and running programs, on this Mac and on SSH hosts, and in Git or Jujutsu's error text when Tempest cannot check for uncommitted changes. That error text is also cleaned before it goes on the agent's terminal label.
- Notices about deleting a worktree or its branch now hide standalone tokens (such as `ghp_…` GitHub tokens) and other credentials in a checkout, worktree or repository path, and in host or Git errors. Before, such a token could be shown in full when a branch could not be deleted because it was checked out elsewhere, or when removing the worktree failed.
- Automatic ticket pickup now hides credentials in the saved labels of interrupted claims.

### Changed

- **SSH host and cloud worktrees now behave like local worktrees in the sidebar.** Removed the hover close (`×`) buttons from SSH host and Claude Cloud worktree rows in favor of right-click context menus matching local worktrees. Right-clicking an SSH host worktree or folder now offers **Copy Branch Name**, **Hide in Sidebar** / **Show in Sidebar**, **Mute Notifications** / **Unmute Notifications**, **Rename…** (display title), and **Archive…** (or **Remove Repository from Sidebar…** / **Remove from Sidebar** for main checkouts and plain folders). Archiving an SSH host worktree now opens the same confirmation dialog as local worktrees, with branch-deletion and uncommitted-change warnings. Claude Cloud worktrees also gained **Copy Branch Name** and **Hide in Sidebar** / **Show in Sidebar**, and hidden SSH host and cloud worktrees appear alongside hidden local worktrees under each repository's **Hidden** section.
- **Settings → Agents → New pull requests** defaults (Auto-fix, Merge when ready, and Auto-archive on merge or close) now apply only to pull requests opened by an agent session in the worktree or opened/linked through Tempest, not to pull requests Tempest merely discovers on GitHub for a worktree's branch.
- **The first time you open Tempest after this update, a paired phone loses its connection for about 15 seconds.** The part of Tempest that phones talk to has moved inside the app, and macOS has to be told where it is now. Tempest does that by itself, and your phone stays paired. If you restart the Mac after updating, phones cannot connect until you have opened Tempest once.

## [0.63.0] - 2026-12-31

### Added

- **Tempest now sends an agent's colors to a paired phone.** What a phone reads
  of an agent's screen and history comes with its colors, bold, dim, italic,
  underlined and struck-through text, so a phone app that supports it can show
  the agent as it looks on the Mac. There is nothing to turn on, and phone apps
  that do not know about colors work as before. History stays plain for agents
  that have ended, and usually for Claude in its full-screen mode.

## [0.62.0] - 2026-12-30

### Added

- **Tempest can start work for a paired phone.** A phone app that supports it can start an agent in one of your worktrees, or make a new worktree in a repository Tempest already has, with or without an agent. You choose the agent, model, effort and first prompt. The new worktree and agent show up in the sidebar without taking focus. A phone cannot add repositories, and cannot start anything on an SSH host.
- Agents started from a phone always keep their permission checks, even if the arguments you set for them in Settings turn those off. Claude starts in the default mode from your own Claude settings, or in plan mode. An agent whose checks cannot be guaranteed, such as Pi, is not started, and the phone is told why. The same holds for any agent that one starts with Tempest's tools or the `tempest` command line, and for Scheduled Work: it cannot add, change, enable or run a schedule whose agent works without those checks, and a schedule it adds, edits or enables keeps its permission checks on every run until you set that schedule to bypass them yourself. Your own schedules run as before.

### Fixed

- Launching Claude with a one-word prompt that is also the name of one of its commands, such as `update` or `mcp`, now sends it as the prompt instead of running that command.
- **Auto-archive on merge or close** could archive a worktree while an agent running without the background host (`TEMPEST_NO_DAEMON=1`) was still working or waiting at a prompt; it now waits until that agent is idle.
- **Merge when ready** could drop its post-merge notification if Tempest closed before sending it or before the updated watch finished saving, or after a restart if the agent list or an SSH host had not finished reconnecting yet; it could also retry sending after **Merge when ready** had been turned off. It now saves the watch before continuing after a merge, waits for those connections to be ready, keeps the notification pending until sent, avoids re-sending one already delivered to that agent on restart, and stops retrying once **Merge when ready** is turned off.
- Non-address secret redaction in failed prepare and archive script output now also hides space-separated CLI credential flags (`--token`, `docker login -p`, `curl -u`, `npm config set ...:_authToken`), raw multi-word or punctuation-bearing `env` lines (including values starting with `=`), repeated bare copies of an already-redacted secret in the same trace, qualified `*_PASS`, `*_PWD`, `*_PAT`, and `*_AUTH` variables, indented YAML secret fields, PGP armored private key blocks, short- and empty-payload JWTs, and letter-only `ptk_` / `hf_` tokens, while preserving plain-English `Authorization:` errors, JSON validation arrays like `{"errors":{"password":["This field is required."]}}`, next-line error codes after wrapped `Bearer` headers, and diagnostics after unclosed leading quotes on `env` lines.
- **Fixed how local oMLX Change Reviews hide, move and send the API key.**
  - Fixed a bug where local oMLX connection and authentication errors could show the configured API key in Change Review fallback notes or saved review metadata when the key matched part of the server address, appeared inside deeply nested JSON error text, or remained in `changeReviewLocalOmlx.apiKey` or `~/.omlx` settings while another credential was active.
  - Local oMLX API key redaction now decodes multi-level JSON-escaped error diagnostics (such as upstream JSON nested inside a JSON error string) while keeping unrelated escape sequences intact.
  - Fixed a bug where updating the local oMLX server address and API key in `config.json` right before or during a Change Review could send the new Keychain key to the previous local server address instead of the matching one.
  - Change Reviews that migrate a legacy `changeReviewLocalOmlx.apiKey` at review entry now retain the matching endpoint and model snapshot for local preflight instead of falling back to an earlier in-memory endpoint.
  - Development builds now retry migrating an installed profile's legacy `changeReviewLocalOmlx.apiKey` only when an initial first-launch seed failed to reach Keychain and the development profile still targets the seeded endpoint, preventing re-imports after deliberate Keychain deletion or into independent development profiles.
  - Compare-and-swap migration rollbacks now verify the Keychain entry still matches the stale key before deleting it, and atomic config writes preserve special Unix mode bits (`setuid`/`setgid`/`sticky`) on existing files when permitted.

## [0.61.0] - 2026-12-30

### Added

- **Inform the session when a pull request is auto-merged.** Once **Merge when ready** merges a pull request and GitHub confirms it is merged (including through a merge queue), Tempest sends a `[Tempest auto-merge]` message to the worktree's running agent session so it knows the pull request has landed. This also works for agents running without `herdr-core` (`TEMPEST_NO_DAEMON=1`), never interrupts an agent that is waiting for your answer, and is sent only once even if Tempest restarts. When **Auto-archive on merge or close** is also enabled, Tempest informs the session first and waits until the next check to archive so the agent has a chance to finish any post-merge wrap-up.

### Fixed

- Checking for updates no longer fails with "API rate limit exceeded" when
  something else on your network has used up GitHub's hourly allowance of
  anonymous requests. Tempest now reads a small file published with each
  release, which that limit does not cover.
- **Saved SSH host folders and repositories now remember the machine they were saved for.** Worktree sync, Add a Folder, worktree deletion, sidebar refreshes, pull request actions, and automatic placement verify that identity (the host's target and core ID) before sending saved paths. If a host name is reassigned to another machine, Tempest no longer sends the old machine's folder or repository paths to it, and flags the host in the sidebar until its old folders are removed. Add a Folder also checks the machine before asking whether a typed Windows drive or network share path matches an already-added folder that differs only in capitals.
- **Network share paths typed with backslashes now work in Add Folder on a
  Windows host.** Typing or pasting `\\server\share\App` failed as an incomplete
  path, even though `C:\Users\me` and `//server/share/App` were accepted. Folder
  suggestions and Tab completion now work under `\\server\share\` as well,
  stopping at the share root, while paths with backslashes on Linux and macOS
  hosts stay untouched.
- **Errors from a failed fetch or clone on an SSH host now hide passwords and tokens in more of the forms a server or Git can repeat them.**
  - Short passwords fused into identifiers, passwords shaped like URLs, and credentials in rewritten addresses or in JSON-escaped ones (`https:\/\/…`) are hidden.
  - So are tokens repeated with JSON string escapes (such as `\"`), split across lines that Git prefixes with `remote: `, re-encoded with `+` or percent-encoded spaces, or containing non-UTF-8 bytes in either hex case (such as `%ff` for `%FF`).
  - If the fallback lookup of a remote's address gets no answer, the error's details are withheld instead of risking a leak. Unrelated Git error lines stay visible when one line of a multiline password matches.
- Failed prepare scripts (on this Mac and on SSH hosts) and archive scripts (on this Mac) now redact secrets printed outside URLs—such as `Authorization` and `Cookie` headers, `Bearer` tokens, secret environment variable assignments like `NPM_TOKEN=...`, well-known provider tokens, JWTs, and PEM private keys—before showing output or returning it to agents. Previously only credentials inside URLs were hidden.
- Prepare-script warnings, host worktree relist and creation notices, and
  rebuilt image prompts or warnings no longer keep or repeat your Linear or
  ptrack key—or a worktree folder named after it—before saving to disk or
  showing notices, even after rotating keys.
- Tracker responses and saved issue links now redact case-normalized keys and
  shorter self-hosted ptrack keys, and looking up a saved link through Linear's
  Claude connector refuses non-identifier saved IDs without sending or echoing
  them.
- Automatic ticket pickup now gives up cleanly on waiting launches saved by an
  older version of Tempest rather than starting an agent with `[REDACTED]` or
  re-fetching their images, and no longer treats an 8+ character alphanumeric
  prefix as a safe bare ticket ID in failure notices.
- Pull request URLs containing embedded credentials or C1 control characters are now rejected before being included in auto-fix, check, or auto-merge messages to agents, and base branch names containing backticks are preserved verbatim.
- **Hardened credentials, permissions, locking, and parsing for Change Review on a local oMLX server.**
  - An API key left in `config.json` by an older version (`changeReviewLocalOmlx.apiKey`) is now kept across unrelated Settings saves until it has been moved to the Keychain, even when `changeReviewLocalOmlx.endpoint` is invalid. The move also happens when running `tempest review backend`, during paid Change Reviews, and when a Change Review is cancelled at entry, and a development build tries again on later launches if the Keychain was locked on the first.
  - A Keychain unlock prompt during that move no longer blocks unrelated Settings or CLI saves.
  - Saving `config.json` now preserves existing file permissions, and makes the file readable only by you (`0600`) while such a key remains in it.
  - Credentials embedded in a rejected `changeReviewLocalOmlx.endpoint` are now redacted before saving `config.json` or its backups, including passwords containing `/`, `?`, or `#`, mistyped schemes, query and fragment values, and values that are not text. The endpoint is still refused as invalid.
  - Reviews that reach the same local server through different loopback addresses (`127.0.0.0/8` or IPv6) now take turns, including with an older Tempest still running during an upgrade.
  - Redacting the API key in review findings now catches JSON-escaped quotes, backslashes, and Unicode surrogate pairs, and leaves unrelated escape sequences in quoted code as they were.
  - A reply from the local model that wraps its answer in a JSON array is now refused as malformed even when prose comes before it.

## [0.60.0] - 2026-12-29

### Added

- **The Session panel works for folders on SSH hosts.** Show it with the new
  button at the right of the host toolbar, or with the same shortcut as for a
  worktree on this Mac. It shows what the agent on the host has done: how full
  its context window is, its ticket and plans, the files it changed, what it
  looked up, the folder's branch and changes, and its pull requests with their
  checks and watch options. Clicking a changed file opens it from the host with
  the session's changes marked. Nothing needs to be installed on the host. Hosts
  that run Windows are not supported yet.
- **Change Review can now run its verification and harm-ordering stages on a local oMLX
  server.** Under Settings → Agents → Change Review (or via
  `tempest review backend local-omlx`), switch between **Paid frontier (default)** and **Local oMLX (Qwen4
  hybrid)** at any time without restarting, with configurable loopback endpoint (default
  `http://127.0.0.1:8989`) and model ID (default `Qwen4-35B-A3B-8bit`), or override for
  a single run with `tempest review --backend local-omlx`. When a change is reviewed
  again, the check of whether earlier findings still stand runs there too. Discovery,
  pairing, request-reading checks, and the opt-in second-opinion shadow trial remain on
  paid frontier models. If oMLX is unreachable, the configured model is unavailable, or
  part of the local work fails, Tempest falls back to paid models for what is missing
  and adds a note to the report. Saved review reports also record which backend and
  model ran each of these stages. If your server needs an API key, Tempest reads
  `OMLX_API_KEY` from the Keychain or the environment, or the key in
  `~/.omlx/settings.json` or `~/.omlx/config.json`, and does not keep it in its own
  `config.json`. Reviews that use the same server take turns, and the local model is not
  shown untracked or ignored files.

### Fixed

- Archiving a worktree no longer asks about commits in a submodule that has none of its
  own only because it uses Git's reftable storage, or because Finder left a `.DS_Store`
  file among its worktrees. Automatic archiving no longer waits for these either.
- **Deleting or archiving a worktree warns about a submodule's unpushed commits in many
  more cases.** They were deleted without a word when:
  - Git had dropped the commit from the submodule's log, which could happen to a tagged
    commit once Git had cleaned up old entries, to an amended commit that the submodule
    was still on, or in a submodule that uses reftable when Git was set to drop log
    entries sooner than after 30 days;
  - the submodule's log was damaged, or the commit was made in a damaged worktree of the
    submodule or that worktree was still on it;
  - the submodule uses reftable and the commit's subject ended like an entry in one of
    Git's logs, such as `Parse Jo <jo@example.com> 1700000000 +0000`. In any other
    submodule, such a commit kept automatic archiving from removing the worktree even
    after it was pushed;
  - the submodule had been taken out with `git rm --cached` and its folder was still
    there;
  - the submodule had left the commit with `git reset`, and only the worktree's
    repository, an earlier commit of it, or an outer submodule that is not checked out
    still pointed to it.

  This also goes for worktrees on SSH hosts. Where damage keeps Tempest from telling
  what a submodule has, or on an SSH host a folder name that is not UTF-8, it now says
  so. Automatic archiving keeps a worktree with such damage.
- **Archiving no longer asks about commits in a submodule that has none of its own only
  because Git has cleaned up its logs.** This happened when the submodule had a worktree at
  a tag that is on no remote branch.
- **A pull request is no longer taken for a worktree's own because its branch has the
  same name in another repository.** In a repository with both a fork and the original
  as remotes, for example, the sidebar and the Session panel could show such a pull
  request, **View PR in Browser** could open it, and Auto-fix could send its feedback to
  the worktree's agent. Tempest now checks which repository the worktree's branch is
  pushed to. `remote.pushDefault` and a branch's own `pushRemote` in Git's settings
  count for this, also when you work with both Git and Jujutsu. When there are several
  remotes and nothing shows where the branch is pushed, for example before its first
  push, the name alone is no longer enough. A pull request that was already taken for a
  worktree's own in this way is let go of, and **Merge when ready** is turned off for
  it. One that a session there opened, or that you open or link with Tempest from now
  on, stays.
- Turning **Merge when ready** off now also stops a merge that Tempest is still
  preparing, instead of only later ones.
- A pull request is now matched to its worktree also when Jujutsu shows the
  bookmark with a mark, such as `topic*` after it has moved.
- **Auto-fix no longer sends a pull request's feedback to an agent that only mentioned
  it.** With the Session panel open, a Pi, Antigravity or Mistral Vibe session that
  named one of your recent pull requests could be taken for the one that opened it, when
  no worktree was on its branch. The panel still lists it. A Claude or Codex session
  that only searched for or quoted `gh pr create` is no longer taken for one that ran it
  either. Auto-fix, Merge when ready and the other pull request defaults also no longer
  turn on for a pull request a session only mentioned because a worktree is on its
  branch.
- The Session panel no longer shows passwords and tokens in the addresses under
  Sources: sign-ins, everything after a `?`, and parts of the path that look like
  a token are hidden. Clicking one still opens the full address. Errors about SSH
  hosts hide them too.
- **A ticket that was just picked up no longer disappears from the sidebar for a few
  seconds.** The sidebar reads every 15 seconds which ticket each worktree is for. When
  that began before automatic pickup took a ticket and ended after, the worktree lost its
  ticket until the next time, and the sidebar went from "Auto 1/1" back to "Auto 0/1", as
  **Settings → Linear** and **Settings → ptrack** did with "1/1 active". The same could
  happen to a worktree you had just made from an issue or renamed, and the ticket of one
  you had just archived could come back.
- Two worktrees linked to tickets with the same identifier (such as one from Linear and one from ptrack, or two started by hand from the same ticket) now count as two taken places in the sidebar, in Settings, and when automatic pickup checks whether the repository has room. Before, the sidebar and Settings showed them as one while pickup counted two and took no more tickets.
- Uncertain-ownership deletion notices and path-resolution timeout errors on SSH hosts now hide sign-ins (including scheme-less folder sign-ins), queries, tokens and escape-sequence-split schemes in the folder's path.
- Archiving a worktree that contains nested worktrees now hides queries and tokens in a nested worktree's path even when the address scheme starts in the outer worktree's path.
- Notices and errors that name a folder on an SSH host no longer show a sign-in, query or token when an address in the folder's path has a single slash (such as `https:/…` after POSIX path normalisation), sits inside an `ssh://` path, or contains spaces, quotes or line breaks. Before, those paths were not recognised as addresses and were shown in full.
- **A worktree automatic ticket pickup made on an SSH host no longer goes missing from the
  sidebar when its launch could not be recorded beforehand.** When saving the pending launch
  failed (for example, because its mark file could not be created) and the worktree on the
  host could not be removed either, Tempest started the agent at once without keeping a
  record until the worktree was saved to `hosts.json`. If Tempest quit before then, the next
  run did not list the worktree in the sidebar. Tempest now records the started launch once
  the agent is running, whether or not the ticket has images, so the next run still lists
  the worktree without starting a second agent.
- **Waiting automatic-pickup launches are no longer lost when
  `linear-pending-launches.json` cannot be read or was written by a newer version.**
  Before, if the file could not be read or held invalid JSON, recording the next ticket
  replaced it with only the new launch, and the next write dropped any entry or field
  that was not understood. Tempest now refuses to overwrite a file that it cannot read,
  that is not valid JSON or that has duplicate entry keys, and handles the new ticket as
  when saving the record fails (removing its worktree, moving the ticket back and
  showing why, or starting its agent at once if the worktree cannot be removed). It
  keeps entries and fields it does not understand, and does not let a new launch
  overwrite an entry whose key disagrees with its `worktreePath`.
- **Quitting while automatic ticket pickup is cloning a repository on an SSH
  host, creating its worktree, or running a local prepare script no longer
  strands the ticket In Progress without an agent.** Previously, Tempest only
  recorded a pending launch after a host finished cloning, creating, and listing
  the worktree—and on this Mac only after the repository's prepare script had
  finished—so quitting in between left the ticket In Progress with no agent and
  any newly cloned host repository missing from the sidebar. Tempest now records
  the claim before cloning or creating a worktree; on the next run it returns an
  interrupted ticket to its previous status (unless it was already moved or
  claimed elsewhere), adds any finished host clone to the sidebar, and cleans up
  any half-created worktree once its machine is reachable. On this Mac, the
  launch is now recorded before the prepare script runs, so quitting during a
  long prepare script re-runs the script and starts the agent on the next launch
  just as it does on SSH hosts.
- Automatic ticket pickup no longer leaves a duplicate agent tab when a ticket's
  agent could not be started at first (for example, after losing an SSH host
  while preparing the worktree) and a later check resumes it. Opening such a
  worktree before its agent resumes now opens a shell tab instead of starting an
  agent without the ticket's prompt.
- **Automatic ticket pickup no longer runs a host prepare script when a launch
  could not be saved and its worktree could not be removed.** Before, if
  Tempest could neither save the launch record nor remove the new worktree on
  the SSH host, it still ran the repository's prepare script before starting
  the agent; quitting during that script left the ticket In Progress with no
  agent and nothing on record to recover it. Tempest now skips the prepare
  script in that case, starts the agent at once (as it already does without
  copying issue images), and tells both you and the agent that the prepare
  script was not run.
- Error messages and failed prepare or archive script output no longer hide the
  error text between a web address and a later `@` that starts a word, such as a
  scoped package name (`@team/tool` or `@team/tool@1.2.3`). Before, a line like
  `GET https://registry.example/pkg returned 403 while installing @team/tool`
  was shown as `GET https://…@team/tool`, losing the address and the 403.
  Sign-ins, queries, and tokens in the address are still hidden, including
  passwords containing or ending in spaces.
- Errors from Git and Jujutsu about repositories on this Mac now hide sign-ins, queries,
  and tokens in any addresses they name, matching what Tempest already did for SSH hosts.
  Before, failing commands such as listing worktrees, archiving or deleting a worktree,
  fetching or pushing in the Git view, or starting a fan-out run could show or return
  credentials from an address that Git or Jujutsu printed in its error.
- Automatic ticket pickup no longer shows your Linear or ptrack key in notices,
  **Settings → Linear**, **Settings → ptrack**, the title bar's tooltip, or
  resumed agent prompts when resuming, failing to start, or listing a ticket
  launch saved by an earlier version whose ticket ID, title, prompt, worktree
  name, or saved warnings repeated the key—including after rotating keys,
  signing out, or switching Linear to its Claude connector. Tempest puts
  `[REDACTED]` in its place.
- Looking up a saved Linear or ptrack issue link no longer repeats the tracker's
  key in not-found or server-mismatch errors, even when normalized to uppercase
  or after signing out of ptrack.
- Automatic ticket pickup now shows a notice again when a ticket fails with the
  same error after its five-minute skip ends, even if no check ran while it was
  skipped—for example after the Mac slept, while automatic pickup was paused,
  or while the global limit on active agents was reached. Before, Settings, the
  sidebar, and the title bar showed the error, but no notice appeared.
- Choosing **Check Now** (or **Check for Linear Tickets** / **Check for ptrack Tickets**),
  saving **Repository Settings**, or switching automatic pickup off and back on in the
  sidebar while a check is already running now retries any ticket that failed in that check
  once it ends, instead of skipping it for five minutes and leaving its old error in
  **Settings → Linear** or **Settings → ptrack**.
- Failed-fetch warnings when creating a worktree on an SSH host no longer show a password or other secret from an address rewritten by Git's `url.*.insteadOf` settings when the host's clone has no remote named `origin`. Before, when `origin` was not a configured remote, Tempest only hid words that looked like tokens, so a password repeated by the server could appear in the warning.
- Errors from a failed fetch or clone on an SSH host now hide tokens that start or end with
  `+` in a remote address's query — or with whitespace in its query, fragment, or sign-in —
  even when the server trims those spaces before repeating the token (as long as at least
  eight characters remain). Before, a token such as `?token=swordfish+` could appear in the
  error message if the server trimmed the trailing space before reporting it.
- A worktree on an SSH host that is gone together with its repository can be taken
  out of the sidebar with Delete again.
- **Keep this one works for fan-out contestants on an SSH host that are not in the
  sidebar yet.** They were shown and treated as deleted. **Agent Runs** and
  **Keep** ask the host now, and say so when it does not answer. A contestant whose
  folder is gone is no longer kept.
- A busy SSH host is less likely to have a worktree shown under the wrong
  repository, or with the branch of another worktree.
- **A new worktree's folder on an SSH host is no longer named after a password.** When
  a repository there was in a folder named like its address, sign-in included, its
  worktrees' folder had the sign-in in its name too, which the sidebar, `tempest` and
  agents' tools show. Worktrees that exist already keep their folders.
- **Keep this one** deletes the contestants on this Mac when the one you keep is on an
  SSH host. It said that the kept worktree was missing.
- `tempest` commands with `--json` no longer print the control characters U+007F to
  U+009F as they are when a script's output or a file name has them in it. In some
  terminals these could change colors or move the cursor. They are now written as
  escapes such as `\u009b`, and a program that reads the JSON gets the same text as
  before.
- A repository on an SSH host is no longer linked to the wrong one on this Mac when
  their remotes differ only in capitals, such as `team/App` and `team/app` on your own
  Git server, where these can be two repositories. New Worktree could use the wrong
  clone then. On GitHub, GitLab.com, Bitbucket and Codeberg, which ignore capitals, such
  addresses still match. If your own server ignores them too, write the remote the same
  way on both machines. A repository that was already linked to the wrong one stays so
  until you remove it from the sidebar and add its folder on the host again.
- New Worktree no longer fails with "… is out of reach" when the host that **Automatic**
  chose disconnects while Tempest is still deciding where the worktree goes. Tempest
  decides again by itself, and makes it on another connected host with room or on this
  Mac. A host you choose by name still has to be connected.
- **Automatic** in New Worktree no longer chooses an SSH host when Tempest has lost its
  connection to herdr-core, or when herdr-core has not said for about 10 seconds which
  hosts are connected. It went on naming and choosing a host that could be long gone,
  which could end in an error. The worktree is now made on this Mac until herdr-core
  says again which hosts are connected, and the dialog says why. You can still choose a
  host yourself.
- When a fan-out run ends early, its error always names the earlier agents that may
  be running although their launch failed. Before, `tempest run fan-out` could leave
  them out if the reason for the failure had an unfinished terminal escape sequence in
  it, for example from a folder with an escape character in its name.
- The counts of what a worktree changed no longer include a generated or vendored file that
  was deleted together with its `linguist-generated` or `linguist-vendored` rule in
  `.gitattributes` when Git is older than 2.40. This was so for worktrees on SSH hosts, as
  compared in Agent Runs (Ubuntu 20.04 and Debian 11 have such a Git), and on this Mac.
- **A busy Mac is no longer taken for a free one when herdr-core stops telling of its
  agents.** When this Mac was at its limit of agents and herdr-core could not list them
  a second time, after listing the SSH hosts, `tempest worktree create` made the worktree
  on this Mac without a word, though a host may have had room. The agents now count as
  they were listed the first time, so the worktree goes to a host with room, or the note
  says why it does not. The same goes for the `create_worktree` tool that agents use.
  Fan-out runs, which show no such note, choose their hosts in the same way.
- **An answer of herdr-core's without a list of its terminals is no longer taken for
  there being none.** A tab opened at that moment started its program or agent a second
  time, and now says that herdr-core did not say which terminals there are.
  `tempest worktree create` and the `create_worktree` tool took a Mac that was busy with
  agents for a free one, and now go by the agents that were listed just before.
- **`tempest worktree create` says so when the SSH hosts could not be listed.** When
  this Mac was busy and Tempest could not find out which hosts are connected, or could
  not read what it was told about one, the note on where the worktree was made said that
  no SSH host had room, though one may have had. The worktree is still made on this Mac,
  but the note now says that the hosts, or some of them, could not be listed. The same
  goes for the `create_worktree` tool that agents use.
- When two worktrees are made at the same moment and this Mac has room for only one
  of them, the other now goes to an SSH host with room. Before, `tempest worktree create`
  and agents' `create_worktree` could make both on this Mac, and say that no host has room
  without having asked any.
- **Deleting a worktree on an SSH host no longer deletes stashes and commits in its
  submodules without a warning.** When a worktree had uncommitted changes, **Keep this
  one** and the sidebar's Delete asked about those only, and then deleted everything in
  its submodules too. They now also say if a submodule has commits or stashes that are
  on no remote branch. If one turns up after you were asked, the worktree is kept.
- **Keep this one names everything that would be lost in one question.** For a worktree
  on this Mac with uncommitted changes, it asked about a submodule's commits and stashes
  only after you had confirmed the changes and the repository's archive script had run.
- **A ticket that waits for an SSH host no longer blames your settings when herdr-core
  does not say which hosts are connected.** When herdr-core answered without a list of
  hosts, or listed one that this version of Tempest cannot read, that has no name, or
  without saying whether it is connected, **Settings → Linear** and **Settings →
  ptrack** said that no connected host takes new worktrees, or that the host did not say
  which operating system it runs. They now say that herdr-core did not say which hosts
  are connected. An agent that waited to be started on such a host could be given up, as
  if the host had been removed; it now goes on waiting. In the same cases, the note that
  `tempest worktree create` and the `create_worktree` tool give on a busy Mac no longer
  says that no SSH host has room, but that not every host could be listed. A host that
  loses its connection before Tempest asks what it runs is no longer blamed for not
  saying so either.
- When herdr-core answers without a list of your SSH hosts, Tempest no longer takes them
  all for removed, which stopped their port forwards and had the sidebar call them
  "No longer one of the hosts". They now stay as herdr-core last listed them.
- **A message from your phone to an agent on an SSH host can no longer run in a
  shell after it was withdrawn.** A message that waited there for something half
  typed was still typed after Tempest had given it up, even if the agent had
  become a shell by then and "Allow typing into shells" was off. It is now
  withdrawn on the host too, also when you remove the phone, or when the host
  hears nothing from the Mac for ten seconds.
- **With Draft replies to reviews on, review comments are no longer held back or lost
  while a Claude tab connects.** A comment found at the very moment the worktree's
  Claude tab connected could be held back until that tab connected again, and comments
  could be held back or lost when a second tab connected (or its tab was restarted)
  while the first was still being sent the ones that had waited for it. Every connected
  tab now gets every new comment right away, comments one tab did not get go to another
  that is connected, and the newest comments are no longer the ones dropped when very
  many wait.
- Review comments that were still being passed on when you turned **Draft replies to
  reviews** off for a worktree are now dropped. Before, they could still reach the next
  Claude tab that connected there, or come back when it was turned on again.
- New Worktree on **Automatic** no longer passes over a machine that has room for one
  more agent. A worktree made in the last ten minutes that no agent had opened in yet
  was counted as two agents starting on its machine, so an SSH host with a free slot
  could look full, and the worktree was made on a busy Mac. This Mac could look busy
  in the same way.
- A worktree that was not made after all no longer goes on counting as an agent starting
  on its machine for up to ten minutes, which could send the next worktree elsewhere.
  This happened when you closed **New Worktree** while Tempest was still deciding where
  the worktree goes, or while it was being made and making it then failed. It also
  happened, for a deleted worktree too, when another Tempest process was slow to finish
  with the list of worktrees being placed.
- Before it has measured this Mac, New Worktree no longer says "It is made here
  unless this Mac is busy" when **Automatic** could not choose a host anyway:
  because herdr-core is not answering, or because none that it may choose is
  connected. It says so, and that the worktree is made here.
- An access token that Claude Code repeats in an error is now hidden whichever terminal
  escape sequences or malformed color codes are before or inside it. With some unusual
  ones, all or part of it could still be shown.
- Messages to agents, the errors Tempest and the `tempest` command show, titles and
  descriptions of issues, review comments, CI logs and custom instructions no longer
  lose the text after a terminal escape sequence that was cancelled partway. Messages
  and the errors of failed launches and fan-outs also no longer keep a stray letter from
  some of the shorter sequences, and the errors and page text the `tempest` command
  shows no longer have the text of 8-bit sequences in them, such as a window title.
- The name of the sender's worktree is now cleaned of terminal escape sequences and line
  breaks in the header of a message to an agent, as the message itself is.
- What Agent Runs counts as changed in a worktree on an SSH host is now right for files with
  the character `�` (U+FFFD) in their name. Files like that marked `linguist-generated` or
  `linguist-vendored` in `.gitattributes` were counted although they are to be left out, new
  ones were not counted at all, and none of them was in the list of changed files.
  They are still counted as before when another changed file has a name that is not valid
  UTF-8, as Tempest cannot tell the two kinds of name apart then.
- **A ticket that waits for an SSH host now also goes to a host that connects while Tempest
  is choosing one.** Tempest only looked at the hosts that were connected when it began. If
  one of them was lost and another connected before it was done, the ticket waited, and
  **Settings → Linear** or **Settings → ptrack** said that no connected host takes new
  worktrees although one did. A host that is lost while Tempest is still asking the hosts
  which operating system they run is no longer chosen.
- **Forward SSH agent** now stops as soon as Tempest finds that its connection to
  herdr-core has ended, also when it was only just starting. Before, your ssh-agent
  could stay forwarded to a host, or still start to be, for a few seconds. It is
  forwarded again once herdr-core says that the host is connected. Until then, Settings
  → SSH Hosts no longer says "Starting…", but that your ssh-agent is not being forwarded
  and that Tempest is waiting for herdr-core to say which hosts are connected.
- **Deleting or archiving a worktree warns about work in repositories that Git
  ignores.** A submodule that a commit had taken out, with its folder in `.gitignore`,
  was deleted with its stashes and unpushed commits, and nothing spoke of it. So was any
  other repository in an ignored folder, such as a clone in `vendor/`. Tempest now looks
  in ignored folders too and asks first, on this Mac and on SSH hosts, also when the
  worktree has no uncommitted changes. It also finds bare repositories there,
  repositories whose Git directory is kept elsewhere in the same worktree, and
  deinitialized submodules of an ignored clone, and it names uncommitted edits
  separately from commits and stashes. Automatic archiving and agents leave such a
  worktree until you decide.
- **Keep this one** and deleting a worktree on an SSH host can now delete a worktree without
  uncommitted changes whose submodule has stashes or unpushed commits, once you confirm that
  they are lost. Before, Git refused, and the message did not say what was in the way.
- Before a worktree on an SSH host is deleted, Tempest also counts uncommitted changes that
  the Git settings there leave out of `git status`.
- The checks before a worktree is deleted or archived no longer show credentials from a
  nested repository's `git status` error, and what an SSH host sends of a submodule's
  log no longer includes commit subjects, addresses, branch names or author names.

### Changed

- When a message from your phone is withdrawn while it waits to be typed, the
  phone now also says that it may or may not have been typed before that. It
  used to say only that the message was withdrawn, although it could have been
  typed a moment earlier.
- Messages from a phone to an agent on an SSH host are refused while a
  herdr-core older than 0.1.20 is running on that host, because it would type
  them even after they were withdrawn. Nothing is typed, and the phone shows the
  command that updates it, to run in a terminal on the Mac
  (`HC_SESSION=tempest hc machine update <machine>`). Keys, stopping an agent and
  typing in the live terminal still work.

## [0.59.0] - 2026-12-28

### Added

- **Change Review works on SSH hosts.** An agent in a folder on a host can now
  review its change there, before a pull request or when you ask, as **Settings →
  Agents → Change Review** says. `/tempest:change-review` works in Claude Code,
  Antigravity, Pi and Mistral Vibe on a host, `tempest:change-review` in Codex, and
  `tempest review` in a shell there. The review runs on the host with the Claude and
  Codex installed on it, so at least one of them must be signed in there. Reports
  stay on the host. Update the host's helpers in **Settings → SSH Hosts** and start
  the agent again to get it. **Review Changes** in the app is still for worktrees on
  this Mac.

### Fixed

- **Archiving a worktree no longer deletes files written after Tempest looked for
  uncommitted changes.** A file written while the worktree was being archived, for
  example by the repository's archive script or by a command that was still
  running, was deleted with it, and nothing said so. Tempest now looks again right
  before it removes the worktree. If changes turned up that nobody agreed to lose,
  the worktree is kept: the Archive and Delete dialogs ask whether to discard them,
  and a notice tells you when a worktree was being archived because an agent asked
  or because its pull request was done. Windows that show the worktree get its tabs
  back. Automatic archiving goes on once the changes are dealt with. If your archive
  script leaves files behind on purpose, have it write them outside the worktree or
  to files that Git ignores, or Tempest will ask each time.
- **Archiving a worktree no longer loses unsaved edits, or commits that only a
  submodule has.** While a file has unsaved changes in the built-in editor, the
  Archive and Delete dialogs ask you to save or close it first. When a submodule has
  commits or stashes that are on no remote branch, the dialogs say so before anything
  is ended, and an agent that asks for the archive is told. Automatic archiving waits
  in both cases. **Keep this one** asks about a submodule's commits too, when you
  confirm that a worktree's uncommitted changes can be deleted.
- **Archiving a worktree no longer deletes a branch that got a new commit in the
  meantime.** When a pull request was done, automatic archiving checked that its
  commits were all in the pull request and then deleted the branch by name. A
  commit made in between, for example by another Git client, was deleted with it.
  Tempest now deletes the branch only if it is still where it was when it was
  checked. Otherwise the branch is kept, and a notice says so. The Archive and
  Delete dialogs do the same for commits made after the dialog opened, also by the
  repository's archive script.
- **Archiving a worktree no longer deletes another worktree that was made inside it in
  the meantime.** Tempest keeps a worktree that has other worktrees in its folder, but
  looked for them only before the archive began. One that the repository's archive
  script, or a command still running, made after that (for example in
  `.claude/worktrees`) was deleted with the outer one, along with its uncommitted
  files. Tempest now looks again right before it removes the worktree. If there is one
  inside, the outer worktree is kept, and the Archive or Delete dialog, or a notice,
  tells you which one it is. This also finds Jujutsu workspaces that were made outside
  Tempest's own folder, with Jujutsu 0.40 or newer.
- A worktree whose folder could only be deleted in part is archived, with a notice
  that says where the rest is.
- Quitting Tempest while a worktree is being archived, or while the dialog asks about
  changes that turned up, no longer loses the tabs in its other windows.
- A reply to a review comment that could not be posted while its worktree was being
  archived says so and can be sent again, if the worktree is kept. It stayed at
  "Approved".
- **Keep this one runs the archive script once per worktree.** If the script left
  uncommitted changes, confirming that they can be deleted ran it a second time.
- **"Run with Several Agents" tells you which agents may be running when a run
  ends early.** If the worktree of a later contestant could not be made, the
  dialog showed only that error, and not that an earlier contestant's agent may
  be running although its launch failed. It now names that agent too, so that
  you can look for it before you start the run again.
- **A change review's report no longer has a key in it when a reviewer prints one.**
  If Claude or Codex failed and repeated its key in the error, the key was saved with
  the report and shown to the agent that asked for the review. It now says
  `[REDACTED]`. This covers the variables you set for each agent in **Settings →
  Environment**, on your Mac and on SSH hosts.
- Reviewers on an SSH host no longer get access to the browser panes of the terminal
  the review was started from.
- **Tempest's tools work properly in Codex on an SSH host.** Codex did not tell them
  that they were on a host, so they behaved as if they were on your Mac and could not
  find the host's agents.
- **Delete Worktree on an SSH host removes only the folder it asks about.** For a
  worktree whose path goes through a symlink, the link could have been pointed at
  another worktree since Tempest last checked, and that one was deleted. The
  question now names the folder and branch the link leads to, and only that
  folder is removed. If it cannot be deleted, it stays in the sidebar with its
  ticket.
- A worktree on an SSH host that is reached through a symlink no longer keeps the
  ticket and pull request of another repository's worktree that was there before.
- Adding a folder on an SSH host that is already in the sidebar through a symlink
  goes to it, instead of listing it a second time.
- **A slow SSH host, or a disk on one that hangs, no longer upsets the list of a
  repository's worktrees.** One worktree on a disk that hangs kept all the others
  from being listed. When the host did not say in time whose worktree is at a path,
  Tempest could also list it for a repository that no longer has it, and Move
  Worktree to Host could update another repository's branch there. Tempest now waits
  only a few seconds, lists what the host told it about, and leaves the rest as it
  was until the host answers.
- A worktree on an SSH host that is deleted while Tempest is checking on it no
  longer stays in the sidebar as a plain folder.
- Tabs stay open when a clone made with `--separate-git-dir` takes the place of a
  deleted worktree on an SSH host. It is shown as a plain folder.
- **Move Worktree to Host** chooses another name when there is already something
  in the place of the new worktree, such as a worktree of another repository. It
  could fail part way before. It also works when a folder or branch on the host has
  a name that is not valid UTF-8.
- **Automatic** in New Worktree no longer chooses an SSH host that disconnected
  while the dialog was open. It said the host was out of reach, and submitting
  again failed the same way. The worktree now goes to another connected host
  with room, or is made on this Mac, and the dialog says which.
- When this Mac is busy and the load of an SSH host cannot be read, New Worktree
  no longer says that no host has room. The worktree is still made on this Mac,
  but it now says which host's load could not be read. `tempest worktree create`
  and agents' `create_worktree` say the same.
- **A ticket that waits for an SSH host says why when Tempest could not find out
  about the hosts.** With a ticket labelled `linux`, `windows` or `macos`,
  **Settings → Linear** and **Settings → ptrack** said that no such host was
  connected and took new worktrees, even when one was and did. They now name the
  hosts that did not say which operating system they run, and say so when Tempest
  could not get the list of hosts.
- **A password in an address with escaped slashes is left out of messages about
  tickets on SSH hosts.** In the name of a host or of a folder on one, an
  address written as `https:\/\/user:password@…` was shown whole.
- A repository on an SSH host is linked to the one on this Mac when their
  remotes write the same IPv6 address in different ways, such as `[2001:db8::1]`
  and `[2001:db8:0:0::1]`.
- A repository on an SSH host that was in the sidebar before you added the same
  one on this Mac is linked to it when their Git server's address is IPv6, also
  if an earlier version of Tempest saved it.
- `tempest worktree create` shows a tab in a repository's name as a space, in its
  first line and in the note about where the worktree was made. Before, the tab was
  printed as it is, so the name was pulled apart and output split on tabs got an
  extra field. Names and titles in Tempest's other messages are shown the same way.
- **A message from your phone can no longer run in a shell after it was
  withdrawn.** With herdr-core older than 0.1.20, a message that waited for
  something half typed on the Mac was still typed after Tempest had withdrawn
  it, even if the agent had become a shell by then and "Allow typing into
  shells" was off. Tempest now refuses messages from a phone to agents on the
  Mac while such an old herdr-core is running, types nothing, and says how
  to update it (`HC_SESSION=tempest hc update` in a terminal on the Mac). Keys,
  stopping an agent and typing in the live terminal still work.
- When a message from your phone to an agent on an SSH host is given up while it
  waits to be typed there, for example because the agent became a shell, the
  phone is no longer told that it was withdrawn. It cannot be taken back from
  the Mac, so the phone now says that it may still be typed.

### Changed

- **The Archive and Delete dialogs say whether the worktree has uncommitted
  changes.** Until now they gave the same warning for every worktree.
- **On an SSH host, filing a follow-up as a ticket always asks you where it goes,**
  unless you have said. If the host had old Tempest settings of its own for the
  repository, the agent could file it with the wrong team without asking.
- `tempest review --worktree` on an SSH host takes the folder as Tempest shows it,
  such as `ssh://my-host/home/me/project`.
- **If the agent that checks a review's findings cannot be reached, a reviewer that
  finished checks them.** When Claude was installed but not signed in, for example,
  every finding was reported as not checked.

## [0.58.0] - 2026-12-28

### Added

- **Jujutsu repositories with a `.git` folder can have worktrees on SSH hosts.**
  New Worktree now offers **Where** for them, and `create_worktree`, fan-out runs
  and automatic pickup can use a host too, as for a Git repository. On the host
  the repository is a plain Git clone with Git worktrees, so `jj` is not needed
  there; worktrees on this Mac are still made with `jj`.
  - A worktree on a host starts from what was pushed, not from your local
    commits. A bookmark chosen under **Start from bookmark** is where the new
    branch starts; one that was never pushed is refused before the repository is
    cloned. **Automatic** does not choose a host when the bookmark has commits
    you have not pushed.
  - `jj` commands in the prepare script do not work on a host: New Worktree says
    so when one is chosen. Agents started there with a prompt are told to use
    git.
  - Turning on colocation (`jj git colocation enable`) makes hosts available for
    a repository without restarting Tempest.
- **Choose which SSH hosts Tempest may use for a repository.** A host can be the
  right system and still lack what one repository needs to build, such as Xcode,
  `cargo` or a database. Until now the only way to keep that repository's work
  off it was to untick **Take new worktrees and tickets when this Mac is busy**,
  for every repository. Repository Settings now has **SSH hosts Tempest may
  choose**: **Any host** (as before), **Only selected hosts**, or **This Mac
  only**. It is there before you have any host, so you can keep a repository's
  work on this Mac before you add one.
  - It counts wherever Tempest picks the machine: tickets picked up
    automatically, **Automatic** in New Worktree, `tempest worktree create` and
    agents' `create_worktree`, and fan-out runs. A host still has to take new
    worktrees in **Settings → SSH Hosts** as well.
  - When no host is left for it, the work stays on this Mac. A ticket labelled
    for a system this Mac does not run is left in the tracker instead, and
    **Settings → Linear** or **Settings → ptrack** says why. If it waits because
    the selected hosts are busy, the other hosts with that system, which
    Repository Settings leave out, are named too.
  - A host you choose yourself is used all the same. New Worktree reminds you
    of the setting when you pick one it leaves out.
  - A selected host that is out of reach or was removed stays in the list, where
    you can untick it.

### Fixed

- **A clone on an SSH host that is reached through a symlink is no longer added
  twice.** If the sidebar had the clone under the symlink's path, adding its real
  folder, or one of its worktrees, listed the same repository a second time. Its
  main folder is now selected where it already is, and a worktree joins the
  repository that is there.
- **Messages about Git failing on an SSH host no longer show passwords or tokens
  from the remote's address.** When fetching, cloning or looking at a repository
  on a host failed, the message could show a token from the path or query of the
  address, for example after the host's own Git settings sent it to a mirror, or
  a password or token that the server repeated on its own. These are now hidden,
  also in New Worktree's notices, in ticket warnings, when moving a session to a
  host, and while Tempest looks for a commit on a host before it places work
  there. If Tempest cannot find out which address Git went to, it hides
  everything in the message that looks like a token.
- **The warning that a Linear or ptrack ticket could not be moved to Done when
  its worktree was archived no longer shows your key.** An earlier version of
  Tempest could have saved the key in the ticket's address or identifier, the
  worktree's name or the name of the connected workspace. Tempest now hides it.
  If it cannot check for the key, because the Keychain cannot be read or you have
  signed out of the tracker, the warning names only the ticket.
- New Worktree on an SSH host now sends the repository's address only to the machine you were asked about. Before, if the host was removed and added again under the same name while "Send this repository's address to …?" was open, Send and Clone sent the address, with any token in it, to whichever machine then had the name. Now New Worktree stops with an error if the name leads to another machine.
- On an SSH host whose clone has a tag with the same name as a branch, Tempest now sees that the branch's name is taken. Before, ticket pickup there could choose that name, have Git refuse it, and choose it again on every later attempt; a fan-out on that host could plan a name that was already taken.
- **A clone on an SSH host that was moved, with a symlink left at its old path,
  is treated as the repository again.** Its main folder showed **Delete this
  worktree** instead of **Remove this repository from the sidebar**: choosing it
  closed the folder's tabs before Git refused to delete it. Tabs open under the
  old path could also be closed, and the folder's ticket forgotten, the next time
  Tempest listed the host's worktrees, although the folder was still there.
- A password or token that appears in the path of a folder on an SSH host is now
  hidden in two more places: the notices after a restart that a ticket's worktree
  there is no longer one of the repository, or that the host could not say
  whether a folder is there, and the error from `tempest`, its MCP tools and
  fan-out runs when a program could not be run at all on the host.
- A ticket's worktree on an SSH host, made in a second clone of the repository there whose saved path goes through a symbolic link, is found again under that clone after Tempest restarts. Before, only the first saved clone was checked, and the second appeared again in the sidebar as another repository.
- **A ticket's text no longer stays in another project on a Windows SSH host.** A
  prompt too long for a Windows command line is saved in a file in the worktree
  for the agent to read. If another project had been put in place of the clone
  while an agent waited to start, Tempest refused to start it there, but had
  already written the ticket's text into that project's folder. It now looks at
  the folder before it writes the file, and takes the file away again if the
  agent is refused after that.
- **You are told when an agent may be running although its launch failed.**
  Sometimes Tempest cannot tell whether an agent started: herdr-core's answer
  is lost or cannot be read, or the connection to an SSH host drops during the
  launch. `tempest agent launch`, `tempest worktree create --agent`, fan-out
  runs, and the tools agents use for these now say so. They name the agent to
  look for before you start another, which could otherwise put two agents on
  the same task. A fan-out run that ends early, because the worktree of a later
  contestant could not be made, names such an agent too. With `--json`, the first
  two commands also have `"agentMayBeRunning": true`.
- **A failed prepare or archive script no longer shows the sign-ins and tokens in
  addresses it printed.** Its output is shown to you, and given to the agent that
  asked for the worktree. If it named an address such as
  `https://user:password@example.com/app.git` or
  `https://example.com/file?access_token=…`, the password or token was in it. The
  sign-in and the query are now left out, and so is any part of the address that
  looks like a token, on this Mac and on SSH hosts. What a script printed is also
  shown in the order it was printed, rather than with everything from standard
  error last.
- `tempest worktree create`, `tempest run fan-out`, `tempest run show`,
  `tempest schedule run` and `tempest schedule history` printed what an SSH host
  or a prepare script said, and skipped `.worktreeinclude` patterns, with their
  control characters. That could garble the terminal, or let a message write over
  its own warning. They are now shown escaped, such as `\r` or `\u{1b}`.
- **Creating a worktree with an agent says where the worktree is when the agent
  cannot be started.** `tempest worktree create --agent` and the
  `create_worktree` tool gave only the agent's error, for example when an SSH
  host was lost just after the worktree was made. Nothing said that the worktree
  existed, and trying again failed because its name was taken.
  - Both now give the worktree with the agent's error beside it, and say to
    launch an agent in that worktree instead of creating it again. The command
    prints the worktree to standard output and the error to standard error; with
    `--json`, both are in the one answer on standard output.
  - It still counts as an error. The command exits with 1, and `--json` and the
    tool have `"ok": false`, the code `agent_launch_failed` and the reason in
    `launchError`. The code used to be that of the agent's own error.
- **Switching automatic ticket pickup off also counts while Claude is being
  started.** If you use Linear through Claude, a ticket was still moved to In
  Progress and got an agent when you switched pickup off or paused it just as
  Tempest was getting ready to start Claude for it, or was starting an older
  Claude Code again without an option it does not know. The ticket is now left
  alone. If Claude is already changing it by then, it still gets its agent.
- **The sidebar and Settings no longer show a free place for a ticket when there
  is none.** If Tempest quit just after it made a ticket's worktree on an SSH
  host, and the host was out of reach the next time it ran, automatic pickup
  counted that worktree and rightly took no other ticket. The numbers did not:
  a repository with a limit of one said **Auto 0/1** in the sidebar, and
  **0/1 active** in Settings → Linear or Settings → ptrack, until the host could
  be reached again. They now count it too, from the moment Tempest opens, and
  stop when its ticket is given up.
- **A ticket no longer goes without an agent when Tempest cannot note that one is
  to be started.** Automatic pickup notes this before it copies a ticket's
  images, so that an agent is still started if Tempest quits meanwhile. If the
  note could not be saved, because the disk was full for example, nothing said
  so. If Tempest then quit, the ticket stayed In Progress with nobody working on
  it, and a repository just cloned to an SSH host was missing from the sidebar.
  Tempest now removes the worktree again, moves the ticket back to its earlier
  status and tells you why. If the worktree cannot be removed, the agent starts
  at once without the ticket's images, and both you and the agent are told.
  Either way, that check takes no further tickets.
- **A ticket picked up for an SSH host no longer goes without an agent when you
  quit while the repository's prepare script runs there.** Tempest noted that an
  agent was still to be started only once the script had finished, which can take
  minutes. If it quit before then, the ticket stayed In Progress with nobody
  working on it, and a repository just cloned to the host was missing from the
  sidebar. The next time Tempest runs, it now runs the prepare script again,
  since quitting stops it halfway, then starts the agent and shows the worktree
  and its repository. The notice says that the script was run, and what went
  wrong if it failed. If the connection to the host is lost while the script
  runs, no agent is started in the unfinished worktree any more: Tempest runs the
  script again once the host is back, or gives the ticket back.
- **Automatic ticket pickup says which ticket it was when Linear or ptrack
  refuses to let it be taken.** The notice, **Settings → Linear**,
  **Settings → ptrack** and the title bar's tooltip had only what the tracker
  said, such as "Write permission denied", which looked like a problem with the
  whole check. The ticket's ID now comes first.
- **Settings says why a ticket is not being worked on for as long as automatic
  pickup leaves it alone.** After a ticket fails, pickup skips it for five
  minutes. **Settings → Linear** and **Settings → ptrack** showed its error only
  until the next check, about a minute later, and the lightning buttons in the
  title bar and the sidebar turned blue again. The error now stays, and the
  buttons stay red, until the ticket is tried again. It goes earlier if the
  ticket's agent starts after all, if you make a worktree for the ticket
  yourself, or if someone takes it in Linear or ptrack.
- **A worktree on an SSH host is no longer made in another project that was just
  put in the place of the repository's clone.** Tempest compared the clone's
  remote before a ticket's worktree was made, but not again when making it, so
  the worktree and the ticket's branch could end up in the other project. It now
  looks again right before, and makes nothing if the folder or its remote
  changed.
- When this Mac is busy and Tempest chooses the SSH host for a new worktree, it
  no longer uses a clone there whose remote has changed, as that may be another
  project. The error says so; if it is still the right clone, choose the host
  under **Where** in New Worktree.
- **A folder on a network share is no longer added twice to a Windows host when
  you type its path with other capitals.** **Add Folder** listed
  `//server/share/App` and `//server/share/app` as two folders, although they are
  usually the same one. It now goes to the one you already have, as it does for
  folders on a drive. Folders added before keep the path they were added with.
- A clone on an SSH host that has been replaced by another project is no longer
  linked to the repository it used to be a clone of.
- **Clones and worktrees whose folder name has a line break in it are read
  correctly.** On an SSH host, such a clone was taken for a plain folder, so
  making a worktree in it could stop with "… is already there, and is not a
  clone of …". A worktree could be missing from the sidebar or be listed under
  another path, on hosts and on this Mac. Listing these worktrees needs Git 2.36
  or later on the machine they are on.
- **A worktree on an SSH host that is made again from another repository now
  belongs to that repository.** If you deleted a worktree on a host and made one
  at the same path from a different repository, Tempest could close its tabs,
  which could end an agent already started in it, or go on listing it for the
  first repository, with the old branch and that repository's Delete and Move to
  Host. Tempest now asks the host whose worktree is at that path, and lists it
  only under the repository it belongs to, which is added to the sidebar if it
  was not there yet. A worktree of a bare repository stays as a plain folder of
  the host.
  - It no longer keeps the old worktree's ticket and pull request. Deleting it
    marked the old ticket as done, and archiving on merge still followed the old
    pull request.
  - A locked worktree whose folder is gone no longer takes the place of the one
    that is there now.
- More secrets are hidden in errors about Linear. When Claude could not look up an
  issue, the error could still show one that Claude had printed in an unusual way:
  a `Bearer` token in quotes, one after a `Bearer` with a color code or a short
  password of yours in the word, or a secret of several lines written as JSON.
  When Linear refused a sign-in and repeated what it was sent, the error could
  show the token or code in its encoded form (`%2B` for `+`).
- A repository you remove and add again keeps to its saved Repository Settings
  at once. Parts of Tempest went by the defaults until the next start.
- **A clone that Tempest made on an SSH host, and that you deleted there, is made
  again when it is needed.** Automatic pickup passed the host over from then on,
  and New Worktree failed. Both now clone the repository again. Another clone on
  the host is not used in its place, as it can belong to another repository in
  the sidebar with the same remote.
  - Worktrees of the deleted clone stay in the sidebar. They used to leave it,
    with what was open in them, once a new clone was made in its place. Now
    nothing is cloned where a worktree still needs the clone that was there,
    whichever repository it is of and even if the sidebar does not list it yet,
    and Tempest says which worktree it is.
  - Automatic pickup no longer clones to a place where another repository in the
    sidebar has its clone.
  - A clone that automatic pickup made is remembered as Tempest's own (`managed`
    in `hosts.json`) as soon as it is made. When the worktree could not be made
    or the agent could not be started, it was later saved as one that was already
    there.
- **An agent can no longer archive its worktree without being told what that
  ends or deletes.** An agent that passed `confirm_busy` and `discard_changes` to
  `archive_worktree` on its first call had the worktree archived at once: busy tabs
  were ended and uncommitted changes deleted, though neither it nor you had been
  told of them. A confirmation now counts only for what Tempest told that agent in
  the last 5 minutes. Before that nothing is archived, and the agent gets the list
  of busy tabs and is told of uncommitted changes. If another tab gets busy in the
  meantime, or the connection drops before the agent has the answer, it is told
  again before anything is archived.
- **An SSH host's name is no longer taken for the machine that had it before.**
  When a host was removed and a Windows machine added under the same name
  outside Settings, as `hc machine add` does, Tempest could for a few seconds
  still take it for the Mac or Linux machine it knew, and run Git and change
  files there, which it does not do on Windows yet. It now checks which machine
  a name leads to each time.
- **A file is no longer written on an SSH host after Tempest has given up on
  it.** When the time for reading or writing a file or opening a terminal on a
  host was used up just before the request was sent, Tempest could report that
  the host did not answer in time and still send it. It now checks the time
  right before it sends the request.
- **Repositories on different Git servers are no longer taken for the same one
  when the servers' addresses are IPv6.** With a remote such as
  `ssh://git@[2001:db8::1]/team/app.git` here and
  `ssh://git@[2001:db8::2]/team/app.git` on an SSH host, Tempest listed the
  host's worktrees under the repository on this Mac. A link it already made
  this way stays until you remove the host's repository from the sidebar and add
  it again.
- **Tabs stay open when the folder above a worktree is moved on an SSH host and a
  symlink is left in its place.** Git then lists the worktree by another path, so
  Tempest took it for gone, closed its tabs and added it to the sidebar a second
  time. It now stays the same worktree in the sidebar, with its tabs, and can be
  deleted from there. If it was made again from another repository, it is shown
  with that one.
- **Two worktrees on this Mac no longer show up under the same path when one
  has a name that is not valid UTF-8.** Such names are possible on some network
  and Linux disks. The sidebar could list the other worktree twice, and both
  entries led to its folder. A worktree whose path is not valid UTF-8 is now
  left out of the sidebar.
- **Repositories on SSH hosts with a Git older than 2.31 are recognised.** On
  such a host, as Ubuntu 20.04 and Debian 11 are, a repository you added was
  shown as a plain folder, without its branch or worktrees, and New Worktree said
  that it was not a Git repository's main checkout. Repositories added before are
  recognised the next time Tempest connects to the host. If a host's Git is too
  old to have worktrees at all (before 2.5), New Worktree now says so.

### Changed

- New Worktree no longer offers hosts for a repository that has no remote they
  could clone it from, and says why. Choosing one used to end in an error.

## [0.57.0] - 2026-12-27

### Added

- **Agents can archive the worktree they are working in.** Ask an agent to archive
  its worktree when it is done, and it does what **Archive** in the sidebar does,
  with the new `archive_worktree` tool. The worktree's branch is kept.
  - If other tabs in the worktree are busy, nothing is archived. The agent is told
    which tabs they are and has to ask again with a separate confirmation
    (`confirm_busy`). A tab is busy when its agent is working or waiting for your
    answer, or when it has a command or script running or a file with unsaved
    changes.
  - Uncommitted changes need a confirmation of their own (`discard_changes`).
  - Tempest has to be open. The tool comes with the other agent control tools, and
    is not available on SSH hosts.

### Fixed

- **A clone on an SSH host is recognised when its folder's name ends in a
  carriage return.** If `~/tempest/repos/<name>` was a symlink to such a folder,
  making a worktree there stopped with "… is already there, and is not a clone
  of …". Tempest now uses the clone, and lists it by its real name.
- **Tabs stay open when a worktree on an SSH host is deleted and made again.**
  Tempest closes a worktree's tabs once the host's Git no longer lists it. If you
  had just made another at the same path, an answer from before it could still
  close the tabs left open there: while New Worktree was running its prepare
  script, or when the worktree was made on the host by hand or with the `tempest`
  command, which could also end an agent already started in it. Tempest now asks
  the host again before it closes a worktree, and leaves it open if there is one
  at that path by then. A worktree that is really gone still closes by itself.
- **An SSH host's worktrees no longer go back to how they were a moment ago.**
  Tempest regularly asks a host's Git which worktrees it has. When two answers
  were used in the wrong order, the older one won until the next, up to about
  30 seconds later. A worktree you had deleted and made again could show its old
  branch, and deleting it then offered **Delete with Branch** for that branch
  instead of its own. It could also be listed under the repository it belonged
  to before, and a worktree you had just deleted could come back to the sidebar.
  Tempest now goes by the answer it asked for last.
- **Keys and tokens stay hidden in errors when they come back broken up.** If
  Linear, ptrack or Claude repeated your key with a color code in it or over two
  lines, the error could show it, and `tempest worktree create --from-issue`
  even put the key back together. Tempest now puts `[REDACTED]` in its place
  then too, also when the key is in a ticket that an agent is given.
- A Keychain variable of several lines, such as a private key, stays hidden in
  Claude's errors when its line endings have changed. So does the token of a
  `Bearer` header that continues on the next line.
- An error from Linear about connecting, or about renewing the connection, no
  longer shows the code or token that Tempest sent.

### Changed

- **Automatic ticket pickup uses SSH hosts when this Mac is busy.** When this Mac is over its placement limits, Git tickets picked up automatically that could run here now go to a connected host whose **Take new worktrees and tickets when this Mac is busy** box in **Settings → SSH Hosts** is ticked and that has room. Tickets without an operating system label only go to hosts running the same system as this Mac, while labelled tickets can go to any system they name; if no host can take a ticket before its worktree is begun, it runs on this Mac as before instead of waiting or failing.

## [0.56.0] - 2026-12-27

### Added

- **Tickets can ask for an operating system.** Label a Linear or ptrack ticket
  `macos`, `linux` or `windows`, and automatic pickup only works on it where
  that system runs. A `linux` ticket goes to a connected Linux host: Tempest
  makes its worktree there, cloning the repository first if need be, gives the
  agent the ticket and its images, and moves the ticket to In Progress. With
  several of these labels, any of the systems will do.
  - There is nothing to configure about what a host runs: Tempest finds out when
    it connects. A host is only given tickets if its **Take new worktrees when
    this Mac is busy** box in **Settings → SSH Hosts** is ticked, and the box now
    says which label it takes. If you ticked it before, `linux` tickets can now
    go there even when this Mac is not busy.
  - The host also needs the agent that tickets are given to. If it is not
    installed there, the ticket waits, and Settings says so.
  - A ticket that no machine can take is not claimed. It stays in the tracker,
    other tickets are still picked up, and **Settings → Linear** or
    **Settings → ptrack** says what it is waiting for.
  - Deleting a ticket's worktree on a host moves the ticket to Done, as it does
    for one on this Mac, and the sidebar shows the ticket's ID beside it.
  - A repository's ticket limit counts its tickets on hosts too.
  - If one host cannot take a ticket, Tempest tries the next. If none can, the
    notice and **Settings → Linear** or **Settings → ptrack** list every host that
    was tried, each with its own error.
  - Before Tempest makes a ticket's worktree on a host or starts its agent there,
    it checks that the folder it knows as the repository's clone still holds that
    repository. If you changed a clone's remote on purpose, choose the host
    yourself under **Where** in **New Worktree** and make one worktree there. Its
    clone then gets tickets again.
- **Add repository can clone from GitHub, or create a repository there.** The
  button at the foot of the sidebar now opens a menu with three choices:
  - **Existing Folder…** adds a repository that is already on this Mac, as the
    button did before.
  - **Clone from GitHub or URL…** lists your repositories on GitHub (yours,
    your organizations' and those you collaborate on, the last 100 pushed to)
    to pick from, with a click or with ↑, ↓ and Return. You can also type any
    `owner/repository` or Git address. A
    private repository is cloned with your GitHub CLI sign-in if Git has none
    of its own.
  - **Create on GitHub…** makes a new repository, private or public, under your
    account or an organization (`organization/name`). It starts with a README,
    and is cloned and opened when it is ready.

  All three are in the command palette too: type "add repository". Listing and
  creating use the GitHub CLI (`gh`), signed in with `gh auth login`.
- **Tickets labelled `windows` can go to an SSH host that runs Windows.**
  Tempest recognises such a host whether its ssh shell is PowerShell, `cmd` or
  anything else, clones the repository there, makes the ticket's worktree, and
  starts the agent in it.
  - The host needs Git for Windows and the agent that tickets are given to. If
    one of them is missing, the ticket stays in the tracker and Settings says
    which.
  - A repository's prepare script runs in Git Bash there.
  - Worktrees and agents you start on a Windows host yourself work too, and
    **Add Folder** takes a path such as `C:\Users\me\app`, whatever capitals you
    type it in.
  - Agents on Windows run without status or Tempest's tools for now. Opening
    files, the Git view, language servers, scripts, moving a worktree there and
    forwarding your ssh-agent are not supported on Windows hosts yet.
- **Turn automatic ticket pickup off everywhere with one click.** A lightning button in the upper-right corner of the title bar, beside the ones for PR Auto-Review and notifications, stops and restarts picking up tickets from Linear and ptrack in all repositories at once, without changing any repository's own settings. It stays as you left it when Tempest restarts. Agents already working on a ticket carry on, and turning pickup back on looks for tickets right away. The icon is blue when pickup is on, red when the last check of a repository failed (its tooltip says which and why), gray when no repository has pickup turned on or it is paused in Settings, and crossed out when it is off. Right-clicking it opens **Settings → Linear** or **Settings → ptrack**, where **Enable automatic ticket pickup globally** is the same switch. **Toggle Automatic Ticket Pickup Globally** is also in the Tempest menu and the command palette, and can be given a keyboard shortcut.

### Fixed

- **A link to a Linear issue no longer opens one from another workspace.** When
  you use Linear through Claude, an issue can come back without its address.
  Tempest then took it for the one you linked to, even if you had connected
  another workspace with an issue of the same number since. It now says that it
  cannot tell. The same goes for a ticket whose images are fetched again after a
  restart: its agent starts with what Tempest already had.
- **Tokens in repository addresses are no longer passed on or saved.** An address
  such as `https://token@github.com/me/app.git` has a sign-in in it.
  - When a new worktree on an SSH host needed a clone first, the host got the
    address as it was, saved it in the clone, and showed it if cloning failed.
    The host now gets the address without the sign-in and clones with its own
    access, so a host that relied on that token needs access of its own. Clones
    made earlier still contain it.
  - For each repository found on a host, Tempest wrote the address of its remote
    to `hosts.json`, a plain text file on this Mac. The file no longer has any
    address in it, and those already saved are taken out when Tempest starts.
  - When Git fails on a host, the message no longer shows the sign-in (user name,
    password or token before the `@`) of an address, nor a line in which the
    server names the token in another way.
  - An address with a query, such as
    `https://forge.example/team/app.git?token=…&next=/app`, is not sent to a host
    to clone, as a query can hold a token.
- Cloning a repository a second time with "Where to put it" left empty says that
  the folder is already there, rather than putting the clone inside it.
- A repository that Tempest could not save to its list (a full disk, say) is
  saved when you add it again. Before, it looked added and was gone at the next
  start.
- Closing the dialog while a repository is being cloned no longer closes
  whatever dialog you opened next, and a clone that then fails says so.
- **All the labels of a Linear or ptrack ticket now count.** Tempest only read
  the first 50 labels of a ticket. On a ticket with more, it did not know about
  the rest, so searching for one of those labels in **New Worktree** did not
  find the ticket.
- **Automatic ticket pickup no longer gets stuck on a branch name Git refuses.**
  When a ticket's suggested branch was `me/tem-71` and the repository already
  had a branch called `me` (or the other way round), or a part of the name ended
  in `.lock`, Tempest gave the ticket back and failed the same way at every
  later attempt. It now adds a number to the name, or names the branch after the
  worktree when a number would not help. The same goes for names that clash with
  Git's lock files on a disk that ignores case, as a Mac's does by default: with
  a branch such as `topic.LOCK/old`, a ticket that suggested `topic` failed every
  time, and one that suggested `topic.LOCK/fix` kept `topic` from being updated.
- **A worktree you make again on an SSH host stays open.** Tempest regularly
  asks a host's Git which worktrees it has, and closes the ones that are gone.
  If a worktree was deleted and you made another at the same path just then, an
  answer from before the new one could close it: it left the sidebar and its
  tabs were lost. Such an answer no longer closes a worktree that was made after
  the host was asked. The same goes for the answers Tempest gets when it makes
  or deletes another worktree, cleans up after a fan-out, or moves a worktree
  to a host.
- **Line breaks no longer split the notices about automatic pickup.** One in a
  ticket's title or ID, in the name of a repository or a status, or in an error
  from Linear or ptrack made the rest look like a separate message. Titles and
  names are now on one line, as they are in the sidebar, and an error of several
  lines is shown as one, with a `·` between them. So are the less common line
  breaks that text pasted from a web page or a document can bring into a title:
  some of them ran two words together. `tempest worktree create --from-issue`
  prints the issue's title on one line too, without terminal escape sequences.
- Terminal codes that choose a character set no longer leave stray characters such
  as `$B` in a ticket's title.
- **New Worktree** no longer highlights an issue of this repository when you enter
  the same number in another one, such as `owner/other#42`.
- **Pausing automatic ticket pickup, or turning it off for a repository, takes
  effect at once.** A ticket was still moved to In Progress and got an agent if
  you did so just as Tempest was about to take it, while it was looking the
  ticket up in Linear or ptrack, while it was renewing its "Connect with Linear"
  sign-in, or while Claude was finding out that its Linear connector cannot add
  attachments. The ticket is now left alone.
- **Your Linear or ptrack key stays hidden when the tracker repeats it.** If the
  text of a ticket contained the key Tempest is connected with, Tempest's own
  errors and warnings about that ticket could show it. Tempest now puts
  `[REDACTED]` in its place wherever it reads a ticket, so the key is not in what
  agents are given either.
- **A clone on an SSH host works when its path goes through a symlink.** If you
  moved a clone Tempest knew on a host and left a symlink in its place, Tempest
  said it was "not a Git repository's main checkout", and new worktrees and
  **Move Worktree to Host** failed there.
  Tempest now follows the symlink and uses the clone.
- **A ticket no longer goes without an agent when you quit while its images are
  being copied.** Automatic pickup made the ticket's worktree and saved its
  images before it noted that an agent was still to be started. If Tempest quit
  or crashed in between, the ticket stayed In Progress with nobody working on it.
  The next time Tempest runs, it now gets the images again and starts the agent.
  If it cannot get them, the agent starts without them, and both you and the
  agent are told.
- **Every ticket that automatic pickup failed on is shown, with its error.** The
  notice named only the first, and none if another ticket was picked up at the
  same time. **Settings → Linear** and **Settings → ptrack** showed only the first
  too. Settings now lists each ticket with its error, and the notice shows the
  first three errors and names the other tickets. It also no longer disappears a
  minute later because an older problem, such as an agent that cannot be started
  yet, is still there.
- A repository whose `origin` has several addresses is now known by the first,
  which Git fetches from. Tempest used the last, so a clone on an SSH host could
  be listed under the wrong repository.
- **Losing an SSH host just after a worktree is made there no longer leaves the
  worktree behind.** Tempest ends by asking the host's Git which worktrees it
  has. If the connection was lost at that moment, the whole thing counted as
  failed, although the worktree was there. **New Worktree**,
  `tempest worktree create` and the `create_worktree` tool agents use now give you
  the worktree, with a warning that the host could not list its worktrees. The
  sidebar shows it without its branch until the host can.

### Changed

- Tickets labelled `linux` or `windows` are no longer picked up on this Mac.
  Tickets without such a label, and those labelled `macos`, are picked up as
  before.
- "Add Remote Repository…" moved from the **…** menu at the foot of the sidebar
  to **Add repository** → **Clone from GitHub or URL…**.
- Other worktree work no longer waits for a repository to finish cloning.
- **Tempest asks before it sends an SSH host what may be a token.** Some remote
  addresses have one in their path, such as
  `https://forge.example/a1b2c3d4e5f6a7b8c9d0/team/app.git`, and a host cannot
  clone the repository without it. **New Worktree** now asks before it sends such
  an address to a host that has no clone yet. Tickets picked up automatically do
  not go to that host until you have made a worktree there, and Settings says
  so.

## [0.55.1] - 2026-12-26

### Fixed

- **Agents now get the images in Linear and ptrack issues.** Before, an agent started on an issue got only its text, with links to images it could not open. Tempest now downloads the images in the issue's description and comments and tells the agent where they are, for tickets picked up automatically, for **New Worktree → From Linear** and **From ptrack**, and for `tempest worktree create --from-issue` with an agent. They are saved in the worktree under `.tempest/issue-images`, which Git ignores. If an image cannot be downloaded, or is more than Mistral Vibe can be given (8 images of up to 7 MiB each), both you and the agent are told.

### Changed

- **Change Review runs Codex without your saved memories or session history.**
  With memories turned on in `~/.codex/config.toml`, Codex used to search them
  while it reviewed, so a review could depend on your earlier sessions. It no
  longer does, and Codex's review runs are no longer saved among your Codex
  sessions, where they could become input to later memories.

## [0.55.0] - 2026-12-26

### Added

- **Tempest now works with ptrack, a self-hosted issue tracker, as well as Linear.** Under **Settings → ptrack**, enter your server's address and an API key with the permissions "Read" and "Create and update issues" to connect. Tempest then does with ptrack what it does with Linear: **New Worktree → From ptrack** lists and searches your open issues and takes an ID or an address, the issue's description and comments go into the agent's prompt, issues move to In Progress and Done with their worktrees, the sidebar and Session panel link to them, and available tickets can be picked up automatically, with their own **Additional instructions**. You can have both trackers connected at once. `PTRACK_API_KEY` together with `PTRACK_URL` works too when nothing is connected in Settings.
- **Choose which issue tracker a repository uses.** **Repository Settings…** has a new **Issue tracker** choice between Linear and ptrack. Automatic pickup takes tickets from that one only, and each keeps its own team, status names and label, so switching never applies one tracker's settings to the other. Tickets already picked up stay in the tracker they came from. Repositories that use Linear today keep doing so without any change.
- `tempest worktree create --from-issue` and the `create_worktree` tool take ptrack issues: an address, or `ptrack:TEM-9`. An ID alone, such as `TEM-9`, is in the repository's chosen tracker; `linear:TEM-9` always means Linear.

### Changed

- The lightning button beside a repository in the sidebar now says which tracker it picks tickets up from.
- Follow-ups from Change Review are filed in ptrack when that is the repository's issue tracker and it has a team key.

## [0.54.0] - 2026-12-24

### Added

- **Agents click like a person does.** A click an agent makes in its browser
  tab now reaches the page as real mouse input, so pages that ignore scripted
  clicks respond, and menus and buttons that react to the pointer do too.
  Drop-down lists, date, colour and file fields, frames, and elements covered
  by something else are still clicked the old way.
- **Agents can use the Mac apps you choose.** Turn it on in **Settings →
  Computer Use**; it is off until you do. Agents can then read, click and type
  in the apps on your list, normally without bringing them in front of what
  you are doing. macOS has to allow Tempest Accessibility and Screen Recording
  first, and the page shows whether it does. Agents that are already running
  can use apps once they are restarted.
  - An agent that needs another app asks, and you allow it or not in Tempest.
    What you allow is allowed to every agent, and an agent can do in that app
    what you can, sites you are signed in to included. Some apps, such as
    terminals and Finder, can never be used.
  - While an agent uses an app, a bar in Tempest and an item in the Mac's menu
    bar say which agent and which app. **Stop** ends it at once, and no agent
    can use an app again until you choose **Let Agents Go On**.
  - Agents cannot use shortcuts that act on the Mac itself, such as locking
    the screen or logging out, nor an app's menu bar.
  - Tempest is about 26 MB larger for it. The driver that does this is
    [cua-driver](https://github.com/trycua/cua), whose usage reporting and
    update checks Tempest turns off.

### Fixed

- **Agents can use their browser tabs while you look at something else.** A
  page an agent was driving stopped running when its pane was not on screen:
  with another worktree selected, a panel such as the Worktree Manager open, or
  Tempest hidden or minimized. Clicks landed, but dialogs never faded in,
  content that loads as it is shown never came, and screenshots caught the page
  halfway. Such a page now keeps running out of sight while the agent uses it,
  for every browser tool, and is back in its pane as soon as you look at it. It
  pauses again about 30 seconds after the agent's last action.
- Agents can submit forms in their browser tabs. The page never heard of the
  submission, although the agent was told its click had worked.
- An agent that clicks or types into a field of a page beside your terminal no
  longer takes the keyboard away from the terminal.
- An agent's browser tab no longer hangs when the page asks to read the
  clipboard. The page is told that it may not.
- **New worktrees of a Jujutsu repository include your unpushed commits again.**
  With jj 0.48, a new worktree started from the closest pushed commit, so
  commits you had not pushed were missing from it. Files listed in
  `.worktreeinclude`, such as `.env`, were also not copied when the
  `.gitignore` that covers them was in one of those commits.

## [0.53.1] - 2026-12-24

### Fixed

- **Show the `default` worktree for Jujutsu repositories.** Adding a Jujutsu repository on Jujutsu 0.45 and newer omitted its `default` worktree (and dropped the `default` working-copy badge in the Jujutsu view) because `jj workspace list` began annotating the active workspace with `(current)` and its root path; Tempest now reads workspaces with an explicit template and handles both formats.

## [0.53.0] - 2026-12-20

### Added

- **Phones can watch a terminal live, and type into agents.** The phone connection (Settings → Phone) now lets a paired phone follow an agent or a shell tab as it draws, on this Mac and on SSH hosts, and type into an agent as you would at the keyboard. Watching never resizes or redraws the tab in Tempest: the phone is shown the terminal at the size it has on the Mac. A phone on a slow network skips ahead to the current screen instead of holding anything up. A phone app that can do this will follow.
- **"Allow typing into shells", in Settings → Phone.** It is off unless you turn it on: a phone can watch your shell tabs but not type into them, and cannot run a shell command through an agent. On, a paired phone can run any command as you, on this Mac and on your SSH hosts. Only the Mac can change it, and turning it off stops shell typing at once, on terminals a phone already has open too.
- **Watched pull requests management in Settings → Agents.** A new **Watched pull requests** section under **Settings → Agents** lists every pull request Tempest is currently watching across all worktrees (including ones whose worktree or agent is no longer open), shows active watch options and any Auto-fix trouble message, and lets you jump to the worktree, open the pull request in PR Review, turn off Auto-fix, or stop watching with one click.
- **Mistral Vibe coding agent support.** Tempest now supports Mistral Vibe (`vibe`) alongside Claude, Codex, Pi, and Antigravity across local and SSH host worktrees. You can open **Mistral Vibe** and **Mistral Vibe (Continue)** tabs from the New menu, command palette (`new-vibe`), or default worktree settings, configure its binary path (`vibePath` in Settings → Programs), extra arguments (`vibeArgs` in Settings → Agents), and Keychain environment variables (`vibeEnvVarNames` in Settings → Environment), and launch or control it via `tempest agent launch vibe`, Scheduled Work, Multi-agent Fan-out runs, PR Review, PR Triage, Diff Comments, and Change Review (`--agent vibe` and `/tempest:change-review`). Activity dots, turn-completion and permission/question notifications, session resumption, Chat History browsing, and the companion phone API all work out of the box via an injected Mistral Vibe plugin without modifying your `~/.vibe` configuration.
- **oMLX local model support for coding harnesses.** Launch Claude, Codex, Pi, or Mistral Vibe through `omlx-cli` to use your locally hosted oMLX models while keeping Tempest's hooks, MCP tools, activity dots, notifications, and session resumption intact. When `omlx-cli` is installed (auto-detected from `PATH`, `~/.omlx/bin/omlx`, or `/Applications/oMLX.app/Contents/MacOS/omlx-cli`), **Claude (oMLX)**, **Pi (oMLX)**, **Codex (oMLX)**, and **Mistral Vibe (oMLX)** appear in the New, Split, and `+` menus alongside matching command palette commands (`new-claude-omlx`, `new-pi-omlx`, `new-codex-omlx`, `new-vibe-omlx`) that can be bound in Settings → Keyboard. Configure an optional custom `omlx-cli` path (`omlxPath` in Settings → Programs), default model, server host/port (`omlx` in Settings → Agents), and extra launch arguments (`omlxArgs` in Settings → Agents → Extra arguments), or pass `--omlx` to `tempest agent launch` and `tempest worktree create` (and `omlx: true` in the `launch_agent` / `create_worktree` MCP tools). Tabs started with oMLX remember that setting across restarts and when resumed from Chat History so local sessions never silently switch to cloud APIs, and **Move Worktree to Host** tries oMLX on the target SSH host first—asking whether to continue without oMLX if oMLX is unavailable or fails to start there.

### Fixed

- **Stricter citation verification in Change Review.** Previously, ellipsis quotations (`...` or `…`) ignored fragments shorter than 12 characters, allowing a missing short qualifier such as `Never` or `not` to verify against text that said the opposite (which could also withhold a pre-existing finding as intended) or match a fragment inside a longer word such as `nothing`. Change Review now requires at least one substantial fragment together with every nonempty fragment in order without overlap, enforcing word boundaries on short fragments while preserving punctuation, Unicode, comment stripping, and substantial passages inside string literals. Citation lookup also searches the worktree file and each diff hunk independently so matches cannot stitch across hunk boundaries or incompatible file versions, reports a source as unavailable rather than unverified when a miss occurs on a partially inspected oversized file (while keeping positive matches from visible diff rows and distinguishing missing, unreadable, and deleted files), and keeps bare `request` labels reserved for the review request without falling back to a repository file named `request` (which can be cited explicitly as `./request:12`).
- **Hardened Change Review stage-eval batch and `--compare` validation.** Previously, `--stage check` and `--stage reading` in `stage_eval` accepted saved runs whose batches asked about wrong, missing, duplicate, or reordered finding IDs as long as placement keys matched, and `--compare` could report unqualified agreement on two identical partial runs or when the compared baseline had saved mismatches or batch errors. `stage_eval` now verifies that check and reading batches cover the expected finding IDs once in order with matching prompt keys and effective IDs (while preserving failed batches as unanswered and respecting legacy saved runs without optional fields), validates both sides against the same source reports during `--compare`, surfaces saved mismatches, contradictory expected ID sets, and shared omissions as incomplete mismatches with a non-zero exit status, and continues writing `expected_ids` in snake_case while accepting camelCase `expectedIds` on input.
- **Actionable Auto-fix notifications, and cleanup when worktrees and repositories are removed.** Previously, when PR Auto-fix could not reach an agent (for example because the agent had exited, was paused at a prompt, or belonged to a deleted worktree), the red notice did not say which pull request or worktree was affected and could only be dismissed temporarily, causing it to come back without any way to cancel Auto-fix. Auto-fix notices now name the pull request and worktree, explain the issue clearly, and include **Turn off Auto-fix**, **Go to Worktree** (when the worktree is still open), **View PR**, and **Dismiss** buttons directly on the notice. Archiving or deleting a worktree, or removing a repository from Tempest, now turns off Auto-fix and Auto-archive for the pull requests bound to its worktrees (keeping **Merge when ready** intact) and clears their notices; resolving the issue or merging/closing the pull request clears the notice too. A send that was already under way when a pull request closed or merged no longer brings the notice back if it fails afterwards. Dismissing a window's own notice no longer also dismisses a shared notice such as an Auto-fix error in other windows: it now reveals the shared notice underneath.

## [0.52.0] - 2026-12-18

### Added

- **Informational provenance for Change Review citations.** Under **Ask first** in Change Review reports (in the app, Markdown pages, `tempest review` output, and `--json` reports), quoted statements of intent and alternative-reading passages now note whether the text came from the request, was already present at base (including text removed in the reviewed version), was found only in the reviewed version at the cited path, matched only across combined diff lines, could not be compared with base, came from an unavailable source outside the worktree, or was not found inside the inspected source. Placement and verification rules stay unchanged, and older saved reports continue to load and display cleanly.

### Fixed

- **Prevented stale finding-number references in Change Review harm explanations.** Previously, a "Serious if left" explanation could cite another finding's number (such as `F10`) that shifted to a different finding after sorting or when carried into a re-review. Change Review now asks for self-contained explanations grounded in a realistic, reachable trigger and omits any explanation containing a finding ID token (including on carried findings) while keeping the finding, its seriousness ranking, claim, and evidence intact and rendering `Serious if left` without a dangling colon. The same safeguard now also applies when opening an older saved report (in the app, Markdown pages, `tempest review show`, or `--json` / MCP output), without modifying the saved file on disk.
- **Complete harm-ranking replay and mismatch detection in Change Review stage evaluations.** Previously, replaying `--stage harm` in `stage_eval` dropped **Ask first** findings that reached that tier through an open reading of the request or a rules-versus-checker scope disagreement, lost pre-sort keys and batch membership after renumbering, and could silently score incomplete `--compare` runs. New Change Review reports now record lightweight harm-ranking input metadata (without duplicating source text or changing visible review output) so `--stage harm` replays the exact original keys, ordering, batches, and missing-answer status mapped back to final finding IDs, while older reports fall back to final-evidence reconstruction (excluding carried items and respecting caps), report exact versus reconstructed counts, and fail with explicit diagnostics on replay or comparison mismatches.

## [0.51.0] - 2026-12-17

### Added

- **Opt-in Change Review second-opinion shadow trial.** You can now enable **Second-opinion shadow trial for follow-ups** under **Settings → Agents → Change Review** (or set `changeReviewSecondOpinion: true` in `config.json`; off by default). After a complete first review settles, Tempest independently asks `gpt-6.1-terra` at medium effort about eligible focused Follow-ups in newly added tracked files using a read-only route comparison check, without changing visible reports, ordering, saved decisions, or agent instructions. Local metadata (without source code, prompts, or raw responses) is recorded in `change-review-second-opinion.jsonl` and can be inspected or cleared with `tempest review second-opinion [status|clear] [--json]`.
- **PR Auto-Reviewer for pull requests assigned directly to you.** Tempest can now automatically run Tempest code reviews on open pull requests where you are directly assigned or directly requested as a reviewer (never team review requests and never draft pull requests), showing the results in a new **Auto-Review** tab inside **PR Review**.
- **Review and approve drafted comments before posting.** Auto-review findings are rewritten into clear, actionable GitHub review comments that explicitly reference any earlier comments already posted by other reviewers instead of presenting them as brand-new discoveries. Recommended findings are selected by default, "Ask human" findings are selectable via checkboxes, any comment can be edited inline, and nothing is posted to GitHub until you click **Post as Comment**, **Request Changes**, or **Approve**.
- **Configurable repository policy, cooldown, concurrency, and automatic review limits.** Open **Settings → PR Auto-Review** (or `prAutoReview` in `config.json`) to apply auto-reviews to all repositories except a block list, only repositories on an allow list, or turn them off entirely. By default, Tempest waits a 10-minute cooldown period, skips pull requests while CI checks are still in progress or when merge conflicts or human change requests exist, runs at most 1 automatic review per pull request, and throttles concurrent Tempest PR reviews to 1 at a time (configurable via **Max concurrent reviews**, with additional reviews waiting in a queue).
- **Global toolbar toggle and manual fresh or re-review controls.** Toggle PR Auto-Review globally from the new robot button next to the notifications bell in the top title bar (or run **Toggle PR Auto-Review Globally**); turning it off disables all automatic reviews regardless of repository policy and asks whether to let any in-progress reviews finish or cancel them. Each pull request in **PR Review** displays how many times auto-review has run and how many findings the last review found, and the **Auto-Review** tab lets you manually choose between **Re-review** and **Fresh Review**.

### Fixed

- Worktrees created from a pull request (via **New Worktree → From PR**, **Review Pull Request**, **PR Review → Check Out**, or `tempest worktree create --from-pr`) now show the pull request number indicator in the left sidebar while the pull request is open or draft, including fork pull requests and non-`origin` remotes. Previously, because pull request checkouts sit on synthetic `tempest/pr-…` branches rather than the pull request's own head branch, the sidebar indicator did not appear.

## [0.50.0] - 2026-12-17

### Changed

- **Change Review now picks Codex's model itself.** Codex reviews with GPT-6.2
  Astra at medium effort, whatever model you have set in
  `~/.codex/config.toml`, the same way Claude's model and effort are already
  chosen for each step. A new Codex default no longer changes your reviews
  before it has been measured.
- **Reviewing a change again after fixing it now looks only at the fix.** A second `tempest review` (or Review Changes, or an agent's second review) used to be a whole new review: it raised fresh small findings all over the change. Now, when the worktree has an earlier review of the same change, reviewers look for new findings only in what was edited since, and each finding the earlier review put under Fix or Ask first comes back with an answer: resolved, still present, or could not be told. A finding in a file that was not edited is carried forward as it was. A new finding that turns out to be true of the code as it was last reviewed, not of the fix, is counted as not shown. The report says what the round did: the lines the fix added and removed, how many earlier findings are resolved and still open, and how many new ones there are. With nothing edited since the last review, no reviewer runs. The whole change is reviewed again, and the report says why, after a rebase or an amended commit, or when asked with `tempest review --full`.

## [0.49.0] - 2026-12-15

### Added

- **Git Annotate in the built-in editor.** Press ⌘⌥G, choose **Tools → Toggle Git Annotate**, run **Toggle Git Annotate** from the command palette, or right-click the editor gutter, editor text, or an editor tab and choose **Annotate with Git Blame** to show per-line Git commit annotations along the left side of the editor. Each contiguous block shows the short commit hash, author, date, and a recency indicator aligned with the editor's lines, updating as you edit so unsaved or uncommitted lines are marked accordingly. Hover a line to preview its commit summary, click to pin the full commit message and copy the commit hash, or right-click the annotation gutter to copy a commit hash or close annotations. Works for both local repositories and SSH host worktrees, and the shortcut can be rebound under **Settings → Keyboard**.

### Fixed

- Linear automatic ticket pickup validation now compares **Available status** and **In Progress status** using Unicode case-insensitive matching instead of ASCII-only matching. Non-ASCII case variants such as `Équipe` and `équipe` are now caught when saving Repository Settings, toggling automatic pickup from the sidebar, or polling, matching how Linear workflow states are resolved.

## [0.48.0] - 2026-12-15

### Added

- **Sidebar toggle for automatic Linear ticket pickup.** Each repository row in the sidebar now has a lightning toggle button beside `+` to enable or disable **Automatically pick up available Linear tickets** for that repository with one click (right-click to jump straight to its Linear settings). Clicking the toggle on a repository that has not been configured yet explains how to set it up and offers a button to open the Linear section of Repository Settings.

### Fixed

- **Change Review reports are more accurate.** A review whose only findings
  are follow-ups no longer opens with "No findings". A finding under Ask first
  because the check says the change caused something the rules had set aside
  now says so, instead of claiming it is not on a line the change wrote.
  When the check of possible follow-ups does not finish, the report now says
  so instead of looking complete. A stray answer from one checking run can no
  longer move another run's finding from Ask first to Fix. If either reviewer
  calls a finding a secret leak, you are asked again before a ticket for it is
  filed. Follow-up names stay on one line, and a reviewer's text can no longer
  change the layout of a ticket or step outside the quoted description in a
  new session's prompt.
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

## [0.47.1] - 2026-12-14

### Changed

- **Change Review uses less of your Claude allowance.** Matching the two
  reviewers' findings, matching against follow-ups you have already decided,
  and asking whether a finding rests on one reading of your request now run
  on Opus at high effort instead of extra high, like the review and the check.

## [0.47.0] - 2026-12-14

### Added

- **Change Review now offers follow-ups.** Problems a review comes across that your change did not cause used to be left out of the report. The ones that check out are now listed under **Follow-ups**, after **Fix** and **Ask first**, and never hold up a pull request. Your agent asks what to do with each: start a new session from trunk, file a ticket, fix it here in a commit of its own, or discard it. Tickets go to Linear when the repository has a team key under **Repository Settings… → Linear**, and to GitHub otherwise. What you choose is remembered, so later reviews do not raise the same thing again. `tempest review follow-up` does the same from a terminal, and its `undo` takes a choice back.

### Changed

- Change Review now picks the model and effort for each of its steps itself, instead of following whatever you last chose for your own Claude and Codex sessions, so reviews behave the same from day to day. Measured on known defects, the new choices find as much as before and use noticeably less of your Claude plan: Claude reviews and checks findings on Opus at high effort, and ranks the findings it asks you about on Haiku.

## [0.46.1] - 2026-12-11

### Fixed

- **Architecture's dependency graph can now be read.** It used to be shrunk to fit a narrow column, leaving the module names too small to make out. It now starts at full size and scrolls, with zoom out, zoom in, 100% and Fit buttons above it. Pop Out opens the graph in a window of its own, where it can be zoomed and panned with the mouse or keyboard.
- The Architecture view's Hotspot Candidates no longer shows the error ".tempest/architecture.toml: No such file or directory" after you write a policy that is not yet on trunk. It now explains that the Gardener works from trunk and asks you to commit `.tempest/` and merge it, or to fetch if it is already merged. `tempest arch garden` says the same instead of the file error.

## [0.46.0] - 2026-12-10

### Added

- **Phones can read and answer agents.** The phone connection (Settings → Phone) now lets a paired phone read an agent's screen and history, send it a message, press keys to answer its prompts and interrupt it. It never types into a shell: only a running agent can be answered. Looking at a finished agent on a phone clears its blue dot in Tempest too. A phone app that can do this will follow.
- **Click a worktree's ticket in the sidebar to open it.** The Linear ticket or GitHub issue shown under a worktree's name is now a link: click it to open the issue in a Tempest browser tab, or ⌘-click to open it in your default browser.
- **Claude Cloud sessions now sit in the sidebar with your worktrees.** New Worktree has a **Claude Cloud** tab: say what Claude should do, and Tempest starts a cloud session on the repository's GitHub remote and lists it under that repository. Click it to work with the running session in a Claude tab, beside your local worktrees. A dot shows when it is working, needs you or has finished, and you are notified as for any other agent. Right-click it to rename it, show its transcript, open it on claude.ai, teleport it to your Mac, or archive it. To list a session you started elsewhere, choose **Show in Sidebar** in Claude Cloud Sessions.

## [0.45.0] - 2026-12-10

### Added

- **Architecture screen for a repository's module policy and the Gardener.** Open **Architecture** from the activity bar, the **View** menu, the command palette, or a repository's right-click menu. Without a `.tempest/architecture.toml`, **Bootstrap Architecture** proposes modules (refined by Claude or Codex, or with **Deterministic Only**) and shows the dependency graph, each module's paths, entrypoints, allowed dependencies and remediation, and the legacy edges and cycles it would record. You can edit the proposed policy, and the graph and counts follow your edits. Nothing is written until you press **Confirm & Freeze Ratchet**, which refuses to replace a policy written elsewhere in the meantime. Once a policy exists, the screen shows whether boundaries hold, with each new violation linked to its file and line and the module's remediation. It also counts the legacy edges and cycles left in the ratchet and offers **Tighten Ratchet** when some of them are gone. Ranked hotspot candidates, as the Gardener sees them on trunk, come with their signal, recent churn and files, and each can be gardened on its own, swept from the top with **Run Gardener**, or dismissed so it does not come back. The Gardener's progress (scanning, triage, worktree, build, gates and review) shows while it runs, even after you close the screen and open it again.
- **Gardening group in the sidebar and a two-minute review for surviving Gardener worktrees.** Gardener worktrees are listed under **Gardening** below a repository's other worktrees, counted against its limit of open gardening worktrees. Choosing one that passed review opens its review. The review starts with the triggering signal, the change to `ratchet.json`, the gate results and any **Ask first** notes with their quotes. Semantic changes come next, and verified moves and path-only import updates stay folded until you open them. **Apply** commits the reviewed change with its tightened ratchet to the primary checkout and removes the worktree. **Dismiss** removes it and keeps the candidate from coming back, and **Open Worktree** switches to it. A survivor edited after its review says so, and cannot be applied or dismissed until you undo the edits.

## [0.44.0] - 2026-12-09

### Added

- **PR Triage classifies incoming pull requests into Straightforward or Needs Human Review.** Open **PR Triage** from the activity bar, the **View** menu, the command palette, or the **PR Triage** button in **PR Review** to see open pull requests requesting your review or assigned to you (with optional toggles for **Team reviews**, **Hide drafts**, and **Last 7 days**). Describe your area of responsibility, extra review criteria, and containment limits in **Setup** (or under **Settings → Agents → PR Triage**). Each pull request card explains why it received its classification, escalates automatically when safety checks detect data model, schema, infrastructure, security, CI failure, or merge conflict signals, and offers one-click **Approve** and **Open in PR Review** buttons.
- Pressing `Cmd+Shift+C` in the built-in browser copies the current page's URL to the clipboard (also available as **Copy Page Address** in the browser's More menu).
- **Worktree Search in the sidebar.** Added a magnifying glass button to the
  `WORKTREES` header in the left sidebar (also available as **Search Worktrees**
  in the Command Palette) to search across all listed repositories and SSH hosts
  by worktree name or title, branch name, pull request number, or linked
  issue/ticket number, and navigate directly to the chosen worktree with Enter.
- The Run menu now offers the recipes of a worktree's justfile, run with `just`, alongside `package.json` scripts and Maven and Gradle tasks. This works for local worktrees and folders on SSH hosts. Private recipes, recipes that need arguments and recipes for another system (such as `[linux]` ones on a Mac) are left out. Manage Scripts has a Justfile recipes switch to turn them all off, and you can hide single recipes there like other scripts.

### Changed

- **PR Review now separates Overview and Guide into their own tabs.** The
  Summary tab is renamed to **Overview** and focuses on pull request details
  (checkout status, reviewers, checks, description, and review actions). When a
  guide has been generated for a pull request, a new **Guide** tab appears next
  to **Overview** with the generated orientation brief and diagram.
- Tabs in a pane now shrink to fit the tab bar, however many are open. Long names are cut short with an ellipsis (hover a tab to see its full name), so tabs no longer go out of view past the right edge, and the New Tab button stays visible.

## [0.43.0] - 2026-12-08

### Added

- **Architecture checks and the Gardener.** `tempest arch check` reports new dependency violations and cycles in Rust, TypeScript, and JavaScript projects. Record existing exceptions with `tempest arch ratchet --freeze` and remove resolved ones with `--tighten`. `tempest arch init` proposes an architecture policy from source imports and Git history (preview it with `--deterministic --dry-run`, or export a dependency diagram with `--mermaid`). `tempest arch scan` lists potential dead code, frequently changed files with legacy dependency violations, and files in different modules that repeatedly change together. `tempest arch move` moves a source file and updates its imports, preserving incoming Rust includes, telling apart TypeScript files with the same name, and checking package entrypoints first. Use `--dry-run` to preview the affected files. `tempest arch garden` refactors a ranked candidate in a separate worktree, starting from a clean copy of trunk even when run from a feature worktree, and opens a review page for changes that survive. The page shows the structural improvement, the remaining **Ask first** notes, and verified moves folded below the semantic diff. Its commands apply the change and the tightened ratchet, or dismiss the candidate until its files change. Change Review now reports new architecture violations under **Fix**, and a verified quotation showing the requested wiring moves a finding to **Ask first**.
- **Pop-out Console Log window.** Choose **View → Console Log** (or run **Console Log** from the Command Palette) to open a separate window showing errors and output captured from Tempest since launch, even in released app builds where terminal output is not visible. Filter by stream (**All**, **Errors**, **Output**) or search text, toggle **Follow** to keep up with incoming lines, copy a selected line or all visible lines, or clear the log.
- **Notification silence toggle in the title bar.** A bell button in the upper-right corner of the title bar lets you silence or restore all notifications with one click, matching Tempest 2. The icon reflects the current state (blue bell when notifications are enabled, muted bell when turned off in settings, and crossed-out bell when silenced), and right-clicking it opens **Settings → Notifications**.

## [0.42.2] - 2026-12-08

### Fixed

- Automatic Linear ticket pickup now succeeds when Tempest reaches Linear through the Claude connector without attachment support. Before, claiming a ticket failed with an error about attachments being unsupported even when the ticket itself had no attachments, because Tempest required a claim attachment before moving the ticket to In Progress.
- Repository Settings can list your Linear teams again when Tempest reaches Linear through the Claude connector. Before, picking a team key failed with "Could not load Linear teams: Linear connector does not expose workflow state position".

## [0.42.1] - 2026-12-08

### Fixed

- Connecting Linear through Claude now finds the Linear connector or plugin you set up in Claude Code. Before, the connection failed with "No Linear connector/MCP tools are available in this session" even though your Claude sessions could reach Linear.
- Fixed long titles and file locations being cut off in the PR Review Finish Pass AI Critique panel. Critique titles now wrap onto multiple lines, truncated file chips keep the line number visible, and hovering a file chip shows the full path and line number.

## [0.42.0] - 2026-12-08

### Added

- **Rendered HTML preview in PR Review.** HTML files (`.html` and `.htm`) in PR Review's Changes tab now offer a Rendered button (shortcut `R`), alongside Markdown files. Modified HTML files can be viewed as After, Before, or Side by Side, while added and deleted files render their available version directly in a sandboxed preview with scripts and external network requests blocked.
- **Connect Tempest to Linear through Claude Code in JSON mode.** Under **Settings → Linear → Claude connector**, click **Use Claude** to fetch and update Linear data through Claude Code's configured Linear connector or MCP server when you cannot sign in to Linear directly or create a personal API key (with an optional MCP server name field if your connector uses a custom name). Once connected, **New Worktree → From Linear**, `tempest worktree create --from-issue`, automatic ticket pickup, **Repository Settings… → Linear** team and status pickers, and moving issues to **In Progress** / **Done** all work through Claude in JSON mode, with local file and shell tools disabled and session persistence turned off so background queries never clutter **Chat History**.

## [0.41.0] - 2026-12-08

### Added

- **Clickable file links and file paths in agent chats.** File paths, `file://` links, and editor hyperlinks printed in agent and shell terminals (as well as the Run pane), **Chat History**, the **AI Context** panel in the Git and Jujutsu views, **Claude Cloud Sessions**, and PR Review's **Ask** answers are now underlined on hover and open in the editor (or jump straight to changed files in PR Review's diff) when clicked — jumping directly to `:line`, `#L<line>`, or `(line,col)` locations when given, and opening in a pane beside the terminal when split so your chat stays in view. Hold **⌥** while clicking — or right-click a file path in a terminal and choose **Open in Built-in Editor** (alongside **Open File** and **Copy Path**) — to open any text file directly in Tempest's built-in editor.
- **Invoke Change Review directly from agent sessions with `/tempest:change-review`.** Typing `/tempest:change-review` (optionally followed by extra context or focus notes) in Claude Code, Antigravity, or Pi now starts the same Tempest Change Review workflow directly without having to ask the agent in prose to call the MCP tool. Claude Code picks it up through Tempest's MCP prompt (`change-review`), Antigravity through Tempest's per-session plugin injection, and Pi through Tempest's session extension; none of these modify your `~/.claude`, `~/.gemini`, or `~/.pi` configs. In Codex (whose terminal UI rejects custom `/` slash commands), typing `tempest:change-review` without the leading slash triggers the same MCP review immediately. Respects **Settings → Agents → Change Review** (not offered when set to **Off** or on SSH hosts).

### Fixed

- Building or updating a reading guide in PR Review (**Build Guide**, **Rebuild Guide**, or **Update for new commits**) now keeps running in the background when you switch to another pull request. Before, clicking away lost the in-progress state and dropped the finished guide if you returned before it finished. Pull requests with a guide build in progress now show a `✦ Building…` badge in the sidebar, keep showing progress if you return to them, notify you when they finish or fail in the background, and let you build guides for multiple pull requests at once.
- **PR Review diagrams now render larger by default and include zoom controls inline and when popped out.** Inline Mermaid diagrams in PR Review's Summary brief now render at full natural scale (with higher-resolution rasterization and a taller scrollable frame) instead of shrinking wide or tall diagrams down to fit the card, and add **−**, zoom percentage (click to reset to 100%), **+**, and **Fit** buttons right in the diagram header. Clicking **Pop out** now opens an interactive diagram page that starts at a readable scale (100%–150%, never squished to the pane width) with a floating zoom bar (**−**, **100%**, **+**, **Fit**), drag-to-pan, pinch/Ctrl+scroll zoom, and keyboard shortcuts (`+`, `-`, `0`, `f`). Before, wide and complex diagrams appeared too small to read inline and stayed shrunk when popped out into a browser tab.
- **Line diff counts on worktrees now measure only your branch's real changes.** Before, the `+` / `−` counts in the sidebar, status bar, **Session** panel, and **Agent Runs** could reach tens or hundreds of thousands of lines: Git worktrees were compared directly against the tip of a local `main` or `master` branch instead of where your branch forked from trunk (counting every commit that landed on trunk since you branched, or since your local `main` checkout was last pulled), Jujutsu workspaces counted commits merged in from trunk and failed when sitting on trunk itself, and package directories (`node_modules`, `vendor`, `.yarn`, `Pods`, `.venv`), compilation and build outputs (`target`, `dist`, `build`, `out`, `.next`, minified bundles, source maps), and lockfiles were all included in the total. Tempest now compares against the closest fork point on trunk (checking `origin/HEAD` and `origin/main` alongside local branches) and skips package, build-output, lockfile, and generated paths (honouring `linguist-generated` and `linguist-vendored` in `.gitattributes`).
- **Auto-fix** and **PR Review** now detect pull request merge conflicts reliably after the target branch moves. Before, GitHub could leave a pull request's mergeability stuck as unknown after another pull request merged into the base branch, so **Auto-fix** never told the agent to resolve the conflict (and **PR Review** could keep showing **Checking merge…** until the pull request was opened on GitHub or a merge attempt failed). Tempest now triggers GitHub's mergeability check when merge status is unknown, re-checks promptly until GitHub finishes, re-checks other open pull requests in the same repository right after a pull request merges, and re-checks immediately if a merge attempt fails due to conflicts.
- Fixed missing icons in the app, including the Change Reviews and Claude Cloud Sessions buttons in the left activity bar (as well as the Change Reviews panel, PR Review, browser downloads, and server indicators). Before, those icons were not bundled in the app's icon assets and rendered blank.
- Opening a review from the right-hand **Session** panel now shows **Loading change reviews…** instead of briefly flashing **No change reviews yet**, ensures the view repaints once a pending review lookup finishes, and resets the findings filter back to **Shown** when switching to another review.

### Changed

- **Building a PR Review guide is much faster and streams into view as sections finish.** Clicking **Build Guide** now runs three parallel headless passes (**Orientation & Intent**, **Chapters & Diagram**, and **Post-Pass Critique & Quiz**) over a shared prompt prefix with local caller and test blast-radius hints, streams the orientation brief and guided chapters into view as each section finishes while **Finish Pass** completes in the background (keeping the existing guide intact during rebuilds), and fetches PR metadata and commit messages in parallel. Background pre-building uses the same three-pass parallel pipeline without intermediate snapshots, and **Update for new commits** uses fast single-turn mode when the changed diff fits in the prompt (keeping read-only tools enabled if truncated). Fast mode uses low reasoning effort across all agents, skips MCP startup, slash commands, session saving, and built-in tools on Claude when the full diff fits, runs Codex ephemerally, and skips slash commands on Antigravity — automatically falling back to baseline flags on older agent CLIs — while keeping every guide feature intact.
- **⌘-click (Ctrl+click on Linux) now consistently opens links in your default OS browser.** Anywhere a plain click opens a link in a Tempest browser tab — terminals, the Session panel (artifacts, linked issues, pull requests, and sources), the **Open in browser** and check **Open on GitHub** buttons in PR Review, and **Open in Browser** in Claude Cloud Sessions — holding ⌘ (Ctrl on Linux) now opens it in your system default browser instead. Terminals previously used Option-click (`⌥Click`), and the terminal right-click menu now shows `⌘Click` (`Ctrl+Click` on Linux) beside **Open Link in Default Browser**.
- **Claude, Codex, and Antigravity sessions can now use Tempest's tools without asking for approval.** When Tempest starts Claude, Codex, or Antigravity (both locally and on SSH hosts), it pre-approves Tempest's MCP tools for that session while keeping your existing permission rules and prompts for everything else intact.
- **Worktrees with open pull requests now show a PR badge in the left sidebar instead of line diff counts.** When a worktree has a single open (or draft) pull request, the sidebar shows its PR number (`#123`) in place of the `+` / `−` line change badge. When a worktree has multiple open pull requests, it shows a count indicator (`2 PRs`) that you can click to reveal all of them inline under the worktree. Clicking any pull request opens it in a Tempest browser tab; ⌘-click (Ctrl-click on Linux) opens it in your OS default browser.
- The **Change Reviews** entry and in-progress **Change Review** card in the right-hand **Session** panel now show a chevron, hover link highlight, and **Open in Change Reviews** tooltip so it is clear they link directly to that worktree's review on the **Change Reviews** screen.
- **Reorganized the menu bar with new Edit and Tools menus and a cleaner Tempest menu.** **File** now holds **Go to File**, **Open Recent File**, **Open with Neovim**, and **Open with Built-in Editor** alongside **New Window** and **Close Window**. A new **Edit** menu adds standard **Cut**, **Copy**, and **Paste** items (working in inputs, the built-in editor, terminals, browser panes, and native dialogs) along with **Find in Files** and **Replace in Files**. A new **Tools** menu brings together **Show Command Palette**, **Export Review Statistics**, and all commands from the former **Editor** menu (**Find References**, **Rename Symbol**, **Go to Symbol**, **Signature Help**, **Format Document**, and **Format Selection**). **Toggle Sidebar** has been removed from the **Tempest** menu (it remains available from the toolbar button and command palette).

## [0.40.0] - 2026-12-07

### Added

- **Browse past and in-progress Change Reviews per worktree, with point-in-time file previews and live progress in the Session panel.** Click the **Change Reviews** icon in the activity bar — or run **Change Reviews** from the command palette — to inspect every change review that ran for a worktree (whether started by an agent over MCP, `tempest review`, or **Review Changes** in the app). Each review shows who invoked it, the request given to the reviewers, reviewer outcomes, and all findings filterable across **Shown**, **Fix**, **Ask first**, **Withheld**, and **All**. Clicking any finding's file link (or a checker's file citation) opens an inline syntax-highlighted preview of that file as it existed at the exact time the review ran — including uncommitted working-tree edits captured when the review started, with a **File** / **Diff** toggle and an **Open Live** button to jump to the current file in the editor (older reviews fall back to the recorded commit). While a change review is running from any source, the right-hand **Session** panel shows a live progress card with elapsed time, pipeline stage indicator (**Diff**, **Review**, **Pair**, **Check**), progress bar, and per-reviewer status; clicking it opens the **Change Reviews** screen directly.
- **Ask automatically picked-up Linear agents to open a pull request.** Under **Repository Settings… → Linear**, turning on **Automatically pick up available Linear tickets** now offers **Ask the agent to open a pull request when done** (`linear.requestPr` in `repo-settings.json`, off by default). When turned on, the agent launched for each picked-up ticket is instructed to push its branch and open a pull request with `Closes <TICKET-ID>` in the description once its changes are verified and committed, and the repository's summary in **Settings → Linear** shows `Requests PR`.
- **Linear ticket comments are included in the agent prompt.** When Tempest builds an agent prompt for a Linear issue — through automatic ticket pickup, **New Worktree → From Linear**, or `tempest worktree create --from-issue` / the `create_worktree` MCP tool (when no custom prompt is provided) — it now fetches the issue's comments (including any quoted passage on inline comments) and includes them as quoted context in chronological order (with threaded replies grouped under their parent comment and bounded so very long threads keep the most recent discussion).
- **Order worktrees by creation date, last modified, or manually with drag and drop.** The **WORKTREES** heading at the top of the sidebar now has an ordering menu (also under **Settings → General → Worktrees → Worktree order**, `worktreeOrder` in `config.json`) to sort each repository's worktrees — including linked and unlinked SSH host worktrees — by **Creation date** (newest first), **Last modified** (most recently committed or edited first), or **Manual** (the default). When set to **Manual**, drag any worktree row onto the top or bottom half of another worktree in the same repository to place it above or below; your order is saved per repository in `session-state.json`, stays intact across renames and when temporarily switching to another ordering mode, and syncs across open windows.
- **Opt-in local statistics for PR Review and Change Review.** Turn on **Gather PR Review and Change Review statistics** under **Settings → Diagnostics → Review statistics** (`reviewTelemetry.enabled` in `config.json`, off by default) or from PR Review's feedback bar to record structured local metrics in `review-telemetry.jsonl` (private `0600` file, rotated at 10 MiB). For PR Review, Tempest records diff load timings, mechanical/pure-move line folding, cached guide hits, file dwell time by category, guide build latency and verification health (grounded claims, unplaced hunks, rejected quotes, unexplained files, failures), guided-mode switches, block ratings, inline Ask latency and pin/comment follow-through, critique-to-review conversion, quiz scores, diff toggles, comments, review submissions, and Checks panel/fix/re-run usage. For Change Review (`tempest review`, MCP tools, and **Review Changes**), Tempest records run source, total and per-stage latencies, per-agent reporting and failure rates, focused-pass yield, pairing fallbacks, Fix / Ask first / Withheld counts and reasons, checker batch failures, intent and open-reading quote verification rates, harm ordering, and repeat-review fix resolution and diff growth. Source code, diffs, comments, finding prose, and prompts are never recorded. Export a redacted JSON bundle and companion Markdown debrief (with repository names, PR numbers, worktree paths, file paths, commit hashes, and review IDs replaced by anonymous labels, ready to share or pass to a Tempest session) from **Settings → Diagnostics**, PR Review's feedback bar, the **Export Review Statistics** command, or `tempest review stats` (`export`, `status`, `clear`, and `--unredacted` / `--json`).
- **Agents can open quiet helper sessions that do not notify when they finish.** `launch_agent` and `create_worktree` now accept `notify_on_complete: false`, and `tempest agent launch` and `tempest worktree create --agent` accept `--no-notify`, to suppress turn-completion notifications, notification sounds, and completion counts on the Dock and Attention badges for that session (for example, delegated code review sessions whose results the parent agent handles itself). Permission prompts that need your input still notify as usual, and the session still appears in the sidebar and Attention list.
- **Specify additional custom instructions for automatically picked-up Linear tickets.** Under **Settings → Linear → Automatic ticket pickup**, a new **Additional instructions** textbox (`linearAutoPickupInstructions` in `config.json`) lets you write multi-line instructions appended to the initial agent prompt for every Linear ticket picked up automatically across all repositories, alongside a **Settings…** button on each enabled repository card to jump straight to its **Repository Settings…**. Per-repository **Additional instructions** in **Repository Settings…** (`extraPrompt` in `repo-settings.json`) now use a larger multi-line textbox and note when global instructions from **Settings → Linear** also apply.

### Fixed

- **Pull request discovery and Auto-fix now run continuously in the background.** Before, Tempest only noticed pull requests opened by an agent or on a worktree's branch while that worktree was selected with the Session panel open, so new pull requests in unfocused worktrees (or when the Session panel was closed) were not detected or watched until you switched to that session. Tempest now checks all worktrees' agent transcripts and repository branches in the background, applies your **Settings → Agents → New pull requests** defaults (such as **Auto-fix**, **Merge when ready**, and **Auto-archive on merge or close**) immediately without waiting for focus, fetches review feedback right away when Auto-fix turns on automatically, resolves running agents even in worktrees you have not clicked yet, and checks watched pull requests in the background every 30 seconds instead of every two minutes.
- Antigravity tabs now stay marked as working while background tasks, workflows, or subagents are still running after the main session yields to wait for them, and child subagent hook events no longer overwrite the main session or prematurely mark the tab done. Before, an Antigravity tab could switch to done and trigger completion notifications while its subprocesses were still working.

### Changed

- **The Session panel now has an Instructions section above Changes for linked tickets and plan files.** Linear and GitHub issues linked to a worktree move out of **Changes** into **Instructions** directly above it, alongside links to any plan files written for the session (Claude plans under `~/.claude/plans`, Antigravity plan artifacts, and plan Markdown files edited in the session). Click a plan file to open it in the Markdown viewer, or use its **…** menu to **Open in editor** or **Copy path**.
- The **Environment** and **Context** sections in the Session panel now start collapsed, and **Context** shows only the percentage of context in use beside its heading until expanded.

## [0.39.0] - 2026-12-07

### Added

- **Choose whether custom scripts stay open, close on completion, or run in the background with a notification.** In **Run → Manage Scripts…**, each custom script now has a **Run pane** choice (**Keep open**, **Close on complete**, or **Notify only**, stored as `outputBehavior` in `repo-settings.json`). **Keep open** behaves as before. **Close on complete** opens the Run pane while the script runs and closes its tab (and hides the Run pane if nothing else needs it) once the script exits with status 0, leaving it open if it fails or is stopped. **Notify only** runs the script without raising the Run pane and posts a notification when it finishes; on failure, the tab is kept in the Run pane so clicking the notification opens the output.
- The sidebar always shows a **HOSTS** heading, even before you add a host, with a **+** button that opens **Add SSH Host…**. Before, the heading appeared only once you had a host, and adding one meant going through the **…** menu beside **Add repository**.
- **Add a Folder on an SSH host now shows the folders there as you type.**
  Under the path field is a list of the folders in the one you have typed,
  asked of the host, narrowed to those starting with what follows the last
  `/` (at most ten at a time: type more of the name to narrow them). Click
  a folder to go into it, or `..` to go up, and press Tab to complete the
  name you are typing, as a shell does; Tab stays in the field. Hidden
  folders appear once you type a `.`.
- **View, create, follow, and steer Claude Cloud and Managed Agents sessions in Tempest.** Click the **Claude Cloud Sessions** cloud icon in the activity bar — or run **Claude Cloud Sessions** from the command palette — to browse and interact with both **Claude Code Cloud** (`claude.ai/code` / `claude --cloud`) sessions and **Anthropic Managed Agents** sessions side by side. Claude Code Cloud reuses your existing `claude` CLI OAuth sign-in (`CLAUDE_CODE_OAUTH_TOKEN`, `~/.claude/.credentials.json`, or Keychain) automatically; Managed Agents uses an Anthropic API key stored in Keychain under **Settings → Claude Cloud** (or `ANTHROPIC_API_KEY`). From **Claude Cloud Sessions**, click **New Session** to start either kind (prefilling the active worktree's GitHub repository and branch), follow running sessions live (real-time event streaming for Managed Agents and live polling for Claude Code Cloud), send follow-up messages, **Allow** or **Deny** pending tool approvals, **Interrupt** a running Managed Agent, **Archive** finished sessions, click **Open in Browser** to view a Claude Code Cloud session at `claude.ai/code` in a Tempest browser tab, click **Teleport Here** to pull a cloud session into a local Claude tab (`claude --teleport`) with Tempest's hooks and MCP tools, or click **Connect Terminal** to attach via `ant beta:sessions connect`. The same workflows are also available from the command line through `tempest cloud status|list|show|events|create|send|approve|deny|interrupt|archive|agents|environments` (with `--json`).

### Fixed

- Automatic Linear ticket pickup no longer stops without saying why when Tempest's limit on concurrent agents is reached. **Settings → Linear** now shows, under each repository, that pickup is waiting for a free agent slot, how many agents are active, and the limit (`maxConcurrentAgents` in `config.json`, 8 unless set).

### Changed

- The limit on concurrent agents (`maxConcurrentAgents`, 8 unless set) now counts only agents that are working, waiting for your input, or just starting. Idle and finished agent tabs left open no longer use up a slot, so they don't stop a fan-out run or automatic Linear ticket pickup from starting new agents.

## [0.38.0] - 2026-12-06

### Added

- **Automatically pick up Linear tickets and keep their statuses in sync.** Open **Repository Settings…** for any repository to configure its Linear team, workflow status names (**Available**, **In Progress**, and **Done**, with quick-pick buttons loaded from your Linear workspace), and whether Tempest transitions tickets automatically. Creating a worktree from a Linear issue (via **New Worktree → From Linear**, automatic pickup, `tempest worktree create --from-issue`, or the `create_worktree` MCP tool) moves the ticket to the configured **In Progress** status, and archiving a Linear-linked worktree in Tempest moves it to the configured **Done** status (skipping tickets already marked completed or canceled); either transition can be disabled independently per repository. Turn on **Automatically pick up available Linear tickets** in **Repository Settings…** to continually claim up to a configurable number of **Available** tickets (1–10, prioritized by Linear priority and ticket order, optionally filtered by team, assignee scope, and label), write a per-instance claim marker and move each ticket to **In Progress** before creating its worktree (verifying the claim marker still belongs to this instance so two machines racing on the same ticket do not both start it), and start a coding agent to work on it until completion. Archiving a finished worktree frees a slot and triggers the next available ticket right away. Repositories with automatic pickup enabled show an `Auto N/M` badge in the sidebar, offer **Check for Linear Tickets** in their right-click menu, and appear under **Automatic ticket pickup** in **Settings → Linear** with **Pause**/**Resume** and **Check Now** controls. **Connect with Linear** now requests read and write access; existing read-only sign-ins see a **Reconnect** prompt in **Settings → Linear**.
- **Pull requests for a folder on an SSH host.** **Create Pull Request…**, **Link Existing Pull Request…**, **View PR in Browser** and **Open Repo in Browser** now work in a host folder that is a Git repository with a GitHub `origin`. Once the folder has a pull request, **Create Pull Request…** there pushes your new commits to it, after checking with GitHub that it is that branch's pull request. The branch is pushed from the host with the host's own access to GitHub (or this Mac's keys, with **Forward SSH agent** on), and the pull request is opened and looked up with `gh` on this Mac, so `gh` does not need to be installed or signed in on the host. The form starts with the host's last commit message and warns about files left uncommitted there. Nothing is pushed when the folder is on the repository's default branch, when its branch already has an open pull request, or when `origin` pushes to a different GitHub repository than it fetches from. Before, these commands said they were not available for a folder on another machine. **Check Out Pull Request for Review…** still makes its worktree on this Mac only, and the review-comment monitor and Session panel are not offered in a host folder yet.
- **Run scripts in a folder on an SSH host.** A host folder's toolbar now has the **Run** menu, and **Run Script** and the Run pane work there: Tempest reads the folder's `package.json`, `pom.xml` and `build.gradle` on the host, and offers the custom scripts of Repository Settings when the folder's repository is linked to one on this Mac (**Manage Scripts…** opens them). A script runs on the host, in that folder, through your login shell there (so your `PATH` and start-up files apply), with `WORKTREE_NAME`, `REMOTE_REPOS` and its parameters set; a script file under your home directory is found under your home directory on the host. Stop, Restart and closing the tab end it on the host, and scripts end when Tempest quits, as they do on this Mac.
- **External formatters and language servers in SSH host folders.** Opening a file in a worktree or folder on an SSH host in the built-in editor now runs language servers and external formatters directly on that host. Language servers installed on the host (on the host's login `PATH`, or in the project's `node_modules/.bin` for JavaScript/TypeScript and other npm-based servers) provide diagnostics, hover, go to definition, completions, code actions (⌘.), Find References (⇧F12), Rename (F2, across open tabs and unopened files inside the host worktree), Go to Symbol (⌘⇧O), signature help (⌃⇧Space), range/on-type formatting, status bar logs, and resident memory usage measured on the host; automatic language-server installation is disabled on SSH hosts so nothing is downloaded or installed there without your say-so, and missing servers explain what to install on the host. Format Document (⌥⇧F), Format Selection (⌘⌥⇧F), format on save, and `.editorconfig` indentation and whitespace rules now work on SSH host files too, running Prettier, Ruff, Black, clang-format, gofmt, rustfmt, dart format, terraform fmt or shfmt on the host and falling back to the host's language server when no external formatter applies.
- **Find in Files works in a folder on an SSH host.** ⇧⌘F searches the host's files on the host itself as you type, with the same match-case and regular-expression switches, and choosing a result opens that file from the host in the editor at the matching line. It uses ripgrep if the host has it, and otherwise `git grep` (in a Git repository) or `grep`, so nothing needs installing there. Before, Find in Files said it was not available for a folder on another machine.
- **Choose where a fan-out run's contestants go from the command line.** `tempest run fan-out --place` and the `place` option of the `fan_out_agents` MCP tool take `auto` (the default: this Mac until it is busy, then SSH hosts with room), `here` to keep every contestant on this Mac however busy it is, or an SSH host's name to put every contestant on that host. A named host must be connected and already keep a clone of the repository that has, or can fetch, the run's base commit; otherwise the run is refused before any worktree is made. Contestants sent to a host avoid worktree and branch names already used there, so running the same fan-out twice works.
- **Replace across files right inside Find in Files.** Click the disclosure arrow beside the Find in Files (`⌘⇧F`) search box — or run **Replace in Files** (`⌘⌥F`) from the command palette — to open the replace bar. Plain searches replace literally and regular expression searches expand capture groups (`$1`, `${name}`, and `$$` for a literal `$`) using the same Match Case (`Aa`) and Regular Expression (`.*`) options as search. Every result previews the original and resulting line before anything is written, with checkboxes to include or leave out individual matches or whole files, **Replace** on a single match, **Replace File** on one file, and **Replace All** with a confirmation showing the exact match and file counts. Replacements run off the main thread with live progress and **Cancel**, re-verify each file on disk before writing atomically while preserving permissions, line endings, trailing newlines, and UTF-8 / UTF-16 BOM encodings, and skip binary files, unsupported encodings, changed files, and symlinks pointing outside the worktree (reporting each skipped file and reason). Open unmodified editors reload automatically across all windows, open editors with unsaved changes update in memory as an undoable buffer edit without touching disk, overlapping replaces on the same worktree in another window are refused, and one-click **Undo** puts files back (refusing any file changed since; backups are kept for 7 days, up to 20 recent replaces). Local worktrees only: in a folder on an SSH host, Find in Files searches but Replace is not offered.
- **Monitor your pull requests for new review comments and approve agent-drafted replies.** In PR Review's Summary view for your own checked-out pull requests, turn on **Draft replies to reviews** to watch GitHub for new, unresolved review comments from other reviewers (with **Check now** to poll on demand). Claude tabs launched in a monitored worktree receive the `tempest-pr` channel server (`tempest pr-channel` over `pr-channel.sock`), which delivers incoming review comments and lets the agent submit draft replies via `submit_draft` without pushing or posting directly. Drafts appear under **Draft replies** where you can **Edit Reply**, **Approve** (or **Retry** on failure) to post the reply to GitHub, or **Dismiss**.

### Fixed

- Installing or updating Tempest's helpers on an SSH host could leave `~/.local/share/tempest/bin/.install.lock` behind if a helper installation was interrupted while waiting for or taking the lock, causing later helper installs on that host to fail with "another helper installation is in progress" until the lock directory was removed by hand. Interrupted installations now finish the lock step and release any lock they acquired before exiting.
- `tempest agent read --raw` keeps the colours and styles of an agent's terminal output as ANSI escape sequences, as it did in Tempest 2, and the `read_agent_output` MCP tool takes `raw: true` to do the same. Before, `--raw` was accepted but the output was always plain text.
- A fan-out run on a busy Mac never used an SSH host whose clone of the repository has its only remote under a name other than `origin` (such as `upstream`) when the run's base commit had to be fetched there first. The host now fetches from that remote.
- **Tempest works on Linux.** Code, diffs and terminals were drawn in a proportional font, with wide gaps between letters, because the macOS font they asked for is not there: terminals now use the desktop's monospace font and everything else an installed monospace font. Agents, Run scripts, worktree scripts and terminal editors needed `/bin/zsh`; they now start through your own login shell (`$SHELL`) and read its start-up files, as on a Mac. **Open In** lists the editors, terminals and file managers found on Linux (VS Code, Cursor, Zed, IntelliJ IDEA, Alacritty, Ghostty, kitty, WezTerm, GNOME Terminal, Nautilus, Dolphin, or the desktop's file manager) and opens them; **Reveal in Finder** is **Show in File Manager**, and opening a browser download or a file from an agent uses the desktop's default program. **Move to Trash** uses `gio` or `trash-put`. Language servers Tempest downloads (rust-analyzer, lua-language-server, clangd, marksman) were Mac builds that could not run; they are now Linux builds, and where none is published (clangd on ARM) Tempest says to install it yourself. Notifications appear through the desktop's notification service, and the notification sound plays from the desktop's sound theme. **Settings → Environment** keeps values in the desktop keyring (`secret-tool`) instead of refusing. The window carries the app id `com.tempest.app` (`com.tempest.app.dev` for development builds) for window rules. **Scheduled Work** says that schedules do not run on Linux yet, rather than seeming to. Keyboard shortcuts use Ctrl where a Mac uses ⌘ (Super works too), and are shown that way, as Ctrl+Shift+P, in the command palette, **Settings → Keyboard** and tooltips; shortcuts you record are kept in a form that works on both systems. In a terminal, Ctrl with a letter still goes to the program (Ctrl+C, Ctrl+R, Ctrl+W, Ctrl+Q) and the terminal's Copy, Paste and Find are Ctrl+Shift+C, V and F; with Vim on in the editor, Ctrl with a letter is Vim's.
- **Install herdr-core…** can no longer open overlapping install prompts or run two installers at once across windows, closing the window before answering no longer suppresses the startup offer on the next launch, and install progress and completion notices now update across every open window (and avoid re-running the installer before you quit and reopen Tempest).
- In **Manage Scripts…**, **Test Run** status updates (running, exit code, and errors) now notify the dialog directly rather than relying on an unrelated refresh to repaint.

### Changed

- **Change Review looks harder at filters, and asks before widening a change.** When Codex is one of the reviewers of `tempest review`, it also makes a separate pass that only tries to get past whatever the change filters, redacts or validates, and looks for output that skips such a filter: the kind of defect a general review tends to miss. The report's Reviewers line says when it ran. A finding in older code that the change merely adds a new way to reach now goes under **Ask first**, with a line saying so, because fixing it would mean changing code the change did not write. The **Ask first** list now starts with the findings that would be serious to leave (a leak, lost data, a safety check passed, work silently skipped), each with a line saying why. Up to 40 findings are checked against the code, where it was 24.

## [0.37.0] - 2026-12-06

### Added
- **Read failing check logs and send them to an agent by hand in PR Review.** Clicking the checks line under a pull request's title (or any check on its Summary page) now opens a **Checks** panel listing every check with its status, duration and a button to open it on GitHub, failed checks first. Selecting a failing check fetches its failing step's output through `gh` off the main thread and shows it trimmed in a read-only monospace viewer where you can select, copy, search (⌘F) and toggle **Show more** for the full log; logs are rendered strictly as plain text. Click **Send to agent** on a single failing check or **Send all failed** for the pull request to review and edit the message before sending it to a running agent in the pull request's worktree or starting a new Claude, Codex, Pi or Antigravity tab there — offering **Check Out Pull Request** first when no worktree has it, and showing PR Review's warnings when the checkout is behind the pull request's head, when the pull request was opened by someone else, or when **Auto-fix** is on and already sent the same check run. Manual sends are recorded in `pr-watch.json` so **Auto-fix** will not resend the same check run, and state stays in sync when two windows show the same pull request. For GitHub Actions failures, **Re-run failed** asks for confirmation and re-runs failed jobs through `gh`.
- **Opt-in exact session resume for Claude Code and Pi when moving a worktree to an SSH host.** In **Move Worktree to Host…**, when a local Claude Code or Pi session transcript exists for the worktree and the host has Python 3.6 or newer, an opt-in checkbox (off by default, naming the session file, its size, and the exact destination path, and disclosing that the conversation's contents will be stored on the host) copies only that session's transcript (`0600` permissions, with its working directory rewritten for the host checkout) and resumes the exact session there (`claude --resume` or `pi --session`). If Python 3.6+ is missing or too old on the host, the option is greyed out with the reason while the hand-off prompt stays available; Codex and Antigravity continue to use the hand-off prompt. If copying, verifying, or launching the resumed session fails, Tempest leaves your local agent running and offers an explicit **Continue with Hand-off Prompt** button rather than switching silently.
- **The phone daemon tells the coming Tempest phone app about everything the sidebar shows.** Besides agents, it now lists plain shell terminals, and worktrees and folders on SSH hosts, each where the sidebar lists it and with its terminals and agents. It says whether a tab in Tempest shows each agent and terminal, or whether it is running in the background with no tab open, or orphaned, as the Session Manager does, so the phone can tell background agents apart. Each worktree also comes with exactly the dot beside it in the sidebar, which counts shells that report a status and leaves out agents that have ended or have not reported anything yet. It also says which worktrees are hidden from the sidebar, and how an ended agent or terminal exited.
- **Create a worktree from a Linear issue.** The New Worktree dialog has a new **From Linear** tab with a searchable list of your open Linear issues (assigned to you or created by you). It also takes an issue ID such as `TEM-9` or the issue's Linear link. The new worktree is named from the issue (`tem-9-<title>`) and is on the branch name Linear suggests, so Linear links the pull request to the issue. Like **From Issue**, it can start an agent with the issue's title and description as its prompt. The sidebar and Session panel show the linked issue (**Open in Linear**), and Open PR adds `Closes TEM-9` to the description. Connect Tempest to Linear in the new **Settings → Linear** page: **Connect with Linear** opens Linear in your browser to approve Tempest (it asks only to read), or paste a personal API key instead. Either is kept in your Keychain, apart from your agents' variables, and **Disconnect** forgets it, first revoking Tempest's access at Linear if you connected through Linear (if Linear cannot be reached, Tempest stays connected and says so, so you can try again). Connecting again or saving a key over a Linear sign-in revokes the old one the same way, and keeps it if Linear cannot be told. `tempest worktree create --from-issue TEM-9` and the `from_issue` option of the `create_worktree` MCP tool accept Linear issues too, using the same connection (or `LINEAR_API_KEY` in the environment).

### Fixed

- Scanning an agent's past sessions for the first time (when opening Chat History, the Git or Jujutsu view's AI Context panel, or PR Review's Agent History) used to hold up the Session panel, other Chat History tabs, and session change markers until the whole scan finished. Each agent's history now scans without blocking other views from reading sessions.

## [0.36.0] - 2026-12-06

### Added
- **Agents and the `tempest` command line can make worktrees on SSH hosts too.** `create_worktree` (and `tempest worktree create`) now places a new worktree the way the New Worktree dialog's **Automatic** does: on this Mac unless it is busy and a host that takes new worktrees has room and already keeps a clone of the repository. Pass `place` (`--place`) as `here` to keep it on this Mac or a host's name to use that host. The reply says which machine it went to and why, the worktree's path is `ssh://host/path`, and an agent asked for starts there with the hooks and MCP tools the host's Tempest helpers allow and your Keychain variables only if you allowed them for that host. `launch_agent` (`tempest agent launch --worktree ssh://host/path`) can now start an agent in a host worktree from this Mac. Worktrees from a pull request or an issue, and Jujutsu repositories, stay on this Mac.
- **Fan-out runs spread their contestants onto SSH hosts when this Mac is busy.** Contestants are placed one by one, as **Automatic** places a new worktree, so one run can use this Mac and several hosts. A host is used only if it already keeps a clone of the repository that has (or can fetch) the run's base commit; each contestant there starts at exactly that commit, and otherwise stays on this Mac. In **Agent Runs**, a contestant on a host shows its changes, status, **Agent** and **Diff** like any other; **Keep this one** works with a winner on a host and asks once whether to delete the other contestants on hosts (with their branches if you choose), skipping any whose agent is still running there. **Open PR** and the side-by-side file compare are for contestants on this Mac only.
- **Limits for each SSH host.** Each host that takes new worktrees has its own **Limits on** group in Settings → SSH Hosts (load for each core, working agents, agent sessions open), so a large server can take more than a small one. Each limit is this Mac's until changed there (`hostSettings.<host>.placement` in `hosts.json`).
- **Review a change before opening a pull request.** `tempest review`, run in a worktree, has two reviewers look independently at everything the worktree has changed since it left trunk (committed or not; `--base` names another branch). The reviewers are Claude and Codex when both are installed, or the one there is twice (Antigravity reviews only when named with `--agent antigravity`), and neither sees the conversation that wrote the change. The report is made to be handed to an agent to fix without your reading it first. After the two reviewers, a third run checks each finding against the code: does it hold, did this change cause it, and does anything written (a comment, a test, the docs, the request) say the behaviour is meant. **Fix** lists what holds, comes from this change and has nothing written against it, so that fixing it neither undoes something done on purpose nor makes the change grow. **Ask first** lists what holds and comes from this change but goes against something written down, or is a defect only if the request is read one way when it can fairly be read another, with the quotation and where it is: those are yours to decide, and agents are told to change nothing for them. Anything minor, about style, already there before the change, not tied to a line the change touches, or not confirmed by the check is counted and not shown (`--all` lists it), and a review that finds nothing says so. Claude does the checking when it is installed; if the check does not finish, the findings are listed marked as not checked. How serious a finding is comes from a fixed table (what goes wrong, and what it takes for it to happen), not from the reviewer's own opinion, so the same finding is rated the same way every time. `--request` or `--request-file` says what the change is for, so that missing requirements can be found. It works with Tempest closed, takes a few minutes, keeps each report (`tempest review show <id>`), and is documented in `tempest --skill`. Not available on SSH host folders. In the app, **Review Changes** in the command palette reviews the selected worktree and opens the report as a page beside your work when it is done, and **Show Last Change Review** opens the newest one again. Agents working in Tempest can run the same review themselves, and **Settings → Agents → Change Review** says when: **When asked** (the default) offers it to agents and tells them to run it only when you ask for a change review; **Before every pull request** tells them to run it, and fix what it finds, before opening one; **Off** neither offers nor mentions it. Whichever you choose, agents are told to fix what is under Fix and no more than each finding describes, to change nothing for what is under Ask first and bring it to you with its quotation, to leave alone what was not shown, and to review a change at most twice. The choice applies to agents started afterwards, and is `changeReview` in `config.json`.
- **Move a local Git worktree to an SSH host and carry on there.** Choose **Move Worktree to Host…** from the command palette or a local Git worktree's context menu to send your branch to a linked checkout on a connected SSH host. A preflight dialog shows the target host, branch, what will be pushed and where, and what stays on this Mac (running terminals, dev servers, and gitignored files such as `.env`), refusing cleanly when the host is unreachable, the repository is not linked there, the branch is the default branch (verified against the remote server's advertised `HEAD`), no remote is shared, or an agent in the worktree is mid-turn or waiting at a permission prompt (offering to wait rather than interrupting it). Uncommitted changes are never committed silently: commit first, or opt in to create a work-in-progress commit from the exact reviewed file list on the branch. Code travels through Git with an explicit non-force refspec push to the same-named branch, creates the worktree on the host (running the repository's prepare script and gating handover on it), and verifies that the host's branch and `HEAD` match the pushed commit before carrying the agent on. Tempest starts a fresh agent of the same kind on the host with a hand-off prompt (the branch, recent commits, last request, and where things stand). Your local worktree is kept and marked **Moved to `<host>`** in the sidebar and toolbar with a one-click jump to the host folder, and its local agent is stopped only after the host agent confirms startup (or on explicit confirmation when Tempest helpers are not installed on the host) and only if the local agent stayed idle.

### Changed

- **Automatic placement spreads new worktrees across SSH hosts instead of piling them onto one.** Before, worktrees made one after another all went to the same host, because neither its load average nor its count of working agents moves for a minute or more after a worktree is made. Each placement is now remembered for ten minutes, or until an agent opens in the worktree, and counted as an agent starting on its machine, so the next one sees it, whether it is made in the dialog, by an agent, or from the command line. A host is chosen by how much room it has left against its own limits, counting its working agents as well as its load, rather than by load alone. Agents that have not yet reported what they are doing count as working, and a new limit, **Agent sessions open** in Settings → SSH Hosts (`placement.maxLiveAgents`, default 12, 0 for no limit), counts idle sessions too, so a machine full of sessions waiting for you is not treated as empty.
- Antigravity now only reads when it writes a pull request guide, answers a question in Code Review or reviews a change: it runs in its plan mode, with a short list of read-only shell commands allowed.

## [0.35.0] - 2026-12-06

### Added
- **Let git on an SSH host use this Mac's SSH keys.** A new **Forward SSH agent** checkbox per host in Settings → SSH Hosts (off by default, and asked about before it is turned on) forwards your Mac's ssh-agent to that host while it is connected. Git there can then clone, fetch and push with your keys: when a new worktree's repository is cloned on the host, in the Git view, and in terminals and agents you start there afterwards. This fixes "Permission denied (publickey)" when the host's own key is protected by a passphrase or the host has none. The keys never leave this Mac, but anyone with root on the host can use them while it is connected, so turn it on only for machines you trust. If cloning on a host fails this way, the New Worktree dialog now says how to turn it on.
- **The Session panel lists the artifacts Claude publishes to claude.ai.** Pages a Claude session publishes with the claude-artifacts tools now appear under **Artifacts** with their title (updated when Claude renames one) and how many versions it published. Click one to open it in a browser tab beside the agent, or ⌘-click to open it in your default browser; the same works for the pages, documents and diagrams an agent shows in Tempest. Hovering over a published artifact shows its address.
- **Expand diff context and jump to the top of the enclosing method in PR Review.** In PR Review's Changes view, shorter methods now automatically expand above each diff hunk so the method signature is visible without clicking. For longer methods, each hunk's gap bar shows a **↑ Top of `<method>`** button that expands all the way back up to the method signature in one click, alongside **↓ 20**, **↑ 20**, and **All** buttons to reveal surrounding lines between hunks, at the top of the file, or to the end of the file (in both unified and split layouts).

### Fixed

- Git could hang (the Git view's changes never loading, a commit or refresh that never finished) when a language server, a language server install or an SSH host port forward started at the same moment: that program kept git's output open, and Tempest waited until it exited. Those programs now start without any of Tempest's open files but their own input and output.
- Opening a terminal, launching an agent or saving a file in a worktree just after **Keep** in Compare Agent Runs had finished with it could be refused now and then with "this worktree is currently being deleted". Tempest now waits up to half a second for Keep to let go before saying so.
- **Full File** context expansion in PR Review used to be hidden when a repository was not checked out locally and failed when the pull request's latest commit was not fetched locally; it now falls back to reading the file at the pull request's commit from GitHub, and inline comment buttons stay limited to lines inside the original diff hunks so comments on expanded lines cannot fail to post. When GitHub truncates a large pull request's diff so fewer files are returned than the pull request changed, the Changes sidebar now says how many files are shown with a **GitHub** button to open the full diff.

### Changed

- **Clicking a link in a terminal now opens it in a Tempest browser tab.** Click any `http://` or `https://` address or hyperlink in a terminal tab or the Run pane to open it in a browser tab (in a pane beside the terminal when the window is split, or in front in the same pane otherwise), even inside full-screen programs and coding agents that track the mouse — previously those programs swallowed plain clicks and links opened in the default browser unless you held ⌘. Hold **⌥** while clicking to open the link in your default browser instead, or right-click a link for **Open Link in Browser Tab**, **Open Link in Default Browser** and **Copy Link**.
- **Check for Updates…** now sits directly below **About Tempest** at the top of the **Tempest** menu.
- The New Worktree dialog suggests only your local branches. Check **Show remote branches** under the branch field (or Tab to it and press Space) to include branches that are only on a remote, such as those left on GitHub by merged pull requests. A remote branch you type in is still recognized and marked "remote". In a Jujutsu repository, remote bookmarks are offered as `name@remote`, and a bookmark you deleted locally but have not pushed is no longer suggested as if it still existed.
- **Manage Scripts and Repository Settings are now two separate dialogs.** **Manage Scripts…** in the Run menu shows only the scripts Run Script offers: the package.json, Maven and Gradle switches and your custom scripts. **Repository Settings…** in a repository's menu keeps the rest: the prepare and archive worktree scripts, copying `.worktreeinclude` files, and language servers.

## [0.34.0] - 2026-12-05

### Added

- **Forward an SSH host's ports into Tempest's browser pane and agent browser tools.** Opening `localhost:<port>` or `127.0.0.1:<port>` in a browser tab of an SSH host worktree now offers to forward that port from the host's loopback (`127.0.0.1`) to this Mac's loopback, preferring the same port number and picking a free one (and saying so) when it is already taken on this Mac or by another host's forward. Forwarded tabs show a host badge in the toolbar (`host:port`, or `host:port → :local` when remapped) with one-click stop, and **Forward Port from Host…** in the command palette (and the **Ports** menu in a host worktree's toolbar) forwards a port and opens it in a browser tab. Active forwards across all hosts and worktrees appear under **Port Forwards** in Settings → SSH Hosts with their host, ports, state, owning worktree, and **Open** / **Stop** controls. Forwards use your own `ssh` configuration and keys, bind to loopback only, stop automatically after their tabs close (with a short grace period), on worktree removal, on host disconnect (reconnecting automatically if tabs still want them), and when Tempest quits, and are not auto-restarted on app launch. Coding agents running in SSH host worktrees can now use `browser_open`, `browser_navigate`, and the rest of the `browser_*` tools: loopback URLs automatically forward from the host's `127.0.0.1` for unprivileged ports (`1024–65535`), and `tempest browser forward <port>` / `forwards` / `unforward <port>` (with matching `browser_forward`, `browser_forwards`, and `browser_unforward` MCP tools) manage forwards scoped strictly to the agent's own worktree. A per-host **Allow agents to forward ports** checkbox in Settings → SSH Hosts (on by default) turns agent-started forwards off for that host. Local worktrees are unchanged.
- **Restore discarded hunks and lines right in Tempest.** Immediately after discarding a hunk or selected lines in the Git view, the confirmation notice now carries an **Undo** button to put those changes straight back and reload open editors. To recover an older discard, open **Restore Discarded Changes…** from the command palette or the Git view's toolbar menu (**…**): it lists the worktree's saved backups newest first with the file, line counts, age, retention rule (kept for 7 days, up to 50 backups), restored badge, and a syntax-coloured patch preview. Restoring checks cleanly before touching the working tree so it never partially applies or silently overwrites newer edits, offering **Open Patch File** when a backup no longer applies; restored backups stay listed and marked restored until pruned. Works in SSH host folders as well as local Git worktrees, and wholly discarded untracked files now restore their original Unix permissions (such as `0600`).
- **Send multi-line diff comment batches to running agents on SSH hosts.** Sending a multi-line comment batch (or other multi-line prompt) to a Claude, Codex, Pi or Antigravity tab already running on an SSH host used to be refused because typing raw newlines over SSH could submit early if bracketed paste dropped. Tempest now stages the batch in a private (`0600`) file under `~/.local/share/tempest/messages/` on the verified host (pruned on subsequent successful multi-line sends after 24 hours or beyond 50 files) and types a single-line pointer through herdr-core so half-typed drafts, permission prompts and zero-disclosure host checks stay intact.
- **See which `.worktreeinclude` files each fan-out contestant received.** Multi-agent fan-out runs now keep each contestant's `.worktreeinclude` report in `fan-out-runs.json` (older run files continue to load) and display what was copied, what was skipped or refused and why, and any limit hit in the **Agent Runs** view, `tempest run show` (and `--json`), and the `fan_out_agents` MCP tool reply — calling out any contestant that did not copy a file sibling contestants copied, along with the skip reason when recorded.
- **Read Markdown changes rendered.** When the file you are looking at in PR Review, the Git view or the jj view is Markdown, a **Rendered** button beside the diff layout switch shows the new document as it reads, with its changes marked: added paragraphs, list items, tables and code blocks on green, removed ones on red, and reworded ones with the removed words struck through and the added words highlighted in place. Click it again (**Text** in the Git and jj views) to go back to the line diff; in PR Review **R** switches too, and the choice holds as you move between files. In PR Review the rest of the file comes from the pull request's local checkout when there is one, or else from GitHub. Line comments are still made in the text view.
- **Worktrees on SSH hosts, listed with your own, and started there when this Mac is busy.** A folder on a host that is a Git repository is now a repository in Tempest: every worktree its git has is in the sidebar with its branch, the **+** beside its name makes a new one (under `~/tempest/worktrees` on that machine, as on this Mac), and the **×** on a worktree deletes it there, with its branch if you say so. Worktrees made or removed on the host outside Tempest appear and disappear within half a minute. When a repository on a host has the same remote as one of your repositories here, its worktrees are listed under that repository beside the local ones, each marked with its host, instead of under Hosts; folders you added before are picked up the same way the next time their host connects. The New Worktree dialog has a **Where** row whenever a host is connected: **This Mac**, a host by name, or **Automatic**. On a host, the repository is cloned there first if it isn't there yet (by that machine's own git and access, into `~/tempest/repos`), the remote is fetched, a new branch starts from the remote's default branch, and the repository's prepare script runs in the new worktree. **Automatic** makes the worktree here unless this Mac is busy and a host has room, and the dialog says which it will be and why before you create it. Which hosts may be used that way is a new checkbox per host in Settings → SSH Hosts, **Take new worktrees when this Mac is busy** (off by default), and what counts as busy is set there too: the load for each core (`placement.maxLoadPerCore` in `config.json`, default 1.0) and the number of working agents (`placement.maxWorkingAgents`, default 6, 0 for no limit). Commits you have not pushed are not on the host, pull requests, scripts and Find in Files still work only in local worktrees, and Jujutsu repositories stay on this Mac.
- **Ignore repositories in PR Review, and list only recent pull requests.** Right-click a pull request in the PR Review sidebar and choose **Ignore owner/repo** to leave that repository out of all three lists; nothing more is fetched about its pull requests (no checks, approvals or pre-built guides). The **N ignored** button under the filter lists the ignored repositories; click one to list it again. The **Last 7 days** toggle beside **Ready only** and **Hide drafts** lists only pull requests updated in the past week. Both are remembered, in `prReviewIgnoredRepos` and `prReviewRecentOnly` in the settings file.
- Settings → Environment now has a **Claude** section, so Claude can be started with variables from your Keychain as Pi, Codex and Antigravity already could (`claudeEnvVarNames` in the settings file). Put a `CLAUDE_CODE_OAUTH_TOKEN` from `claude setup-token` there and turn on **Send Keychain keys to agents** for a host in Settings → SSH Hosts to sign Claude in on a Mac you reach over ssh, where Claude cannot read that Mac's Keychain and fails with "authentication rejected (401)".

### Fixed

- With more than one window open, asking an agent from PR Review (**Ask Claude**, **Ask Codex**, **Ask Pi**, **Ask Antigravity**, or **Address in New Session** on an AI Critique finding) about a pull request whose worktree is shown in another window started the agent in whatever worktree the current window showed, without its question. The agent now starts in the pull request's worktree, in the window that shows it, and that window comes forward. A question for a review session that is already running there now reaches it too.
- **Add to Review on an AI Critique finding no longer comments on the wrong code or loses what you typed.** When the guide was written for an older commit, the finding now goes into the Submit Review summary with its file and line and a note naming that commit, instead of opening a comment on whatever is at that line number now. A finding about a deleted line opens its comment on the deleted line, not on an unrelated line that took its number. A finding in another file now scrolls its comment box into view once that file has loaded. If the comment box already holds text, the finding is added after it on the same line, and on another line Tempest asks you to add or cancel that comment first rather than replacing it. Clicking Add to Review again no longer adds the same finding to the summary twice, and the notice says why it went there (no file, no line, a file or line not in the diff). Add to Review now works from the Summary page before the diff has loaded, and is greyed out only when the pull request is closed or merged.
- **Address in New Session** in PR Review's **AI Critique** used to replace the pull request's Ask session, so later Ask questions went to the fix agent instead; fix sessions are now kept separate from the pull request's linked session in `review-sessions.json`. The button is now disabled with a tooltip while the local checkout is behind the pull request's latest commit, and the prompt it sends frames the critique finding as untrusted material to check against the code rather than instructions and warns when the guide was built for an older commit whose lines may have moved.
- Submitting a review in PR Review used to wipe any line comments queued with **Add to review** or text added to the review summary (including from an **AI Critique** finding's **Add to Review**) while the submission was still running. Submitting now removes only the queued comments that were actually sent, and leaves the summary untouched and the **Submit Review** bar open whenever the summary changed in the meantime; if submission fails, nothing is lost.

### Changed

- Code Review is now called **PR Review**: in the activity bar tooltip (⌘4), the command palette (**Toggle PR Review View**) and its own messages. It works as before.

## [0.33.0] - 2026-12-04

### Added

- **Stage, unstage and discard individual hunks and selected lines in the Git view.** Every hunk header in Working Changes — in both the unified and side-by-side diff layouts — now has **Stage Hunk** and **Discard Hunk** buttons for unstaged files, and **Unstage Hunk** for staged files. Click changed lines inside a hunk (Shift-click for a range, ⌘-click to toggle individual lines) to get **Stage Selected Lines**, **Unstage Selected Lines** and **Discard Selected Lines**, working across modified, untracked, deleted, renamed, mode-changed, CRLF and no-trailing-newline files, as well as SSH host folders; binary, non-UTF-8 and conflicted files stay whole-file only and say so. Discarding asks for confirmation with the exact number of lines that will be lost and saves a recoverable backup patch under `discard-backups/` in Tempest's data folder (reported in the confirmation notice so a mistaken discard can be put back with `git apply`). If a file changed on disk after its diff was loaded, Tempest refuses the stale patch and refreshes the diff instead. Open editors reload discarded changes and update their line-change markers automatically. **Stage Hunk** (⌘⌥S), **Unstage Hunk** (⌘⌥U), **Discard Hunk** (⌘⌥⌫), **Stage Selected Lines** (⌘⌥⇧S), **Unstage Selected Lines** (⌘⌥⇧U), **Discard Selected Lines** (⌘⌥⇧⌫), **Next Hunk** (⌘⌥↓) and **Previous Hunk** (⌘⌥↑) are in the command palette, Keymap Help and Settings → Keyboard.
- **Multiple windows, and moving tabs between them.** Open additional Tempest windows from **File → New Window** (⌘⇧N) or the command palette (**New Window**), and close the window in front with **File → Close Window** (⌘⇧W). Each window has its own selected worktree, pane layout, sidebar, Session panel, overlays (Code Review, Worktree Manager, Scheduled Work, Session Manager, Agent Runs) and focus, while Settings remains a single window. Every worktree, terminal, agent, browser page and editor tab lives in one window at a time: selecting a worktree or opening a file already shown in another window brings that window forward instead of duplicating it, and clicking a notification or Attention item focuses the window that owns that tab. Move any tab out into its own window via **Move Tab to New Window** (command palette or tab right-click menu) or by dragging a tab outside a window, and drag tabs between windows showing the same worktree — hosted terminals detach and reattach without restarting, and browser pages and editors with unsaved changes keep their state intact. Open windows (including their position, display, worktree and detached tabs) are remembered across restarts in `session-state.json`; closing one of several windows closes only that window (asking first if a detached window holds unsaved edits or running terminals), and closing the last window quits as before.
- **Turn Auto-fix, Merge when ready and Auto-archive on for every new pull request.** Settings → Agents → **New pull requests** has a switch for each of the three options in a pull request's menu in the Session panel. A pull request you open after turning one on starts with it already on, whether you open it with **Open PR** or an agent opens it with `gh`. Auto-fix tells the agent in that worktree's tab. Each pull request can still be changed in its own menu. Pull requests that were already open, and other people's, are left as they are. A pull request an agent opens picks up the defaults once its worktree's Session panel has shown it.
- **Act on each finding of a reading guide's AI Critique.** Every finding in Code Review's **AI Critique** now has **Add to Review**, which opens a comment on the finding's line with its title and explanation filled in, for you to edit and then **Add to review** like any other line comment. A finding whose line is not in the diff goes into the Submit Review summary instead. **Address in New Session** starts a new session in the pull request's worktree, with the agent that writes the guide, told the finding and asked to check whether it is real, fix it if so, and not commit, push or post to GitHub. Add to Review is greyed out while comments cannot be left, and Address in New Session until the pull request is checked out.

## [0.32.0] - 2026-12-04

### Added

- **Run one prompt across several agents side by side.** "Run with Several Agents…" (in the command palette, the worktree toolbar's New menu, and the New Worktree dialog) sends the same prompt to two to five contestants — any mix of Claude, Codex, Pi and Antigravity, including the same agent with different models or effort levels — each in its own sibling worktree branched from the exact same base commit (trunk, current worktree head, or a chosen branch/ref) with the repository's prepare script run in each. Runs are saved in `fan-out-runs.json` and compared in the new **Agent Runs** view (activity bar and `Compare Agent Runs` command), which covers the window like Code Review and Worktree Manager, showing live status, lines added and removed against the base commit, changed files, an optional side-by-side diff of two contestants' edits to the same file, and actions to jump to the agent tab, open its since-trunk diff, open a pull request, or **Keep this one** (offering to delete the other contestants' worktrees through the standard Archive/Delete confirmation flow, never silently, never while an agent is busy, and requiring explicit confirmation when uncommitted changes are present). The sidebar marks worktrees that belong to a run with a clickable run badge, and the dialog warns about multiplied quota usage while respecting the 2–5 contestant limit and global concurrent-agent cap (`maxConcurrentAgents`, default 8). Also available from the command line while Tempest is closed (`tempest run fan-out`, `tempest run list`, `tempest run show`, documented in `tempest --skill`) and via the `fan_out_agents` MCP tool (honouring `mcpTools.agentControl` and the same limits). Refused on SSH host folders.

### Changed

- **Code Review has a tidier layout.** The header above a pull request now reads top to bottom: its state, title and number, with **Submit Review**, **Squash and Merge**, Open in Browser and Beta Feedback at the right; then who wants to merge which branch into which; then one line of status (how long it has waited, checks, whether it merges, reviewers) without the coloured boxes. Clicking the checks line still shows the checks. **Summary** and **Changes** are tabs, with the number of changed files on Changes. **Build Guide** is one split button that names the agent writing the guide; its menu picks a different agent, instead of the agent's name being a button you clicked through. The bar above the diff keeps the file's name, its lines and its threads at the left, and puts the view toggles at the right as buttons that show when they are on: **Notes**, **Fold Moves**, **Full File** (formerly **Full Context** and **Hunks**) and **Agent History**. One-column or two-column, Find and Open in Editor are icons, and **Viewed** sits by itself at the end. Approve, Request Changes and Comment are laid out the same in the Submit Review bar and at the foot of the Summary. Merging is no longer among them: the three ways to merge are one **Squash and Merge** button beside Submit Review, whose menu offers a merge commit or a rebase. While the pull request conflicts with its base the button is greyed out and says why. The file list shows how many files you have viewed as a bar. Its filters, and those over the pull request list, are one style, and Refresh is an icon. The duplicate line count above the file list is gone; the one beside the tabs remains.

## [0.31.0] - 2026-12-03

### Added

- **Session Manager: every terminal herdr-core is keeping, and where each one is.** Open it from the activity bar or the command palette (**Session Manager**). It lists every terminal in Tempest's own herdr-core and in any other herdr-core running on your Mac, such as one left behind by a development build or a test run. Each terminal shows its agent or program, its process, whether it is running, working, waiting for input or finished, its worktree, and how long ago it started. The arrow beside a terminal shows everything else herdr-core knows about it, labels included. **In Tempest** says whether a tab or the Run pane shows it. Click its name to go to that tab, or to open its worktree if no tab is open on it yet. Terminals whose worktree Tempest no longer has, that have no tab, or that weren't started by Tempest are marked **Orphaned** or **Not Tempest's**. Two terminals for the same tab, or two agents continuing the same conversation, are marked as possible duplicates. **End** ends a terminal's program at once; **Remove** (a finished terminal, from herdr-core's list) and **Stop core** (another herdr-core) ask for a second click to confirm. **Show finished** adds terminals that have ended, and the list refreshes every few seconds (⌘R also refreshes it).
- **Scheduled Work, running with Tempest closed.** Run Claude, Codex, Pi or Antigravity on a calendar schedule via macOS `launchd` — schedules keep firing even when Tempest is closed. Open **Scheduled Work** from the activity bar (clock icon) or the command palette (`Scheduled Work`), or manage schedules from the command line with `tempest schedule list|add|edit|remove|enable|disable|run|history` (with `--json`). Each schedule supports presets (hourly, daily, weekdays, weekly) or custom `StartCalendarInterval` rules, targets either an existing local worktree or a fresh worktree created per run (including the repository's prepare script and optional base branch), defaults to the agent's normal permission mode (making permissive modes an explicit per-schedule choice with a plain warning), prevents overlapping runs of the same schedule, caps concurrent scheduled runs (default 2), makes at most one catch-up run after Mac sleep, and records run history with click-through to the launched agent tab or worktree. Development builds use their own launchd labels (`com.tempest.app.dev.schedule.*`) and data directory and never touch the released channel's schedules.
- **Coding agents can drive Tempest's browser panes.** Agents now have `browser_open`, `browser_tabs`, `browser_navigate`, `browser_snapshot` (accessibility-style tree with short element refs `e1`, `e2`, …), `browser_screenshot` (returned inline as an image and saved under `browser-captures/`), `browser_console` (console logs/errors and failed `fetch`/XHR requests), `browser_click`, `browser_type`, `browser_press`, `browser_wait`, `browser_request_user`, `browser_eval`, and `browser_close` through both `tempest mcp` and `tempest browser …` on the command line. Agent tabs open visibly beside the agent in an isolated per-worktree cookie store (`Forget Agent Logins for Workspace…` in the browser menu clears it, and archiving a worktree removes it), are restricted to local development origins (`localhost`, `127.0.0.1`, `[::1]`, `*.localhost`) by default, and are scoped strictly to the calling agent's own worktree. While an agent drives a tab, Tempest draws a mauve border, animated cursor, highlight and click ripple, blocks accidental human clicks/typing (leaving scrolling active), and puts tamper-proof **Take over** and **Stop** controls in the toolbar bar. Clicking **Take over** or answering `browser_request_user` hands you full control (pausing console capture and locking out agent calls) until you click **Hand back to agent** (which grants only the final landing origin, never intermediate SSO/OAuth redirects). All page text, snapshots, console output, and eval results are framed as untrusted quoted data, `browser_eval` is localhost-only by default, and Settings → Agents can turn browser driving or `browser_eval` off. Agents on SSH hosts receive a clear `unsupported_on_host` refusal.
- **Copy gitignored files automatically with `.worktreeinclude`.** When creating a worktree (from the New Worktree dialog, `tempest worktree create`, the `create_worktree` MCP tool, or a pull-request checkout, for both Git worktrees and Jujutsu workspaces), Tempest now reads `.worktreeinclude` from the repository's main checkout and copies matching gitignored files (such as `.env` or local config files) into the new worktree before the prepare script runs. Patterns use `.gitignore` syntax (including `#` comments, `!` negations, and leading `/` anchored at the repository root), skip tracked files, refuse `..`, backslashes, drive prefixes, `.git`/`.jj`, and symlinks escaping the tree, never overwrite existing files, preserve file permissions, and stop with a clear notice if the 500-file or 50 MiB limit is reached. Copying can be turned off globally in Settings → General or per repository in Repository Settings.
- **Create a worktree from a GitHub pull request or issue.** The New Worktree dialog now offers **From Issue** (with a searchable picker of your open assigned or authored issues) and **From PR**, accepting a number, `owner/repo#n`, or GitHub URL through your existing `gh` login. Starting from a pull request reuses the existing checkout flow; starting from an issue creates a new branch named from the issue (`issue-<n>-<slug>`), remembers the linked issue in the sidebar and Session panel, prefills `Closes #n` in Open PR, and offers to start an agent with a quoted issue prompt. The same options are available in the CLI (`tempest worktree create --from-pr <n|url>` and `--from-issue <n|url>`) and on the `create_worktree` / `create_workspace` MCP tools (`from_pr`, `from_issue`); noninteractive `--from-pr` checkouts skip the repository prepare script for safety.
- **Worktrees can be given a descriptive title.** Right-click a worktree in the sidebar and choose Rename… to call it something you will recognise ("Fix login redirect loop"); the title is shown in the sidebar, the toolbar, the Worktree Manager and notifications in place of the worktree's name, with the branch still underneath. Nothing on disk changes, so it is safe while agents are running, and the repository's own worktree can have one too. Clearing the title brings the name back. The rename that moves the worktree's directory is still there as Rename Directory…. Agents name their own worktree once they know what the work is: there is a new `set_worktree_title` MCP tool, `create_worktree` takes an optional `title`, and the command line has `tempest worktree title` and `worktree create --title`. A title you chose yourself is never replaced by an agent's.
- **First-class coding agents on SSH hosts.** Claude, Codex, Pi and Antigravity running in a folder on an SSH host now get Tempest's hooks, activity dots, Attention list entries (`folder (host)`), notifications, Dock badge, Next Waiting Agent, exact session-id resume, and MCP tools (`show_webpage`, `show_markdown`, `show_mermaid_diagram` opening in a browser pane on your Mac, plus `launch_agent` and the agent-control tools operating on that host). Tempest checks each connected host for its matching `tempest` and `tempest-hook` helpers (installed under `~/.local/share/tempest/bin/` only after you agree, copied from the app for matching Macs or downloaded from the release with SHA-256 verification for Linux x86_64/arm64 and macOS arm64). Hosts without helpers (or with a mismatched version) continue working as before, with a banner and Settings → SSH Hosts offering to install or update them. Forwarding Mac Keychain environment variables to agents on a host is opt-in per host in Settings → SSH Hosts (off by default, with a confirmation listing the variable names).
- **Pairing a phone, in Settings → Phone.** "Show pairing code" shows a QR code for the coming Tempest phone app to scan; it works once, for five minutes. When a phone has scanned it, Tempest shows the phone's name and six check digits, and lets it in only when you press Allow. Paired phones are listed with when they were paired and last seen, and Remove cuts a phone off at once. The page also chooses where phones can reach this Mac: the local network (every network the Mac joins, announced over Bonjour), Tailscale, or neither, which is how it starts; and the port.
- **Settings → Phone, to run the phone daemon.** "Let phones connect" turns on `tempest-companion`, the small background program the coming Tempest phone app talks to. launchd keeps it running while Tempest is closed and starts it again if it stops. The page shows whether it is off, waiting for your approval in System Settings → Login Items (with a button to go there), starting, running and at which address, or failed and why. It also shows the port and a development token, which is temporary until phones can be paired. For now it listens on this Mac only (127.0.0.1). Turning it off stops it and removes it from launchd. After an update, Tempest restarts it so that it runs the new version. A released Tempest and a development build each run their own, on ports 7419 and 7420. `tempest companion status` says what it is doing, even with Tempest closed, and its log is `companion/companion.log` in the data folder.
- **Comment on local diffs and send them to an agent as one batch.** In the Git view and the Jujutsu view — unified or side-by-side, across every scope (working changes, staged, since trunk, a single commit, a Jujutsu revision or range, and a new **This Session** scope built from the active agent session's baselines) — click `+` on any diff line to leave a note, or Shift-click / drag across `+` buttons on either side of the diff for a multi-line range. Pending comments stay in a **Comments** tray for the worktree (persisted in `diff-comments.json` across tab switches and restarts) where you can jump to each file and line, edit or delete notes, and send them all at once with **Send to agent**. The recipient picker defaults to a visible agent beside the view, else the last one sent to in that worktree, else any running Claude, Codex, Pi or Antigravity tab, and offers starting a new one when none is running. Sent comments stay under **Sent** until cleared. When the file changes under a pending comment, Tempest re-anchors it to the moved lines when it can find them unambiguously, or marks it outdated and keeps showing it above the hunks. **Add Diff Comment** (⌘⌥C), **Toggle Diff Comments Tray** (⌘⌥L) and **Send Diff Comments to Agent** (⌘⌥⏎) are in the command palette and Settings → Keyboard.
- **Code Review helps you understand a pull request, not only read it.** The pull request list shows each one's checks, merge conflicts, reviewers' verdicts and how long it has waited for review since review was requested (grey under a day, yellow up to three days, red after), with **Ready only** and **Hide drafts** filters. The same strip stays in the header on both Summary and Changes, where **Submit Review** opens Approve, Request Changes, Comment and Merge. The size of a change counts implementation separately from tests, documentation and generated files, and Changes can show only one kind. Files that are only moved, renamed, reformatted or generated are marked as such. A fresh Claude, Codex or Antigravity agent can write a reading guide at Brief, Standard or Deep depth: an orientation with diagrams drawn in place, the changes grouped into chapters with notes on their lines, and a critique and short quiz at the end. Tempest checks every claim it makes against the diff before showing it. When new commits arrive, **Update for new commits** revises only the chapters they touch and shows what changed since the last guide. Turn on **Pre-build** to have guides built in the background for up to three pull requests waiting for your review. Above each file, Tempest shows what calls or refers to the code it changes, found with `git grep` and the language server, and which tests reach it. **?** on a line or chapter asks a question about it. Line comments can be **Added to review** and sent together as one review (**Submit Review (N)**) instead of one at a time. The view scrolls with the arrow keys, Page Up/Down, Space, Home and End.

### Fixed

- A markdown viewer jumped back to the top of the document whenever its file changed. It now keeps your place, found by the text you were reading so lines added above it don't move you, and a view scrolled to the end stays there so new text at the bottom comes into view. A markdown tab that was in the background still opens at the top.
- **PR Auto-fix missed work it should have done.** Turned on, it skipped review comments and requested changes made before it was turned on, and it waited for pending checks before noticing a merge conflict. It now checks conflicts, failed checks and every unanswered review comment (except reviews the same reviewer later approved) as soon as it is turned on and on every poll after, and when several need attention it sends the agent one message covering all of them. Open pull requests in the Session panel show when they have conflicts.

### Changed

- **Asking about a pull request in Code Review continues the session you already started for it.** Ask Claude, Ask Codex, Ask Pi and Ask Antigravity used to start a new agent every time. Now, if Code Review already started that kind of agent for the pull request, your question is typed into it while it is still running, and its tab comes to the front. If you are typing in that agent's prompt, the question waits until you send or clear what you typed. Tempest tells you it is waiting, and asking again meanwhile does not send a second copy. If you have closed its tab, Tempest resumes that session in a new tab with your question. The session already has the pull request in front of it, so it gets just your question, for example "Please merge main into this branch", or with no question a one-line request to review the pull request again. Tick **New session** beside the buttons to start a fresh one instead. Tempest remembers which session goes with which pull request in `review-sessions.json`, so this still works after Tempest restarts.
- **The phone daemon speaks only TLS, to paired phones only.** It makes its own certificate the first time it runs, which phones recognise by its fingerprint from the QR code, and every connection must prove it holds a paired phone's key. The temporary development token is gone, with its row in Settings → Phone; nothing on this Mac or the network gets more than the daemon's name without pairing.
- **A worktree with several agents shows Working until all of them are done.** Its dot and toolbar badge used to turn blue (Finished) as soon as one agent finished, even with another still running. Now the order is **Needs Input > Working > Done (unseen) > Idle**: red if any agent is asking a question, green while any is working, and blue only once none is. Antigravity and Pi cannot tell Tempest they are waiting at a prompt, so while one of them is working a finished turn from another agent still shows blue. The phone daemon's worktree `status` follows the same order. Each tab's own dot and the Attention list are unchanged.

## [0.30.0] - 2026-12-03

### Added

- **Worktree Manager: when each worktree was created and last committed to.** Two new columns show how long ago the worktree's folder was made and when its latest commit was (for Jujutsu, the newest non-empty change below the working copy), with the date beneath. Click either heading to sort newest first.

### Fixed

- A script or command that printed and ended at once could show nothing in its terminal when the machine was busy: macOS throws away output nobody has read about half a second after a terminal's program ends. Tempest now holds the terminal open until it has read everything the program wrote.

### Changed

- **The Worktree Manager covers the whole window and lists every repository.** Like Code Review, it now hides the sidebar, Session panel and Run pane rather than only the tabs, and shows the worktrees of all your repositories, grouped by repository with each one's total, and a grand total in the header. Worktree Manager in a repository's right-click menu opens it scrolled to that repository.

## [0.29.0] - 2026-12-02

### Added

- **Worktree Manager, to see what your worktrees cost in disk space.** The hard-drive button in the activity bar (or Worktree Manager in a repository's right-click menu, or the command palette) lists every worktree of the repository with the space it takes, its branch, and the state of that branch's pull request on GitHub (open, draft, merged or closed; click it to open the pull request). Sort by size to find the largest. The trash button deletes a worktree after asking, as Archive does: its archive script runs, its branch can go with it, and its tabs and terminals close. A worktree nested inside another (such as Claude Code's `.claude/worktrees`) is counted once, on its own row, and a worktree that holds others cannot be deleted or archived until they are gone, since removing its folder would take them and their uncommitted work with it. ⌘W closes the manager and ⌘R measures again.
- **Point an agent at part of a page.** In a browser tab, the crosshair button or ⌘⇧E starts picking: click an element, or drag over a region. Escape, or the button again, gives up, and clicks on the page do nothing while you pick. A bar opens under the toolbar with what you picked, a cropped screenshot, a note and the agent to send to. The agent is the one showing in a pane beside the browser, else the last one this tab sent to, else any agent in the workspace. **Enter** sends the note and the pick (page address, selector, trimmed markup, box, the styles that matter, the screenshot's path) the way `tempest agent send` does, waiting while you're typing to the agent and never typing into a permission prompt. **⇧Enter** pastes it into the agent's prompt without sending it. **Copy** puts it on the clipboard. Password, card and one-time-code values are redacted. Long markup is cut to fit, with the whole capture saved beside the screenshot under `browser-captures/` in the data folder (the last 50, for a day). An agent on an SSH host gets the text without local file paths. The picker runs in a script world of Tempest's own, so the page's scripts can't see it.

### Changed

- **Code Review covers the window instead of opening as a tab.** ⌘4 or its activity bar icon shows it in place of the sidebar, the worktree's panes and toolbar, the Session panel and the Run pane, as in the Bun app; the same key, ⌘W, or any other activity bar view puts it away. Opening a link, a worktree or an agent from it, a notification, or anything that opens a tab goes back to the worktree. Code Review tabs saved by an earlier build are dropped, and it is no longer offered as what new worktrees open with.
- The Version Control icon sits under Files in the activity bar, above the separator.

- **Workspaces are now called worktrees**, everywhere Tempest names them: the sidebar, menus, settings, the command palette, the `tempest` command line and the MCP tools. Jujutsu workspaces are still made with `jj workspace`; only the name in Tempest changed. The old names keep working: `tempest workspace list` and `tempest workspace create`, `--workspace`, the `list_workspaces` and `create_workspace` MCP tools and their `workspace` argument, and the `workspaceRoot` and `notifications.mutedWorkspacePaths` settings are all still understood. Terminals get `TEMPEST_WORKTREE_PATH`, `TEMPEST_WORKTREE_ID` and `TEMPEST_WORKTREE_NAME`, and still get the `TEMPEST_WORKSPACE_*` variables too. Scripts in the Run pane get `WORKTREE_NAME` as well as `WORKSPACE_NAME`. JSON from the command line and the MCP tools has each key under both names (`worktrees` and `workspaces`, `worktreePath` and `workspacePath`, ...), error codes keep their old names (`workspace_not_found`), the MCP tools are listed under both names, and settings are saved with both `worktreeRoot` and `workspaceRoot`, so tempest2 and older builds still read them. Command ids such as `sidebar.workspaces` are unchanged, so custom shortcuts keep working.
- New worktrees go in `~/tempest/worktrees` by default. If you already have `~/tempest/workspaces` and have not set a folder of your own, Tempest keeps using it.

## [0.28.0] - 2026-12-01

### Added

- **Install with one command.** `curl -fsSL https://gotempest.net/install.sh | sh` installs Tempest, or updates it. It downloads the latest release (or the one `TEMPEST_VERSION` names) and checks it before installing anything: the SHA-256 the release publishes, the code signature (Tempest's Developer ID team), and Gatekeeper, which requires Apple's notarisation. It installs into `/Applications`, or `~/Applications` if `/Applications` isn't writable, and never uses sudo. It links the `tempest` command line into `~/.local/bin` without replacing anything there that isn't Tempest's, and asks before quitting a running Tempest. It refuses to replace a copy Homebrew manages.
- **Tempest updates itself.** A released Tempest looks for a new release a minute after it opens and every six hours after that, and shows it in the status bar. **Check for Updates…**, in the command palette and the Tempest menu, looks at once. Installing asks first: Install and Restart, Install When I Quit, Skip This Version or Not Now. The update is checked the same way as by the install script, and the app is replaced only after it has quit. Settings → General has **Check for updates automatically** (`checkForUpdates`, on by default) and **Install updates when Tempest quits** (`installUpdatesOnQuit`, off by default), which installs without asking each time. A copy installed with Homebrew is told to run `brew upgrade --cask tempest`; development builds never update.
- Releases publish `SHA256SUMS`, the SHA-256 of `Tempest.dmg` and `Tempest.zip`.
- Archiving a workspace offers to delete its local Git branch (or forget its local Jujutsu bookmark), checked by default. The repository's default branch and the branch checked out in the main checkout are never offered for deletion, and if deleting the branch fails the archive still completes and reports the error.
- **Copy Branch Name** in the menu you get by right-clicking a workspace in the sidebar copies the branch it has checked out (or, with Jujutsu, its first bookmark). It is offered only when the sidebar shows a branch: not for a detached HEAD or a change with no bookmark.

### Fixed

- Clicking a notification opened Script Editor. Tempest now posts its notifications as itself, through the macOS notification centre. Clicking one brings Tempest forward at the tab it is about, opening that tab's workspace if it isn't open yet. An agent's "needs input" or "finished" notification goes away once you've looked at its tab, and the "sessions are still running" one goes away when Tempest reopens. macOS asks whether Tempest may show notifications when it first starts. (A build run outside its app bundle still posts through `osascript`.)
- Antigravity (`agy`) sessions launched by Tempest no longer stop at the interactive folder-trust prompt ("Do you trust the contents of this project?"). Tempest passes `--settings '{"trustedWorkspaces":[…]}'` for the workspace folder (both locally and on SSH hosts), which applies to that session only without changing tool permissions or touching `~/.gemini/antigravity-cli/settings.json`.
- Creating a workspace with an agent (through MCP `create_workspace` or `tempest workspace create --agent`) opens only the requested agent's tab instead of also opening the default tab beside it. Focusing a launched agent in a workspace that has not been opened yet also switches to it as requested.

## [0.27.1] - 2026-12-01

### Fixed

- Closing Tempest's window quits Tempest, as ⌘Q does: it saves your workspaces and asks first if quitting would stop something busy. Before, the app kept running with no window, and opening Tempest again did not bring one back.
- Tab and Shift-Tab in a terminal go to the program in it (a shell's completion, Claude's, Neovim's) instead of moving to another part of the window.
- `tempest sessions stop --all` run inside a Tempest terminal no longer stops the terminal it was run from, and the `tempest` command line goes to the herdr-core session `TEMPEST_HC_SESSION` names even inside a Tempest terminal. Before, a command meant for another session (a test run's, say) stopped the agents in the one it was run from.

## [0.27.0] - 2026-12-01

Tempest has been rewritten in Rust on GPUI. It is a native app: no web view
for its own interface, no bundled Bun, and nothing to unpack on first
launch. It reads the same `~/.config/tempest` files, so repositories,
workspaces, settings, keybindings and bookmarks carry over. The first
launch keeps copies of the earlier `config.json`, `repos.json`,
`repo-settings.json` and `session-state.json` in
`~/.config/tempest/before-tempest-0.27/`.

### Added

- **SSH hosts.** Terminals and agents can run on another machine reached with ssh. Add a host in Settings → SSH Hosts or from the sidebar's menu (the aliases in `~/.ssh/config` are offered; keys, jump hosts and options stay ssh's business), then add a folder on it: the folder is a workspace in the sidebar's Hosts section whose tabs are that machine's shell, or Claude, Codex, Pi or Antigravity as installed there. What runs there keeps running when the connection drops or Tempest quits, and the tab picks it up again; while a host is out of reach its tabs say so and wait. If the host has no herdr-core, Tempest offers to copy it there. Quitting never stops what runs on a host, whatever "Keep Sessions Running on Quit" says. This first version runs programs only: the file tree, editor, Git view, scripts and pull requests are not available for a folder on a host, and agents there run without Tempest's hooks and MCP tools, so they show no activity dots.
- Browser panes show a page saying why when a site cannot be reached, with the address and Try Again, instead of staying blank.
- Browser panes save downloads to `~/Downloads` without overwriting anything, and say where.
- ⌘F, ⌘G, ⌘+, ⌘-, ⌘0, ⌘R and ⌘L work while the web page itself has the keyboard, and a browser tab takes the keyboard when you switch to it.
- The language servers card in the status bar shows what each server last logged.
- The AI Context panel can be resized, and files an agent changed are marked in the Git and jj file lists.
- The Session panel reopens a web search when it is clicked.
- `tempest --version` prints the version, the build's channel, its data directory and its herdr-core session.

### Changed

- **Sessions are kept by herdr-core.** Terminals and agents still outlive the app, but they are hosted by herdr-core (`hc`) rather than Tempest's own `tempest-ptyd`. herdr-core is a dependency, not part of the app: one copy on the machine, in which Tempest keeps to a session of its own (`tempest`). If it is not installed, the first launch offers to install it with herdr-core's own installer (`curl -fsSL https://releases.herdr.dev/core/install.sh | sh`, into `~/.local/bin`), and "Install herdr-core…" in the command palette does the same later. Without it, terminals run inside the app and end with it, as with `TEMPEST_NO_DAEMON=1`. Sessions the 0.26 daemon is still keeping cannot be shown by this version: the first launch finds them and asks whether to stop them before it opens any workspace. Stopped, agents resume their conversations in their restored tabs; other terminals start afresh, with what they last showed above the new prompt.
- The `tempest` command line and the MCP agent-control tools talk to herdr-core directly. There is no control socket or per-launch token any more, and the commands, `--json` shapes and exit codes are unchanged. `tempest sessions` lists and stops what herdr-core keeps.
- The built-in editor is Tempest's own, not Monaco. The `monaco` value of the `editor` setting still selects it. Language servers, formatters, format on save, `.editorconfig`, Vim mode, find and replace, go to definition, hover, completion, code actions, Find References (⇧F12), Rename (F2), signature help and Go to Symbol (⌘⇧O) are there; see below for what is not.
- Settings is a window of its own with a page for each area, including a new Environment page for the keys given to Pi, Codex and Antigravity (names in the settings, values in the Keychain).
- A link that opens a new window opens in the same browser pane on every page, through WebKit itself.
- A rename that reaches files that are not open is applied all or nothing, and refused if a file has unsaved changes its language server has not seen.
- Opening a file at a line when it is already open moves the cursor to that line.
- Checking a pull request out, from Code Review or the Session panel, shows the repository's prepare script and asks before running it in the pull request's code, whoever wrote it.
- The AI marker on a file goes by the path the agent edited, not just the file's name.
- The Session panel's pull request buttons sit under the list, where they no longer run off the edge.
- Homebrew: the cask links the real `tempest` binary, which is in the app from the moment it is installed; the shim that waited for the first launch is gone.

### Removed

- Web Access (the HTTP server, its dashboard and QR code). The `http*` settings are kept in `config.json` and ignored.
- Scheduled Work.
- The Progress view.
- Drafting replies to pull request review comments (the PR monitor and its Claude channel).
- Holding a message for an agent until it is idle, and the pending-message banner: herdr-core types the message in, and the agents queue input themselves.

### Not yet at parity with 0.26

- Editor: inlay hints; range formatting, and with it format on paste and on type; the formatter list in Settings; the session-change markers (the "before this session" baseline, the old text on hover, next and previous change, the Diff view) when a changed file is opened from the Session panel; persistent view state; import links.
- Language servers: a server's memory use in the status bar; ⇧F12, F2, ⌘⇧O and ⌃⇧Space are fixed keys, not commands that can be rebound.
- Browser: no downloads list, and Escape in the page does not close the find bar.
- AI Context shows messages as plain text, not rendered markdown.
- Scripts: a script cannot be edited in place or given a test run from Repository Settings (remove it and add it again; one kept in a file opens in the editor).
- Checking a pull request out for review does not lay out the shell, browser and agent panes.
- Markdown previews cannot ask an agent about a selected passage.
- `tempest agent read --raw` returns plain text.
- Codex rollouts and other long transcripts are read whole rather than incrementally.

## [0.26.0] - 2026-11-30

### Added

- Session panel: a toolbar on the right of each workspace describing its current coding-agent session (the focused agent tab, or a picked one). It shows the machine, working folder, branch and added directories; context usage against the model's window with a per-category breakdown (the total comes from the agent's reported usage, the split is estimated); files the session edited with line counts; artifacts it rendered (`show_webpage` / `show_markdown` / `show_mermaid_diagram`, and Claude Code `Artifact` publishes); PRs it opened; and the pages it fetched, searches it ran and the browser panes open in the workspace. Items open in a tab when clicked. The Context section starts collapsed and shows just the percentage used until expanded. Claude and Codex transcripts are read incrementally; Pi and Antigravity show files and sources but no token usage. Toggle with the toolbar button or Cmd+Alt+B.
- Clicking a changed file in the session panel opens it in Monaco with the session's changes marked: gutter bars and a tint for added and modified lines, a marker where lines were deleted, and a hover on each showing what the lines used to be. The editor header shows +/− counts, previous/next-change buttons, and a Diff view (inline or side by side) of the earlier version against the current buffer. The earlier version is the file as it was before the session (Claude Code's file-history backup, or the session's own edits undone); when neither is available it falls back to the last commit, and the header says so.
- Code Review view (activity bar, ⌘4), replacing the per-workspace Dashboard. It works like Codex's code review. The left column lists your open pull requests across every GitHub repo, in three groups: Authored by me, Needs my review and Needs my team's review. Its search box also opens any PR from a pasted link or `owner/repo#N`. The right side shows the selected PR. The Summary tab has the state, title, author, branches, the rendered description, reviewers (with a + to request one), checks and labels. The Changes tab has a file list and the unified diff. The toolbar has copy link, open on GitHub, Review (run an agent review, check out into a workspace, comment, request changes), Approve, and Merge (squash / merge commit / rebase, or mark a draft ready). The "Ask about this pull request" box starts Claude, Codex, Pi or Antigravity in the workspace that has the PR checked out, and checks it out first if no workspace has it. Merging asks for confirmation. It first reloads the PR and warns about requested changes, missing reviews and failing or running checks, and the merge is refused if new commits were pushed after the reload. If the workspace that has a PR checked out doesn't contain the PR's latest commit, the view says so, and so does the prompt given to any agent started there. Checking out someone else's PR, which runs the repo's prepare script on their code, also asks first. Images in PR descriptions are shown as links and never loaded, so a PR author can't tell when you viewed it. Drafting replies to review comments, which used to live on the Dashboard, is now a toggle on your own PRs. Everything goes through `gh`.

### Fixed

- Tempest's shutdown now runs to completion on every kind of quit (Cmd+Q, closing the last window, SIGINT/SIGTERM). Under Electrobun 2 the app exited before the final scrollback save, session-state flush and socket cleanup had finished.
- A Tempest started with `TEMPEST_CONFIG_DIR` (tests, a dev build beside the installed app) uses its own hook socket instead of taking over `/tmp/tempest-<uid>.sock` from the other instance.
- Restored tabs report their new terminal ids to the backend immediately, so a quit before the next layout change no longer saves stale ids.

### Changed

- The workspace toolbar's "PR" menu moved into the session panel's Pull Requests section (Open/Update PR, View, Link, Review).
- Terminals and agents now keep running when Tempest quits, crashes or is updated. They are hosted by `tempest-ptyd`, a small background process Tempest starts on demand, and the next launch reattaches each restored tab to the same running process and replays the output it missed, instead of repainting saved scrollback and resuming the agent by session id. A tab whose terminal is gone (reboot, daemon stopped) is restored the way it always was. Dev and installed builds use separate daemons (`~/.config/tempest/daemon/<channel>/`), the socket is user-only and token-authenticated, the daemon exits when it has no terminals and no client, and if it cannot start, terminals run in-process exactly as before (`TEMPEST_NO_DAEMON=1` forces that). `bun scripts/pty-bench.ts` compares throughput and keystroke latency between the two paths.
  - A session that keeps running keeps everything it was given at start. Its hooks report to the daemon, which records them while Tempest is closed, so activity dots are correct on relaunch. Its Tempest MCP address and token stay valid: while Tempest is closed a tool call returns an ordinary "Tempest is not running" tool error at once, and works again after relaunch with no reconnect. Its agent-control state (kind, parent and sender links, inbox, queued messages) is restored, so `tempest agent list|read|send|wait` and the MCP agent tools work on it; messages queued before the quit are delivered once it is idle.
  - The `tempest` CLI run from a surviving terminal while Tempest is closed fails immediately with "Could not connect to Tempest control API".
  - After an app update, sessions held by the previous version's daemon are reattached as usual; that daemon exits when its last session ends. Nothing is stopped by an update.
  - Quitting: Settings → General has "Keep Sessions Running on Quit" (on by default; `sessionsOnQuit` in `config.json`). The Tempest menu also has "Quit and Keep Sessions Running" and "Quit and Stop All Sessions" (⌥⌘Q) whatever the setting. A quit that would stop sessions asks first when an agent is working or a terminal has a command running. A quit that leaves sessions running posts a notification saying how many.
  - `tempest sessions` lists background sessions and `tempest sessions stop <id> | --all` stops them. It talks to the daemon directly, so it works while Tempest is closed.
  - A running session with no tab (for example after a crash before the layout was saved) gets a tab again on launch.

## [0.25.0] - 2026-11-29

### Added

- Agent attention & notifications so Tempest tells you when parallel coding agents need you:
  - Added a **"Done (unseen)"** state (blue dot) when an agent finishes a turn while you are not looking at its tab; persists across restarts and clears automatically once the tab is visible (including side-by-side split panes). Per-tab dots now reflect live agent state and roll up to workspace dots/toolbars in strict priority order: **Needs Input > Done (unseen) > Working > Idle**.
  - Added native macOS clickable system notifications (`UNUserNotificationCenter` via a small compiled Objective-C helper dylib loaded over `bun:ffi`, with fallback to Electrobun's `Utils.showNotification`) naming the workspace and agent for **Needs input** and **Turn finished** events; clicking a notification brings Tempest forward and focuses that workspace and tab.
  - Added anti-spam debouncing (500ms for needs input, 1.5s for turn completion), short-turn filtering (<3s turns skip OS notifications), sound coalescing, and OSC 9/99 deduplication (Tempest's hook-driven notifications win on hook-monitored Claude/Codex/Antigravity tabs while OSC 9/99 passthrough continues working for shells, Pi, editors, and hookless agents).
  - Added a live macOS Dock badge showing the count of non-muted waiting agents (`needs_input` + `done_unseen`), clearing automatically as tabs are viewed or prompts are answered.
  - Added a cross-workspace **Attention** sidebar view (bell icon with live waiting badge in the Activity Bar, plus a link from Progress view) listing waiting and working agents ordered Needs Input → Done (unseen) → Working, with one-click jump-to-tab, "Mark seen", and per-workspace mute controls.
  - Added Command Palette commands **"Go to Next Agent Needing Attention"** (default `⌘⇧A`, cycles waiting agents in priority order), **"Show Attention List"**, and **"Toggle Silence All Notifications"**.
  - Added a quick **Notifications silence toggle** bell button in the top toolbar next to the HTTP server icon that temporarily silences all notifications/sounds while preserving Settings → Notifications configuration across restarts.
  - Added **Settings → Notifications** for per-event toggles, optional macOS system sound (with picker and Test button), Dock badge toggle, per-workspace mute list (also in workspace right-click menus), and explicit agent signal coverage notes (Antigravity reports Working and Done unseen only; Pi has no turn/permission hooks).
- Local-only `tempest` CLI and Bun control API for driving Tempest from inside any Tempest terminal (agents or scripts) with Tempest Remote disabled:
  - Runs over a private `0600` Unix domain socket in a verified `0700` directory (`~/.config/tempest/run/ctrl-<pid>.sock`) authenticated with a per-launch random bearer token in a `0600` discovery file (`~/.config/tempest/control-<pid>.json`), never exposed to the network.
  - Automatically available on `PATH` in every Tempest terminal via a managed shim at `~/.config/tempest/bin/tempest` invoking Tempest's bundled Bun runtime, with caller workspace/agent context injected through `TEMPEST_*` environment variables.
  - Homebrew installs (`brew install --cask tempest`) also link `tempest` into Homebrew's `bin`, so it works from any terminal while Tempest is running, not just Tempest's own.
  - Commands: `tempest repo list`, `tempest workspace list|create`, `tempest agent launch|list|send|reply|read|inbox|wait|whoami`, `--json` everywhere, and `tempest --skill` (alias `tempest manual`) for an agent-readable manual.
  - Supports launching all four coding agents (`claude`, `codex`, `pi`, `antigravity`) in background tabs (including workspaces not currently on screen) with the same hooks, MCP injection, keychain env vars, and session resume as the `+` menu, plus optional `--model`, `--effort`, and Claude `--plan-mode`.
  - Target-side control (`list`, `send`, `read`, `inbox`, `wait`) is restricted strictly to coding-agent tabs (`claude`, `codex`, `pi`, `antigravity`); targeting plain shell or editor tabs is rejected with `403 Forbidden`. Same-user processes with access to the `0600` discovery file can invoke the CLI.
  - Two-way agent conversations: messages automatically include a sender header with agent ID and workspace, `tempest agent reply` routes back to the last sender or parent agent, replies to a blocking `tempest agent wait` wake it immediately with exit code `5`, and replies to a `working`, `needs_input`, or actively-typed-in agent terminal are queued and flushed cleanly once idle and the keyboard is quiet (unless `--now` is passed). Non-raw incoming messages are also stored verbatim in a bounded per-agent inbox (`tempest agent inbox` / `get_agent_messages`), bracketed-paste delivery scales pre-Enter delay with message size so large replies settle before `\r`, and agent tabs display a non-focus-stealing pending-messages banner whenever replies are queued so you can preview, copy, deliver immediately, or dismiss them.
  - Also exposed as per-session MCP tools (`list_repos`, `list_workspaces`, `create_workspace`, `launch_agent`, `list_agents`, `send_agent_message`, `reply_to_agent`, `read_agent_output`, `get_agent_messages`, `wait_for_agent`, `agent_whoami`) on Tempest's local MCP server (`/mcp/{workspaceKey}/{agentId}`) for Claude, Codex, and Antigravity (toggleable via Settings → MCP Tools), so sandboxed agents can discover and invoke agent control without shell-sandbox `EPERM` errors.
  - `tempest agent wait` reports distinct exit codes (`0` idle, `2` needs_input, `3` exited, `4` unsupported, `5` message, `124` timeout, `1` error) and is explicit about uneven agent hook coverage (Antigravity lacks `needs_input`; Pi and hookless sessions report `unsupported`).
- Subscription quota status widget in the footer showing live `% used` indicators for Claude, Codex, and Antigravity alongside the token usage pills. Clicking it opens a detail popover displaying all three providers' rolling windows (5-hour, weekly, and per-model buckets), plan tiers, reset countdowns, extra credits/usage notes, status/error details for unavailable providers, and a manual Refresh button. Can be disabled in Settings → General (`subscriptionQuotasDisabled`).
- Hovering or focusing the token/cache usage widget in the bottom toolbar now opens a popup showing full cache utilization details (input, output, cache create, cache read, total tokens, cost, and cache hit rate) with both all-agent totals and a per-agent breakdown (Claude, Antigravity, Codex, Pi, etc.) powered by `ccusage daily --by-agent`. Hovering or focusing the `PROJECT` pill shows the same token and cache utilization metrics for the active workspace (Claude only, matching `ccusage`'s per-project `--instances` support).
- `bun run typecheck`. The project now type-checks cleanly.
- Codex tabs now show activity dots (Working / NeedsInput / Idle), driven by Codex's hook events through the same hook script and socket Claude uses. A pending Codex approval prompt shows as NeedsInput.
- Codex tabs now get Tempest's `show_webpage`, `show_mermaid_diagram` and `show_markdown` MCP tools, honouring the same per-tool toggles as Claude.
- Both are passed to Codex per launch as `-c` config overrides, so `~/.codex/config.toml` and `~/.codex/hooks.json` are never modified. Requires a Codex CLI with the hooks feature (verified on 0.166); on older versions the tab launches as before, without dots.
- Antigravity (`agy`) as a fourth coding agent alongside Claude, Pi and Codex: Antigravity and Antigravity (Continue) in the New/Split/`+` menus and the command palette, an Antigravity tab in Settings for keychain-backed env vars (`antigravityPath` / `antigravityArgs` / `antigravityEnvVarNames` in `config.json`), scheduled work (`agy -p`), and an optional `agy` row in onboarding.
- Antigravity tabs resume their conversation on restart (`agy --conversation <id>`), show Working / Idle activity dots, and get the `show_webpage`, `show_mermaid_diagram` and `show_markdown` MCP tools. Hooks and MCP reach agy through a Tempest-owned directory under the system temp dir passed with `--add-dir`, so `~/.gemini/config/` and the repository's `.agents/` are never modified. agy has no permission-prompt hook, so a pending approval doesn't show as NeedsInput. agy lists that directory as an extra workspace. agy treats its alphabetically first workspace as the working directory, so a workspace whose path sorts after the temp dir launches without hooks or MCP tools.
- Antigravity conversations in the Chat History viewer (list, search, view, resume) and the VCS AI Context panel, read from `~/.gemini/antigravity-cli/brain/*/.system_generated/logs/transcript_full.jsonl`. Older conversations that agy stored only in its encrypted format show under "All" but not "This Project".

### Fixed

- The release workflow no longer fails verifying the attention helper's signature: it checked a path inside the stable build's self-extracting launcher `.app`, where the real app is packed in a `.app.tar.zst`. It now verifies the dylib right after signing it.
- Fixed several issues that could leave panes unable to accept mouse clicks or terminal scrolling until switching tabs: a hidden browser tab could finish native initialization unhidden over other tabs (or respawn as a 100×100 artifact at the top-left corner when tabs were reordered in a pane); non-interactive full-window overlays and file-tree toasts could force browser panes into click-through mode; a dropped `dragend` event in `WKWebView` could leave an invisible drag-drop overlay covering pane content; and hidden tabs or view modes stacked after the active view could intercept mouse events through `pointer-events: auto` descendants. Also fixed in-place MCP browser tab reloads failing after Electrobun rewrites `<electrobun-webview>`'s `id`.
- Browser tabs no longer show a stale dark rectangle where the command palette (or another overlay) sat after it closed while the browser was hidden, e.g. picking a palette item that switches away from the browser tab and then switching back. `auto-mask.ts` was advancing its mask signature and calling `syncDimensions(true)` while the hidden webview had a `0×0` rect (which Electrobun skips), leaving the old native mask active on return. It now skips the sync while hidden, watches the webview with a `ResizeObserver` and forces one mask sync whenever it becomes visible (tab switch, an ancestor leaving `display:none`, a split growing from `0×0`). BrowserPane pushes the current masks before unhiding the native view, so the old mask can't paint for a frame.
- Codex history, search and session resume now read zstd-compressed rollouts (`rollout-*.jsonl.zst`), which current Codex versions use for finished sessions. Previously those sessions were invisible to Tempest.
- Token usage in the footer works again: current `ccusage` moved the per-project `--instances` breakdown under `ccusage claude daily`, so the old invocation failed on every refresh.
- Browser back/forward buttons now reflect real navigation state (`canGoBack()` / `canGoForward()` are async and were being treated as always true).
- Onboarding's binary-check fallback now includes Codex.
- Language-server upgrades from GitHub releases (rust-analyzer, lua-language-server, clangd, marksman) no longer delete the installed version before the new one has downloaded. The new release is fetched and extracted into a staging directory and swapped in only on success. If the download fails — for example on first launch after an update while offline — Tempest keeps running the previously installed version and retries the upgrade the next time the server starts. (clangd's binary path includes its version, so it still reports the error, but the old install is left on disk.)
- The LSP install manifest no longer loses entries when language servers from different installers (npm, GitHub release, toolchain) finish installing at the same moment. A lost entry made Tempest reinstall that server on the next launch.
- `/release` skill: the git path now commits the version bumps in `electrobun.config.ts` and `src/bun/pty-manager.ts` along with `CHANGELOG.md`. The fresh `## Unreleased` section now goes at the top of the changelog. Empty subsection headings are dropped from the released section. The skill now stops when run from a git worktree, where it couldn't tell jj from git. `CLAUDE.md` now names `bun run dev` as the build command, so the Tailwind CSS is built first.
- Synced `bun.lock` with `package-lock.json` and closed out remaining Dependabot alerts: `mermaid` (11.13.0 → 11.16.0, fixes Gantt-chart infinite loop and CSS/HTML injection), `dompurify` (3.4.2 → 3.4.11, fixes 7 sanitization-bypass/XSS advisories), and added `overrides` pinning `basic-ftp` (5.3.1), `ip-address` (10.2.0), and `linkify-it` (5.0.1) so their fixed versions apply even where they're nested transitive dependencies. Dependabot's security PRs only update `package-lock.json`, which isn't the lockfile `bun install` reads, so merging them alone left the installed dependency tree unpatched.

### Changed

- Moved from a private Electrobun fork (1.18.1) to upstream Electrobun 2.0.7. The fork's auto-mask behaviour (popups, dialogs and the command palette drawing over native browser panes, with click-outside dismissal) now lives in Tempest itself (`src/views/main/components/browser/auto-mask.ts`) on Electrobun's public webview API. The SDK now comes from the Hutch devkit (`.hutch/`, gitignored); see `AI_DOCS/electrobun.md`.
- Upgraded Bun to 1.4.5 (local and release CI) and all direct dependencies to their latest versions, including majors: `mermaid` 12, `markdown-it` 15, `diff` 9, `@mdit-vue/plugin-frontmatter` 4, `monaco-editor` 0.58, React 19.3. `bun audit` reports no known vulnerabilities (was 38).
- `bun.lock` is now the only lockfile. Removed the stale `package-lock.json` and the version-pinning `overrides` that had started holding transitive dependencies on vulnerable versions; added `.github/dependabot.yml` using the `bun` ecosystem so Dependabot updates the lockfile Bun actually reads.
- Bumped the pinned language servers to current stable releases: `typescript-language-server` 5.1.3 → 6.1.0 (peer `typescript` stays on 6.0.3 — the server wraps `tsserver`, which the native TypeScript 7 no longer ships), `pyright` 1.1.409 → 1.1.414, `bash-language-server` 5.6.0 → 5.8.1, `yaml-language-server` 1.22.0 → 2.0.0, `rust-analyzer` 2026-04-20 → 2026-11-23, `lua-language-server` 3.18.2 → 3.19.2, `clangd` 22.1.0 → 23.1.0, and `gopls` v0.21.1 → v0.24.0. `vscode-langservers-extracted` (4.10.0), `dockerfile-language-server-nodejs` (0.15.0), and `marksman` (2026-02-08) were already on their latest releases. Note: `typescript-language-server` 6 requires Node.js ≥ 22.22.2 and `yaml-language-server` 2 requires Node.js ≥ 22.13 on `PATH` (previously Node 20 was enough). `gopls` v0.24.0 builds with Go 1.27 (v0.21.1 needed 1.25); an older Go downloads that toolchain automatically unless `GOTOOLCHAIN=local` is set, in which case the install fails until Go is upgraded.

### Removed

- The Electrobun fork dependency and `AI_DOCS/electrobun-fork.md`.

## [0.24.0] - 2026-05-07

### Added

- Files sidebar now supports right-click "New File…", "New Folder…", and "Delete…" actions. New entries are created relative to the right-clicked directory (or workspace root). Delete works on both files and directories — entries go to the macOS Trash so they remain recoverable from Finder.
- Scheduled Work view for non-interactive Claude, Pi, and Codex jobs. Tasks can run once, on fixed intervals, or from five-field cron expressions, with persistent task/run history, live running-state visibility, manual runs, cancellation, and captured logs/results.

## [0.23.1] - 2026-05-05

### Fixed

- Terminal panes now attach the xterm WebGL renderer only while their workspace, pane, and selected tab are visible, reducing active WebGL context usage without unmounting background terminals or stopping their PTYs/scrollback.

## [0.23.0] - 2026-05-05

### Added

- Settings → Diagnostics now includes an opt-in backend performance log for release builds. When enabled, Tempest writes slow background-task and event-loop-lag JSONL entries to `~/.config/tempest/perf/backend.jsonl`, with configurable thresholds, a reset-to-defaults control, and rotation. Initial instrumentation covers sidebar workspace/VCS refreshes, history cache refreshes, LSP install/start and memory sampling, and scrollback GC.
- Settings now include a default workspace pane selector, allowing new workspaces with no saved layout to start with Claude, Pi, Codex, Terminal, Browser, Chat History, PR Reviews, or Keymap.
- The workspace pane now has the ability to "hide" workspaces you aren't activity working on

### Fixed

- Plain-clicking HTTP(S) links in any `TerminalInstance` pane now opens the URL in the operating system's default browser, while Cmd-click still opens the URL in a Tempest browser pane. This makes detected terminal URLs and OSC 8 hyperlinks behave consistently across Claude, Codex, Pi, shell, and run panes.
- Previously, Codex sessions were not restoring correctly on Tempest restarts
- App icon at small sizes (16×16, 32×32 used in Finder list view) had visible padding around the dark squircle because the bundled iconset PNGs were straight downscales of the 1024 source — the SVG's outer white tile reduced the dark icon to ~68% of the canvas. Replaced these small sizes with the punched-up versions Tempest 1's Xcode build (`actool`) produced, where the dark icon fills the canvas. Larger sizes (≥128) are unchanged.
- Monaco vim `:w` / `:wq` now save the editor pane that issued the command, even when multiple hidden Monaco tabs are mounted. Saves also compare against the last written buffer snapshot instead of relying only on React dirty state, avoiding stale-state no-ops.

## [0.22.0] - 2026-05-04

### Added

- Phase 1 of formatter support: LSP-routed `Format Document` and `Format Selection` in the Monaco editor. Adds `lspFormatting` / `lspRangeFormatting` RPC, advertises `formatting` / `rangeFormatting` client capabilities in `initialize`, and registers `DocumentFormattingEditProvider` + `DocumentRangeFormattingEditProvider` for every LSP-backed Monaco language. Servers that don't advertise the capability return null/empty and Monaco quietly does nothing — keeping the bundled formatter as the fallback for languages whose server doesn't format (notably typescript-language-server).
- Phase 2 of formatter support: `FormatterProvider` abstraction at `src/bun/formatters/` with a tiered registry that resolves *Format Document* through Prettier (project-config-gated), Ruff / Black (pyproject.toml-gated), clang-format (.clang-format-gated), gofmt / rustfmt / dart-format / terraform-fmt / shfmt (language-gated), or LSP — first match wins. Monaco's document/range formatting providers now route through a new `formatBuffer` RPC, so resolution is centralized on the bun side. Prettier binary lookup prefers `<workspacePath>/node_modules/.bin/prettier` so the project's pinned version wins. New `listFormattersForLanguage` RPC supplies the data the Phase 3 Settings UI will surface ("what would run for this file?"). The chosen formatter's display name is returned with every result so the editor can later show "Formatted with Prettier" in the footer.
- Phase 3 of formatter support: save pipeline + config schema + Settings UI. New `formatting` and `editorSaveActions` blocks on both `AppConfig` and `RepoSettings`, with a four-scope merge (app-global → app-per-language → repo-global → repo-per-language) implemented in `src/bun/formatters/config-resolver.ts`. The Monaco editor's save handler (Cmd+S, vim `:w`, Monaco's command-palette save) now resolves config bun-side, runs format-on-save, then trim-trailing-whitespace, then ensure-final-newline before writing — failures log + show in the editor header but never block the actual write. Settings dialog gains a *Formatting* tab with toggles for the three save actions, a global default-formatter picker, and a per-language overrides list populated from `listFormattersForLanguage`. The header now shows "Formatted with X" for ~3 seconds after each successful format.
- Phase 4 of formatter support: `.editorconfig` + `formatOnPaste`. New `src/bun/formatters/editorconfig.ts` parses and resolves `.editorconfig` files walking up from the buffer's directory, honoring `root = true` and `unset` per the spec. On file open, Monaco's model is configured from `indent_style` / `indent_size` / `tab_width`. The save pipeline merges `trim_trailing_whitespace` and `insert_final_newline` from `.editorconfig` on top of the user's `editorSaveActions` (editorconfig wins, since the file is committed and represents the project's intent). New `formatOnPaste` toggle (Settings → Formatting) feeds the inserted range through `formatBuffer` immediately after every paste, so snippets land in the project's style without an extra Cmd+S. New `getEditorconfig` RPC; `resolveSaveConfig` now takes an optional `filePath` so editorconfig can layer in.
- Run-button auto-detection of Gradle tasks, mirroring the existing Maven and `package.json` support. When a workspace contains `build.gradle` or `build.gradle.kts`, the scripts dropdown surfaces the standard JVM lifecycle tasks (`clean`, `build`, `assemble`, `check`, `test`, `jar`, `javadoc`, `tasks`, `dependencies`) plus plugin-specific entry points discovered from the `plugins { id … }` and `apply plugin:` blocks (Spring Boot's `bootRun`/`bootJar`, the Application plugin's `run`/`installDist`, Quarkus's `quarkusDev`, Kotlin JVM, Android, Shadow, Spotless, Flyway, Liquibase, Jib, Docker, Micronaut) and best-effort user-defined `tasks.register("…")` / `task name { … }` declarations. The Gradle wrapper (`./gradlew`) is preferred over a system `gradle` when present. New `getGradleScripts` RPC, `disableGradleScripts` / `hiddenGradleScripts` / `gradleScriptRunMode` repo settings, and a Gradle section in the Manage Scripts dialog parallel to the Maven one for per-task hide / Modal-vs-Pane configuration.

### Fixed

- Forced formatter providers now run their `applies()` check before being invoked. Previously, configuring `defaultFormatter: "lsp"` for a language whose LSP server doesn't advertise formatting (e.g. pyright for Python) would silently call the server, get back zero edits, and surface as "No changes from LSP" — indistinguishable from a successful format that found nothing to change. The pipeline now returns a clear error like *"LSP doesn't apply to this python file"* in that case, with the provider's install hint when available.
- Settings → Formatting → per-language formatter picker now filters by language: choosing an override for `python` shows only Python-eligible formatters (LSP, Black, Ruff) instead of the full list including gofmt, rustfmt, etc. The "+ Add Language" dropdown is similarly restricted to languages that have at least one eligible formatter. The global "Default Formatter" picker shows only formatters that cover multiple languages, since single-language tools make no sense as a universal default. Existing-but-no-longer-eligible selections appear as `<id> — not eligible` so users can see and clear them rather than silently dropping the value.
- The LSP tier is also dropped from the per-language picker when the user's actually-running language server doesn't advertise `documentFormattingProvider`. With pyright (a type-checker only) running for Python, "LSP" no longer appears as an option for the python override. When no matching server is running yet, LSP stays optimistically included since the answer depends on what spawns later.
- The Monaco save pipeline now guards formatter/save-action edits with model version checks, so typing while format-on-save is in flight no longer lets stale formatter output overwrite newer buffer contents.
- Format-on-paste now refuses to fall back to whole-document formatters for range requests, and ignores any unexpected full-document result instead of replacing the entire buffer after a paste.
- Monaco's bundled JSON/HTML/CSS document formatter is fully disabled when Tempest's formatter provider is installed, avoiding duplicate formatter pickers for those languages.
- `.editorconfig` resolution now treats `indent_size = tab` as independent of whether `tab_width` appears before or after it in the same section.

### Changed

- Bundled Monaco formatter is now disabled for HTML / CSS / SCSS / LESS / JSON in favor of the corresponding `vscode-langservers-extracted` LSP servers, which advertise `documentFormattingProvider`. Previously these were the only formatter for those file types; now the language server is authoritative and Monaco's project-blind bundled formatter no longer competes. TS/JS keep the bundled formatter on (typescript-language-server doesn't advertise formatting).

### Removed

### Security

- `BrowserPane` now interpolates the page-zoom level into `executeJavascript` payloads as a clamped numeric literal via a new `safeZoom()` helper, instead of stringifying and JSON-quoting the ref value. Closes the CodeQL `js/bad-code-sanitization` alert at `src/views/main/components/browser/BrowserPane.tsx:443`.
- `getMavenScripts` now strips XML comments in a loop until the output stabilizes, so nested or interleaved comment markers (e.g. `<!--<!-- … -->-->`) can't leave stray `<!--` substrings behind. Closes the CodeQL `js/incomplete-multi-character-sanitization` alert at `src/bun/workspace-manager.ts:656`.
- Added a `uuid: 14.0.0` override to force `mermaid`'s transitive `uuid` dependency past the vulnerable `< 14.0.0` range, addressing GHSA-w5hq-g745-h8pq (missing buffer bounds check in `v3`/`v5`/`v6` when a `buf` argument is provided).
- Bumped `postcss` dev dependency from `^8.5.8` to `^8.5.10` to address GHSA-qx2v-qp2m-jg93 (XSS via unescaped `</style>` in CSS stringify output).
- Bumped `dompurify` override from `3.3.3` to `3.4.2` to pick up fixes for four medium-severity advisories: GHSA-39q2-94rc-95cp (ADD_TAGS bypassing FORBID_TAGS via short-circuit eval), GHSA-v9jr-rg53-9pgp (prototype pollution → XSS via CUSTOM_ELEMENT_HANDLING fallback), GHSA-h7mw-gpvr-xq4m (FORBID_TAGS bypass via function-based ADD_TAGS predicate), and GHSA-crv5-9vww-q3g8 (SAFE_FOR_TEMPLATES bypass in RETURN_DOM mode).

## [0.21.0] - 2026-04-26

### Added

- Image viewer: opening an image file (PNG, JPEG, GIF, WebP, BMP, TIFF, ICO, HEIC/HEIF, AVIF) from the file tree, command palette, or split now opens it in a new `ImageViewer` tab kind instead of the Monaco editor (which previously rendered binary bytes as garbled text). The pane shows the image fitted to the available space on a checkerboard background with filename, dimensions, byte size, a 1:1 / Fit toggle, and a reload button. Bytes are read via a new `readImageFile` RPC and rendered as a base64 data URL. SVG continues to open in Monaco for editing. New component at `src/views/main/components/image/ImageViewerPane.tsx`; new shared helpers in `src/shared/file-types.ts`.
- "Pi (Continue)" and "Codex (Continue)" entries in the New / Split / + dropdowns, mirroring the existing Claude (Continue). They launch `pi --continue` and `codex resume --last` respectively to pick up the most recent session for the current cwd.
- Recent Files selector: a new palette (default `Cmd+E`, command `Open Recent File`) for reopening files you've recently *closed* in the current workspace. Files currently open in any pane are filtered out — the list reactively repopulates when you close a tab. Supports fuzzy filtering, arrow-key navigation, and `←` / `→` to open in a split pane. Recents are tracked per-workspace at the `addTab` chokepoint (so palette, file tree, find-in-files, go-to-definition, etc. all feed the list), capped at 50, and persisted to `session-state.json`. Component at `src/views/main/components/palette/RecentFilesPalette.tsx`; results preserve recency order rather than re-sorting by fuzzy score.

### Fixed

- Markdown viewer's Edit button now stamps the configured `editorType` (Monaco vs Neovim) directly onto the new tab instead of leaving it `undefined`. Previously the routing decision was deferred to render time — `PaneView` and `EditorPane` re-read `useStore.config.editor` to pick Monaco vs the terminal editor — so the live config setting at click time was never persisted onto the tab. Stamping at click time makes the choice explicit, locks it across config changes, and keeps it intact across session restore (where `fromNodeState` was pre-stamping a `terminalId` on every editor tab whose `editorType` was missing).

### Changed

### Removed

## [0.20.1] - 2026-04-26

### Fixed

- LSP servers no longer fail to spawn in release builds launched from Finder. NPM-installed servers (typescript-language-server, pyright, vscode-html/css/json-language-server, bash-language-server, yaml-language-server, dockerfile-language-server) ship as Node scripts whose `#!/usr/bin/env node` shebang failed under the bare macOS default PATH (`/usr/bin:/bin:/usr/sbin:/sbin`) the .app inherits when not launched from a terminal — the footer briefly showed `LSP · 1 failed` before the popover surfaced `env: node: No such file or directory`. `LspServerProcess.start` now overrides `PATH` with `getResolvedPATH()` (the same login-shell PATH the rest of the codebase already uses for git/jj/rg/gh), so `env node` finds Homebrew/nvm/cargo node regardless of how Tempest was launched.

## [0.20.0] - 2026-04-26

### Added

- Initial Language Server Protocol (LSP) integration for the Monaco editor (Phase 1). Tempest spawns one language server per `(workspace, language)` on demand, proxying hover, go-to-definition, and diagnostics through Monaco's provider API. Phase 1 ships TypeScript/JavaScript only and expects `typescript-language-server` to be on `PATH` — Phase 2 will add auto-install and broader language coverage. New Bun module at `src/bun/lsp/`: JSON-RPC framing (`jsonrpc.ts`), per-server lifecycle (`server-process.ts`), `(workspace, language)` registry with restart-on-crash document replay (`server-registry.ts`), per-uri document store, on-demand `ps`-based memory sampler, and per-language recipes. Webview registers global hover/definition providers in `src/views/main/components/editor/lsp/` and routes Monaco requests through new typed RPC methods (`lspHover`, `lspDefinition`, `lspDidOpen/Change/Close`, `lspListServers`, `lspRestart/StopServer`, `lspMemoryWatchStart/Stop`).
- Footer LSP status item with a popover listing every running server, grouped by workspace, with restart/stop controls and a tail of stderr lines for debugging. Memory (RSS) is sampled only while the popover is open — closing it stops the Bun-side `ps` poll. The aggregate footer label shows server count, working/installing notes, or error count without ever including memory.
- Renamed `UsageFooter` to a generic `Footer` host (`src/views/main/components/footer/Footer.tsx`) so additional status items (LSP today, future things tomorrow) live in one row. The token-usage display moved to `UsageItem` and is composed inside `Footer` alongside `LspItem`.
- Settings → **LSP** tab with a global "Disable LSP" toggle. Disabling tears down every running server immediately and clears Monaco markers; re-enabling brings servers back lazily on the next file open.
- Repository settings dialog gains a "Disable LSP for this repository" toggle that overrides the global setting per-repo. Toggling on tears down running servers under the repo at save time.
- New shared types: `LspServerState`, `LspDiagnostic`, `LspHoverResult`, `LspLocation`, `LspRange`, `LspPosition`, `LspMemorySample`. New `AppConfig.lspDisabled` and `RepoSettings.disableLsp` flags.
- LSP Phase 2: auto-install language servers from npm. Tempest manages its own install root at `~/.config/tempest/lsp/` (with `package.json`, `bun.lock`, and a Tempest-written `manifest.json` recording which recipe is installed at which pinned version). On first open of a supported file, the registry runs `bun add <pkg>@<version>` (deduped per package across concurrent requests) and spawns the binary out of `node_modules/.bin/`. Subsequent opens hit the manifest fast path and spawn immediately. Uses `process.execPath` to invoke bun, which works regardless of the launching shell's PATH (relevant for Tempest launched from Finder).
- New `installing` state for LSP servers, surfaced in the footer aggregate (`LSP · installing pyright…`) and in the popover with a blue status pill. Editing remains fully responsive while installs run in the background.
- Phase 2 ships eight pinned NPM-installable language servers covering most common file types: `typescript-language-server` (TS/JS/TSX/JSX) with `typescript` peer, `pyright` (Python), `vscode-html/css/json-language-server` (HTML/CSS/SCSS/LESS/JSON/JSONC, all from `vscode-langservers-extracted`), `bash-language-server` (shell), `yaml-language-server` (YAML), and `dockerfile-language-server` (Dockerfile). New module at `src/bun/lsp/installer/` houses the npm installer, a system-PATH resolver (reserved for future use), and the dispatcher.
- Footer popover's "view log" surfaces the bun stderr when an install fails, so users get an actionable error message before any server process exists.
- LSP Phase 2 fix: corrected `MonacoEditorPane`'s `<Editor>` to set `path={file://...}`, so the model URI matches what the bridge sends in `textDocument/didOpen` (without this, hover/definition/diagnostics silently no-op because the language server has no document at the queried URI).
- LSP Phase 2 fix: disabled Monaco's bundled TypeScript/JavaScript hover, definition, references, rename, document-symbols, and diagnostics providers via `setModeConfiguration` at `loader.init()` time. Phase 1's `onMount`-time call was too late for Monaco 0.55.x to retract already-registered providers, leading to duplicate hover blocks and "Definitions (2)" peek views. Completions / signatureHelp / formatting are kept on (Phase 3 will fold those into LSP).
- LSP Phase 2 fix: registered an `editor.registerEditorOpener` for `file://` URIs so Monaco's go-to-definition (and other cross-file navigations) actually open the target file in a Tempest tab via the existing `createTab` + `addTab` flow. Same-document navigations fall through to Monaco's default in-editor cursor move.
- LSP Phase 2 finish: GitHub-release and toolchain installer buckets, bringing Phase 2 to a close. The github-release bucket downloads pinned release assets, dispatches to one of four extraction modes (`none` / `gunzip` / `untar` / `unzip`), and `chmod +x`'s the resulting binary; per-recipe install dirs under `~/.config/tempest/lsp/bin/<recipe.name>/` keep different recipes' archives from colliding. The toolchain bucket verifies a required PATH binary (e.g. `go`) up front, surfaces a clear "install X from <url>" error when missing, and runs the install command with env-var token substitution (`$LSP_INSTALL_DIR` is replaced at runtime so recipes can declaratively set things like `GOBIN`).
- LSP Phase 3: completions, find references, document symbols (outline), and rename across all 18 supported language IDs.
  - **Completions**: `textDocument/completion` proxied through new `lspCompletion` RPC. Trigger characters `.`, `:`, `<`, `/`, `@`, `"`, `'` cover the common auto-popup cases across our recipes; manual invocation (`Ctrl+Space`) works on any keystroke. Snippet placeholders (`$1`, `$2`, ...) expand via Monaco's `InsertAsSnippet` rule when the server marks the item with `insertTextFormat: 2`. Cancellation is handled by checking Monaco's `CancellationToken` after the RPC roundtrip — stale results from prior keystrokes are dropped. Real `$/cancelRequest` plumbing is deferred to Phase 4.
  - **Find references**: `textDocument/references` via `lspReferences`. Renders in Monaco's existing peek view; "Find All References" includes the symbol's declaration, "Go to References" doesn't, matching Monaco's per-action `includeDeclaration` flag.
  - **Document symbols**: hierarchical `textDocument/documentSymbol` via `lspDocumentSymbols`. Powers Monaco's outline pane and breadcrumbs at the top of the editor. Server may return either the legacy flat `SymbolInformation` or hierarchical `DocumentSymbol`; the bridge normalizes to the hierarchical shape.
  - **Rename**: `textDocument/prepareRename` + `textDocument/rename` via `lspPrepareRename` / `lspRename`. Custom WorkspaceEdit application: edits to files with existing Monaco models flow through Monaco's bulk-edit machinery (proper undo/redo); edits to files not currently open as models are applied via direct `readFileForEditor` + `writeFileForEditor` round-trip in the background. Prevents a rename affecting 50 files from spawning 50 tabs while still keeping in-pane edits undoable. The spec's `defaultBehavior` and bare-Range prepareRename results are normalized to a consistent shape.
- New shared types: `LspCompletionItem`, `LspCompletionItemKind` enum, `LspCompletionList`, `LspDocumentSymbol`, `LspTextEdit`, `LspWorkspaceEdit`, `LspPrepareRenameResult`. New RPC schema entries for each.
- Disabled Monaco's bundled completions for TypeScript/JavaScript and JSON/HTML/CSS in the same `loader.init`-time config that previously disabled bundled hovers and definitions. Without this, opening a file would show LSP completions stacked alongside Monaco's project-blind ones, with duplicate / mis-ranked entries.
- Phase 3 client-capabilities + initialization fixes (caught while integrating against `typescript-language-server`):
  - **Hierarchical document symbols**: client now advertises `documentSymbol.hierarchicalDocumentSymbolSupport: true`, so servers return the modern `DocumentSymbol[]` tree (which our normalizer accepts) instead of the legacy flat `SymbolInformation[]` (which the normalizer was silently rejecting). Without this, "Go to Symbol" / `gO` was empty.
  - **Rename prep + workspace edit caps**: advertise `rename.prepareSupport`, `prepareSupportDefaultBehavior: 1`, and `workspace.workspaceEdit.documentChanges` — some servers gate semantic operations on these. Pass the same `completion.completionItem.snippetSupport` + documentation-format capabilities so completion items come back in the format we're already translating to Monaco.
  - **Forced semantic tsserver mode**: `initializationOptions.tsserver.useSyntaxServer = "never"` routes every request through the semantic server. tsserver's split-server design otherwise sometimes failed to bring up the semantic server for rename/references with a "No Project" error.
  - **`hostInfo: "tempest"` + tsserver preferences**: `providePrefixAndSuffixTextForRename`, `allowRenameOfImportPath`, completion-related flags. Matches what other LSP clients send.
  - **`disableAutomaticTypingAcquisition: true`**: type-acquisition spawns a separate downloader process that races with project loading; turning it off is safe because we already have the project's own typescript installed and removes a class of "No Project" race conditions.
- LSP Phase 4: signature help, inlay hints, and code actions across all 18 supported language IDs. The bundled Monaco versions of these features are now disabled in favor of the LSP-backed ones (same pattern Phase 1–3 used for hover/def/refs/etc).
  - **Signature help**: `textDocument/signatureHelp` proxied through `lspSignatureHelp`. Trigger characters `(` and `,` open / advance the popup; `)` retriggers. Server can return per-signature `activeParameter` overrides; the bridge passes through Monaco's matching shape so the active parameter is highlighted in the signature label.
  - **Inlay hints**: `textDocument/inlayHint` proxied through `lspInlayHints`. Forwards Monaco's visible range so the server only computes hints inside the viewport. Phase 4 v1 doesn't implement `inlayHint/resolve`, so any tooltip a server lazy-resolves won't render — most servers (notably tsserver) populate everything in the initial response.
  - **Code actions**: `textDocument/codeAction` + `workspace/executeCommand` proxied through `lspCodeActions` and `lspExecuteCommand`. Edit-bearing actions apply via the same `applyWorkspaceEdit` path rename uses; command-bearing actions register a unique Monaco command id whose handler sends `executeCommand` to the server and applies any returned WorkspaceEdit. Surfaces in Monaco's Quick Fix lightbulb and the right-click → Refactor menu. Legacy `Command[]` responses are promoted to the modern `CodeAction` shape on the Bun side.
  - **Cancellation**: `LspServerProcess.request()` now accepts an optional `AbortSignal`. On abort, sends LSP `$/cancelRequest` with the original request id and rejects the pending promise. Wired up for completions: when a fresh keystroke triggers a new completion request for the same URI, the prior in-flight request is aborted server-side, so tsserver / pyright / etc. stop computing stale results instead of backlogging while the user types.
  - New shared types: `LspSignatureHelp`, `LspSignatureInformation`, `LspParameterInformation`, `LspInlayHint`, `LspInlayHintLabelPart`, `LspInlayHintKind`, `LspCodeAction`, `LspCommand`, `LspCodeActionContext`, `LspCodeActionKind`. Client capabilities advertise `signatureHelp.signatureInformation.parameterInformation.labelOffsetSupport`, `inlayHint`, `codeAction.codeActionLiteralSupport` with the standard kind valueSet, and `executeCommand`.
  - **Inlay hint preferences for tsserver**: enabled the standard set in `initializationOptions.preferences` (`includeInlayParameterNameHints: "literals"`, `includeInlayFunctionParameterTypeHints`, `includeInlayFunctionLikeReturnTypeHints`, `includeInlayEnumMemberValueHints`, with the noisy ones — variable / property declaration hints — left off). Without these, tsserver returns an empty list to every `textDocument/inlayHint` request.
  - **`gK` vim binding**: trigger the signature help popup explicitly in vim normal mode (mnemonic: vim's `K` is "lookup keyword help", `gK` extends it to "help on this call site"). Pairs with `gO` from Phase 3 — both bind LSP features to natural-feeling vim verbs without colliding with Tempest-level shortcuts.
  - **Removed `didChange` debounce**: the previous 150 ms debounce in `lsp-bridge.ts` introduced a race where Monaco fired auto-trigger requests (signature help on `(`, completion on `.`) in the same tick as a content change, but the debounce delayed `didChange` to a later tick. Server saw the trigger before the new character and returned null — symptom: signature help silently failing on `(` while working when invoked manually. Now `didChange` fires synchronously on every `onDidChangeContent`, so requests in the same tick see consistent state.
- Five new languages: **Rust** via rust-analyzer (github/gunzip), **Lua** via lua-language-server (github/untar), **C / C++** via clangd (github/unzip), **Markdown** via marksman (github/none), and **Go** via gopls (toolchain — requires Go on PATH). Combined with Phase 2's NPM bucket, Tempest now ships LSP support for thirteen languages out of the box.
- LSP support for **Java** via `jdtls` (Eclipse JDT Language Server). Adds a system-bucket recipe in `src/bun/lsp/recipes.ts` for Monaco's `java` language id and registers `java` with the webview hover/definition provider list. jdtls doesn't slot into our auto-install buckets (binaries live on download.eclipse.org rather than GitHub releases, the tarball is ~80 MB, and the launcher needs JDK 17+ on PATH); the recipe expects `jdtls` on PATH and surfaces the standard "binary not found" error otherwise. Recommended install: `brew install jdtls`, which pulls in an openjdk dependency and provides a wrapper that handles workspace-data-dir bookkeeping automatically.
- LSP server registry now treats every non-system installer kind as "installing" while resolution is in flight, not just NPM. The footer aggregate label correctly reports `LSP · installing rust-analyzer…` while the binary downloads.
- Fixed a bug in the LSP popover's stop button — clicking it called `stopWorkspace`, which killed every server in that workspace instead of just the one. Added a single-server `stop(id)` to the registry; the popover button now stops only the row it's attached to.
- Vim normal-mode bindings for the remaining LSP actions in `MonacoEditorPane`: `gd` (go to definition), `gr` (find references), `K` (hover docs), `]d` / `[d` (next / previous diagnostic), `]D` / `[D` (last / first diagnostic in the file), `<leader>cr` (rename), `<leader>ca` (code actions / quick fix). Each is exposed as both a vim ex command (`:def`, `:refs`, `:hover`, `:diagnext`, `:diagprev`, `:diagfirst`, `:diaglast`, `:rename`, `:codeaction`) and a normal-mode map, matching the existing `gO` / `gK` pattern. `[D` / `]D` are implemented locally (sort `getModelMarkers` by document position, jump to first/last) since Monaco ships no built-in actions for them. Default mapleader in monaco-vim is `\`, so the leader bindings are `\cr` and `\ca` out of the box.
- Added `gO` vim normal-mode binding for "Go to Symbol in File" — opens Monaco's quick outline picker, populated from our LSP document-symbol provider. Drop-in replacement for Cmd+Shift+O when that shortcut is bound to something else at the Tempest level.
- Help → Keyboard Shortcuts now includes an "Editor (Vim Mode)" section listing every vim ex command + normal-mode map registered by `MonacoEditorPane` (save / quit / LSP nav / diagnostics nav / rename / code actions). Section is hidden when vim mode is off. Filter input matches against description, key sequence, and ex name.

### Fixed

- LSP review pass — six issues from a code review:
  - **Cancellation**: `LspServerRegistry.installAndStart` now captures a per-entry generation counter at the top and checks after every `await`. Stop/restart bumps the generation; in-flight installs that race with the bump bail before transitioning state, spawning, or notifying the server. Previously, stopping or restarting a server while its install was in flight could leak a running server process or resurrect a stopped one.
  - **didOpen race**: `getOrSpawn` is now synchronous (the install runs in the background). `lspDidOpen` registers the doc in the per-server `DocumentStore` immediately, so `didChange` notifications during install update the canonical text rather than no-op'ing. `installAndStart` re-snapshots `entry.docs.all()` at replay time — edits made while the user was waiting on `bun add` make it to the server once it's ready.
  - **Failed `initialize` handling**: when `proc.start()` rejects (most often because the server returns a JSON-RPC error to `initialize` while staying alive), the catch block now sets `entry.status = "error"`, records `lastError`, stops the proc, clears `entry.process`, and emits state. Previously the entry stayed stuck on `"starting"` indefinitely with no UI signal.
  - **Multi-pane refcount**: opening the same file in two Monaco panes (e.g. via splits) now reuses one bridge keyed by URI. First attach sends `didOpen` and attaches `onDidChangeContent`; subsequent attaches just bump a refcount. Only the final release sends `didClose`. `modelContext` map likewise refcounted, so unmounting one pane doesn't strip context the other still needs. Previously, the version counters drifted across panes (server saw out-of-order versions like 5, 3, 6, 4...) and the first close killed LSP for the still-open pane.
  - **NPM install serialization**: `NpmInstaller` now wraps its install + manifest commit in a single chained-promise lock so concurrent installs of different packages can't race on the shared `package.json` / `bun.lock` / `manifest.json`. Same-recipe inflight dedupe still applies. Previously, opening a TypeScript file and a Python file at the same time could run two `bun add` processes concurrently in the same dir, corrupting state.
  - **Stale markers on stop**: `stopEntry` now pushes empty-diagnostics for every URI the server had open before deleting the entry. Reuses the existing `lspDiagnostics` push channel — empty array tells the webview to clear that URI's markers. Previously, disabling LSP (globally or per-repo) or stopping a server from the popover left red squiggles on the editor for documents whose owner no longer existed.

### Changed

- Settings dialog widened from 520px to 676px (+30%) so the full tab row, including the rightmost "Keybindings" tab, fits without clipping.

### Removed

## [0.19.0] - 2026-04-24

### Added

- The scripts (green arrow) menu now auto-detects Maven `pom.xml` files alongside `package.json`. Surfaces common lifecycle phases (`clean`, `compile`, `test`, `package`, `verify`, `install`, `clean install`) plus a curated set of plugin-specific entry points when their plugin is declared in the pom (e.g. `spring-boot:run`, `quarkus:dev`, `jetty:run`, `jib:dockerBuild`, `flyway:migrate`, `liquibase:update`, `exec:java`). Prefers `./mvnw` over `mvn` when the wrapper is present. Manage Scripts dialog gains a parallel "Auto-detect scripts from pom.xml" toggle and a Maven Scripts list with the same hide/show + Modal/Pane controls. New per-repo settings: `disableMavenScripts`, `hiddenMavenScripts`, `mavenScriptRunMode`. New RPC: `getMavenScripts`.
- Monaco editor now recognizes Jsonnet (`.jsonnet`, `.libsonnet`) files. Registers a Monarch tokenizer for keywords (`local`, `function`, `import`, `self`, `super`, ...), `//` / `#` / `/* */` comments, single/double/triple-pipe (`|||...|||`) and `@`-verbatim strings, numbers, operators, and `std.*` builtins, plus language configuration for bracket matching and indent rules. Tokens reuse the existing Tempest theme rules so highlighting matches the rest of the editor.
- Codex (OpenAI's CLI coding agent) is now a first-class third coding agent alongside Claude and Pi. A "Codex" entry appears in the `+` tab menu, the **New**/**Split** toolbar menus, and the command palette (`new-codex`). Codex tabs launch `codex` through a login shell (same shell-quoting and env handling as Claude/Pi), and auto-resume the prior session on app restart.
- Chat History viewer gains a **Codex** provider toggle alongside Claude and Pi. It scans `~/.codex/sessions/YYYY/MM/DD/rollout-*.jsonl`, lists / searches sessions with ripgrep, shows tool calls in the message stream, and offers "Resume in new tab" which launches `codex resume <uuid>`. A new Codex JSONL parser normalizes tool names (`shell`→`Bash`, `read_file`→`Read`, `apply_patch`→`Edit`, `write_file`→`Write`) so existing AI Context / ToolCallBadge filters recognize them.
- VCS AI Context now fans out across every registered history provider (Claude, Pi, Codex) via `HistoryAggregator` instead of only Claude. The diff panel will show any provider's edits to a file, not just Claude's.
- **Settings → Codex** tab for keychain-backed Codex env vars (e.g. `OPENAI_API_KEY`). Mirrors the Pi tab — values live in the macOS Keychain, only the names persist to `config.json`. Pi/Codex tabs share one `AgentEnvVarsTab` component.
- `codexPath` and `codexArgs` fields in `config.json`, and `codex` in the onboarding binary-check dialog.
- New RPC handlers: `buildCodexCommand`, `resolveCodexSessionId`, `listCodexEnvVarNames` / `setCodexEnvVar` / `deleteCodexEnvVar`.
- Files sidebar toolbar now has an **auto-reveal** toggle (↔ icon) next to the existing "Reveal active file" button. When on, the tree automatically expands and selects whatever file is open in the focused Monaco pane as you switch tabs or panes. Off by default; the setting persists in session state. The toggle preserves the tree's filter input while it follows the active file, so you can keep typing a filter without it being wiped on tab changes.

### Fixed

- Scrolling the mouse wheel over a pane now focuses it, so the wheel scrolls the pane under the cursor without requiring a click first. Moving the mouse alone no longer changes focus.
- Codex History Viewer: the "Resume in new tab" button threw a `ReferenceError` because `MessageStream` called `api.resolveCodexSessionId` without importing `api`. Added the import and a warn-on-null fallback so resolution failures (missing/malformed rollout) are diagnosable.
- Codex session-id assignment could invert for two Codex tabs opened in the same workspace: pane-tree save-time enrichment eagerly pre-filled unassigned tabs with `latestByCwd`, defeating the watcher's "prefer unassigned" match and leaving tab 1 labeled with tab 2's rollout id (and vice versa). Enrichment no longer runs on every save; persisted-tab hydration now happens once in `enrichStateForWebview` on state load.
- Codex `apply_patch` tool calls now render real diffs in the VCS AI Context panel and ToolCallBadge. The parser expands each `apply_patch` envelope into one synthetic Claude-shaped `Edit` tool call per file (`{file_path, old_string, new_string}`) so existing diff renderers work without Codex-specific branches downstream.
- `CodexSessionWatcher` can no longer spawn parallel retry chains for the same rollout when `fs.watch` fires multiple events for one new file — `handleRollout` now guards on an in-flight path set.
- The Codex metadata cache no longer caps first-prompt extraction at 50 parsed lines, so rollouts with long preamble still get a meaningful session title within the 256 KiB read window.
- Both Codex directory walkers (`CodexSessionWatcher.walk` and `CodexHistoryMetadataCache.walkForRollouts`) now skip symbolic links to avoid unbounded recursion if `~/.codex/sessions/` contains a self-referential symlink.

### Changed

- Monaco editor tabs now show the workspace-relative file path in the editor header bar instead of only the filename, making same-named files in different directories easier to distinguish.
- `AIContextProvider` now accepts a `HistoryAggregator` instead of a single `HistoryStore`. Conversation-context prefixes are now "Assistant:" (agent-agnostic) rather than "Claude:".
- The Pi-specific `buildPiEnvAssignments` helper in `SessionManager` was renamed to `buildAgentEnvAssignments(agent, names)` and is now shared between Pi and Codex.
- Pane-tree shell-cwd enrichment in `index.ts` now covers Pi and Codex tabs, not only Claude/Shell.

### Removed

### Known limitations

- Codex has no hook/extension API, so activity dots (Working / NeedsInput / Idle) don't light up for Codex tabs, Codex can't receive per-session MCP config from Tempest (the `show_webpage` / `show_mermaid_diagram` / `show_markdown` tools require adding the Tempest MCP server to `~/.codex/config.toml` manually), and there is no Codex equivalent of Claude's plan mode or permission prompts.
- Codex session-id resolution is a best-effort cwd-matched fs watcher on `~/.codex/sessions/`: if two Codex tabs launch in the same cwd within the same fs-watch tick the mapping can swap.

## [0.18.0] - 2026-04-21

### Added

- New **Help → Keymap** menu item opens a read-only "Keyboard Shortcuts" pane that lists every command with an effective keystroke, grouped by category (Command Palette, Tabs, Panes, Views, Workspace, Repositories, Claude, GitHub, App, Help). A filter input narrows by label, command id, or formatted keystroke. Also reachable as the `help.keymap` command from the palette. The listing reflects the user's active keybinding overrides from Settings.
- Git VCS view now has a **Pull / Push / Merge / Rebase** toolbar above the Working / Commit / Since Trunk selectors. **Pull** is a dropdown with `Pull` and `Fetch (all remotes)`. **Push** opens a searchable dropdown of local branches; selecting one pushes to the only remote, or opens a remote-picker dialog when more than one remote exists. **Merge** and **Rebase** open searchable dropdowns of all branches except the current one and run `git merge --no-edit <branch>` / `git rebase <branch>` respectively. Each operation reports success or the underlying git error via the existing toast and refreshes the VCS status on success.
- **Cmd+click** on a URL in a terminal pane (or a run-pane terminal) now opens it in a new Browser pane split off from the terminal, instead of the system browser. Plain click still opens in the system browser. Applies to both OSC 8 hyperlinks and auto-detected `http(s)://…` URLs in terminal output — so URLs emitted by Claude, Pi, and any shell command now route to a Tempest browser pane on Cmd+click.
- **Cmd+R** in the VCS view (Git or JJ) refreshes the view, re-fetching status, recent commits, and scoped file lists for the current workspace. Outside the VCS view the shortcut is a no-op. Also reachable as the `vcs.refresh` command from the palette ("Refresh VCS View").

### Fixed

- The top five left-activity-bar icons (Workspaces, Files, Progress, Dashboard, VCS) now behave as an exclusive radio group — only one lights up at a time. Previously, because Workspaces/Files control sidebar visibility while Dashboard/VCS control the workspace view mode, both groups could be lit simultaneously (e.g. Workspaces selected _and_ Dashboard selected). Clicking or shortcut-triggering a sidebar view now resets the workspace mode to Terminal, and entering Dashboard/VCS closes the sidebar. Toggling a mode off with the same shortcut/icon still leaves the sidebar alone.
- Browser pane no longer shows a spurious "Can't find <host>" DNS error for VPN-only hostnames. The pre-flight DNS check in the Bun backend switched from `Bun.dns.resolve` (c-ares) to `Bun.dns.lookup` (getaddrinfo). c-ares bypasses macOS's System Configuration framework and ignores VPN-injected scoped/split-DNS resolvers, so on a machine connected to a corporate VPN the pre-flight failed for hostnames that WKWebView itself could have reached. `getaddrinfo` goes through the system resolver and honors scoped DNS, so public and VPN hostnames now both pass through to the webview.

### Changed

### Removed

- The sidebar expand/collapse button in the top bar has been removed, along with the ⌘\ keyboard shortcut and the Cmd+\ menu accelerator. The "Toggle Sidebar" command still exists in the View menu and command palette, and the Workspaces / Files activity-bar icons re-open the sidebar to a specific view.

## [0.17.0] - 2026-04-21

### Added

- New **Find in Files** command (`Cmd+Shift+F`) opens a modal overlay that searches the current workspace for a plain string or regular expression via ripgrep. Results show as a flat list of `path:line` entries with the matched line inline and the matched spans bolded. Toggles for case-sensitivity (`Aa`) and regex (`.*`) sit next to the input; regex is off by default. Up/Down navigate, Enter opens the selected match in an editor tab at the correct line (Markdown files open in the Markdown viewer), Esc dismisses. Large result sets are capped at 500 matches with a "refine your query" hint; invalid regex patterns surface an inline error instead of crashing. Also reachable via the command palette.
- Browser panes now support zoom shortcuts: `Cmd+Shift+=` (i.e. `Cmd+Shift++`) zooms in and `Cmd+Shift+-` (i.e. `Cmd+Shift+_`) zooms out. Zoom is applied via CSS `zoom` on the page body, in 10% steps, clamped to [25%, 500%]. The current zoom level is re-applied on every navigation so it persists as you browse within a tab. Shortcuts are intercepted inside the WKWebView (via an injected keydown listener) so they work even when the native webview overlay has focus.
- New `show_mermaid_diagram` MCP tool lets Claude render Mermaid diagrams (flowcharts, sequence diagrams, state machines, ER diagrams, etc.) in a browser pane next to the conversation. The tool returns a `diagram_id`; passing it back on a later call updates the same pane in place instead of spawning a new one, so iterating on a diagram doesn't accumulate near-duplicate tabs. If the user closed the pane between calls, an update silently reopens a new pane bound to the same id. Diagrams are stored under `~/.config/tempest/mermaid-diagrams/<workspaceKey>/<diagram_id>.html`.
- New `show_markdown` MCP tool renders Markdown (summaries, design notes, RFC-style docs, tables, code walkthroughs) as styled HTML in a browser pane. Fenced ` ```mermaid ` blocks render as diagrams. Same update semantics as the other `show_*` tools — returns a `markdown_id`, pass it back to update in place. Files are stored under `~/.config/tempest/markdown-previews/<workspaceKey>/<markdown_id>.html`.
- Settings → MCP Tools now has independent toggles for all three MCP tools (`show_webpage`, `show_mermaid_diagram`, `show_markdown`). Previously the "Show Webpage" switch was the only one and it actually turned the whole MCP server off; now each tool is gated independently at the server's `tools/list` / `tools/call` layer. If all three are disabled, Claude no longer receives `--mcp-config` at all. Toggles take effect for the next Claude session.

### Changed

- Workspace view-mode controls (Progress, Dashboard, VCS) have moved from the top-of-page `ViewModeBar` into the left activity bar, rendered as icon buttons alongside Workspaces and Files (separated by a thin divider). The top bar now shows only the sidebar toggle and the HTTP server indicator. The explicit "Terminal" pill is gone — the Workspaces and Files activity-bar icons already correspond to Terminal mode, and clicking an already-active Dashboard or VCS icon returns the workspace to Terminal. Dashboard and VCS icons are disabled when no workspace is selected.
- Activity-bar keyboard shortcuts are now assigned top-to-bottom to match the visual order of the icons: ⌘1 Workspaces · ⌘2 Files · ⌘3 Toggle Progress · ⌘4 Toggle Dashboard · ⌘5 Toggle VCS. The Run-pane button is deliberately unbound. The Dashboard and VCS shortcuts now toggle (pressing the shortcut for the active mode returns to Terminal), matching the icon behavior. New palette commands "Show Workspaces" and "Show Files" expose the sidebar toggles; "Terminal View" remains in the palette but no longer has a default binding.
- Progress view no longer covers the left ActivityBar — it now overlays only the sidebar + workspace region, leaving the icon strip visible and clickable so the user can switch to Workspaces / Files / Dashboard / VCS (or toggle Progress off) from within Progress. Clicking Workspaces or Files (or pressing ⌘1 / ⌘2) while Progress is active also exits Progress and force-shows the chosen sidebar view instead of toggling the sidebar closed.
- `ViewModeBar` padding tuned to `pt-2 pb-1` and the macOS traffic-light Y nudged from 17 to 12 via `win.setWindowButtonPosition(16, 12)` in `src/bun/index.ts`, so the native red/yellow/green buttons line up with the HTML sidebar-toggle and HTTP icons in the top bar. The existing comment there was stale (referred to the old 40px bar) and has been refreshed to describe the new geometry.
- `show_webpage` MCP tool now supports in-place updates the same way `show_mermaid_diagram` does. It returns a `page_id`; passing it back on a later call overwrites the existing file and reloads the existing pane instead of spawning a new tab. If the user closed the pane between calls, an update silently reopens a new pane bound to the same id.

### Fixed

- Run pane scripts no longer lose their output when switching workspaces. Previously the Run pane was only mounted for the selected workspace, so leaving and returning tore down the xterm instances inside it (and killed their PTYs). All visited workspaces now keep their Run panes mounted, collapsed to zero height when hidden, so script stdout/stderr keeps streaming in the background and is intact on return.

### Removed

## [0.16.1] - 2026-04-19

### Added

- Revert changes from the Files sidebar. Right-click a modified / added / deleted / renamed / untracked file row to get a "Revert Changes" option that rolls the file back to its last committed state. A confirmation dialog guards the action. Works in both Git (via `git checkout HEAD` / unstage / delete-untracked) and JJ (via `jj restore --from @- --to @`) workspaces.

### Fixed

- Monaco editor: `:w` in vim mode now saves the file. Previously only `:wq` triggered a save (`:w` was never registered as an ex-command and silently did nothing).
- File-tree watcher no longer logs a noisy `ENOENT` stack trace when a previously expanded workspace directory has been removed (e.g. via `jj workspace forget`). The path is now silently pruned from the persisted expanded-workspaces set on the next attempt to attach a watcher.
### Changed

- Terminal scrollback is now stored in per-terminal files under `~/.config/tempest/scrollback/<terminalId>.json` (dir `0700`, files `0600`) instead of being inlined inside `session-state.json`. This shrinks `session-state.json`, keeps scrollback corruption from taking down the pane tree, avoids rewriting the whole session state on every 30s scrollback autosave, and narrows the file-permission blast radius of scrollback contents. A background GC sweep (run at startup and every 60s) removes scrollback files for terminals that are no longer in any workspace's pane tree. Existing `session-state.json` files with inline `scrollbackContent` are migrated to the new layout on first load.

### Removed

## [0.16.0] - 2026-04-19

### Added

- Find-in-page in the Markdown viewer. ⌘F opens an inline find bar; matches are highlighted in the rendered document with the current hit centered in view. Enter / Shift+Enter cycle through results, Escape closes. The search re-runs automatically after the file is reloaded on disk. Cmd+F works whether focus is on the pane chrome or inside the rendered iframe.
- Keybindings editor in Settings. All existing shortcuts now flow through a central command registry and global dispatcher, and every binding is reassignable, resettable, or can be unbound. Supports chord sequences (e.g. ⌘K ⌘S) and warns before overriding an already-bound keystroke.
- Run pane — a dockable bottom pane for long-running custom / package scripts. Each script can now be configured to run in the Run pane (PTY-backed, like a terminal) instead of the blocking modal dialog. Multiple scripts run as tabs in the pane with per-tab Restart and Stop controls. A new toggle icon at the bottom of the left activity bar shows / hides the pane; its visibility and height are persisted per workspace. Configure per-script run mode in Manage Scripts: the package scripts list now has a Modal/Pane toggle per entry, and custom scripts get a "Run in" radio selector in their editor.

### Fixed

### Changed

- Files sidebar workspace indicators now match the Workspaces sidebar. The workspace branch icon is colored by trunk alignment (green/yellow/red/gray), and a Claude activity dot appears next to the workspace name (green while working, red for needs input, dim gray when idle). The focused workspace is indicated by a green expand/collapse chevron instead of a trailing green dot. Changed files are shown with a blue label, replacing the workspace-level yellow roll-up dot. In JJ (Jujutsu) workspaces, "changed files" means files in the current `@` change (i.e. the `jj status` list) rather than Git-style uncommitted edits.

### Removed

## [0.15.0] - 2026-04-18

### Changed

- Toggle Developer Tools (⌘⌥I) now docks eruda as a 50vh bottom pane instead of a floating overlay.

### Added

- "Open User Claude Settings" / "Open Workspace Claude Settings" command palette entries open the respective `.claude/settings.json` in an Editor tab, prompting to create the workspace file if it doesn't exist yet. Both commands support open-in-split via ←/→ in the palette.
- File tree sidebar. A new activity bar (left of the resizable sidebar) toggles between Workspaces and Files views. The Files view renders a unified three-level tree — repository → workspace → files — with lazy directory loading, keyboard navigation, live filesystem watching while active, and persistence of expansion / cursor / scroll across reloads. Clicking a file reuses an existing matching tab when possible; otherwise markdown files open in a MarkdownViewer tab and everything else in an Editor tab.
- File tree Phase 2 polish: gitignored entries render at 50% opacity instead of being hidden, VCS status badges appear next to changed files (with a workspace-level roll-up dot), an inline fuzzy filter (Esc to clear), a reveal-active-file button, a right-click context menu (Open in Split, Reveal in Finder, Copy Path, Copy Relative Path), a hidden-files visibility toggle, and drag-to-pane / drag-to-terminal for file rows.

### Fixed

- Markdown viewer mouse-wheel scrolling now works on wheel mice. Wheel deltas reported in lines or pages are now scaled to pixels before being forwarded to the iframe, so each tick scrolls the expected distance instead of a few pixels.

### Changed

### Removed

## [0.14.0] - 2026-04-18

### Added

- Keychain-backed environment variables for the Pi coding agent. A new "Pi" tab in Settings lets you add, replace, and delete named secrets stored in the macOS Keychain; only the names are persisted to config. Pi inherits the resolved values on launch.
- Progress view detail panel now links to the Claude Code plan file (when one exists) for the workspace's first persisted Claude tab. Clicking jumps to the workspace and opens the plan in a MarkdownViewer tab.

### Fixed

- Progress-view Claude plan link could be permanently suppressed for sessions whose transcript slug hadn't been written yet when the first poll ran. Plan lookup no longer writes negative cache entries, and legacy ones self-heal on next read.
- Toggling Progress view (⌘5) no longer appears to wipe running programs in every tab. Progress view now overlays on top of an always-mounted workspace stack, so terminals and their scrollback survive the toggle.
- PR review now works on jj repos. Opening a PR for review no longer fails with `Revision '…@origin' doesn't exist`, and fork-based PRs open correctly.
- JJ workspaces whose names contain spaces or other special characters now appear in the sidebar. jj wraps such names in double quotes in its output; the parser now strips them before matching against the workspace directory.

### Changed

### Removed

## [0.13.2] - 2026-04-17

### Fixed

- VCS view state (scroll position, selected file, staged/partial diffs) now survives view-mode switches. Uses a lazy-first-mount + keep-alive strategy, so the view is only constructed after the user first visits VCS mode — startup and session resume pay no VCS cost.
- Terminal-driven tab updates (label, cwd, progress) now apply to terminals in background workspaces. Previously these events only landed on the currently-selected workspace's pane tree. Unchanged values short-circuit before any tree commit, so Claude streaming doesn't spam redundant updates.
- JJ description save: the log refresh after saving now uses the currently-active revset instead of a value captured when the callback was created.
- JJ Rebase, Bookmark, and Restore From dialogs no longer tear down and recreate their Escape-key listener on every parent render.
- PR detail fetcher: in-flight `getPRDetail` calls are cancelled when a row collapses, preventing setState-after-unmount and stale responses overwriting fresh state.
- Remote server Port input in Settings now clamps invalid values (`0`, negative, `>65535`) to `[1024, 65535]` instead of persisting them.
- New Workspace and Clone Repo dialogs can no longer be dismissed via Escape or backdrop click while an operation is in flight. Clone Repo also no longer wedges in the "Cloning..." state when the parent doesn't unmount synchronously on success.
- VCS view panel / file-list dividers no longer leak `mousemove` / `mouseup` listeners when the component unmounts mid-drag.
- History viewer debounced search now always invokes the current `loadSessions` callback; changing scope or provider during the debounce window no longer returns results for the old scope.
- Monaco in-editor Cmd+S binding now always calls the latest save handler (previously captured `isDirty` / `isSaving` at mount time).
- Markdown viewer now unwatches the correct file path when rapidly switching markdown files.
- Command palette ArrowLeft / ArrowRight (open in split pane) now operates on the currently selected item instead of the previously selected one.
- Scrollback autosave no longer leaks a `beforeunload` listener on each start/stop cycle.
- Rapid successive "Ask Claude about selection" calls now preserve all queued input instead of overwriting earlier entries for the same pending Claude tab.
- Custom script run dialog no longer leaks a subscription or fires `setState` on an unmounted component when dismissed before the script starts.
- Closing the last tab in the last pane now serializes the tree through the normal commit path.
- Monaco diff viewer now disposes its text models and editor on unmount, fixing a model-registry leak that grew unbounded during review sessions.
- Monaco editor link providers registered on mount are now disposed on unmount.
- Dragging a tab between panes no longer kills the PTY of the moved tab due to a read-before-write race on the pane tree.
- Terminal output ordering: guarded the gap-flush logic against a latent `NaN` edge case.
- Resolved-session-id updates now produce a new pane-tree reference (so Zustand selectors pick up the change); repeated events for the same value are a no-op.

### Changed

### Removed

## [0.13.1] - 2026-04-15

### Added

- Regression tests for PTY manager lifecycle edge cases in `src/bun/pty-manager.test.ts`, covering stale `onExit` callback handling across terminal ID reuse and cleanup of preallocated state when process spawn fails.
- Regression tests for remote terminal hub in `src/bun/remote-terminal-hub.test.ts`, covering stale-subscriber eviction on Bun send status codes (0/−1), send/close exceptions, rate-limited logging, and exit notification best-effort delivery.

### Fixed

- Session-management hardening in `src/bun/session-*`: Claude launch commands are now shell-quoted like Pi commands (fixing paths/args with spaces and preventing shell interpolation), Claude resume checks now gracefully handle missing `~/.claude/projects` without throwing, failed session-state writes keep the state marked dirty so autosave retries can succeed later, and Claude plan lookup now scans transcript files incrementally instead of loading entire JSONL files into memory.
- Tempest Remote terminal fan-out reliability in `src/bun/remote-terminal-hub.ts`: WebSocket broadcast/exit delivery now treats Bun `ws.send()` status codes (`0` dropped, `-1` backpressure) as failures instead of only handling thrown exceptions, proactively closes/removes stale subscribers after failed sends, avoids repeatedly retrying dead sockets on every PTY output frame, moves `ws.close()` out of the iteration body to prevent `detach()` re-entry during Set traversal, and logs stale-subscriber evictions at a rate-limited interval for observability.
- PTY lifecycle hardening in `src/bun/pty-manager.ts`: terminal IDs are now only fully cleaned up on the matching process `onExit` callback (instead of immediate `kill()` teardown), stale exit callbacks from older processes are ignored via process identity checks, duplicate `kill()` calls are suppressed while a terminal is terminating, create-while-terminating now returns a distinct "shutting down" error, and failed terminal creation now cleans up preallocated sequence counter state to avoid leaks.
- PR tooling hardening in `src/bun/pr` + `src/bun/hooks`: PR feedback channel routing now keys by full workspace path (URL-encoded) to avoid same-name workspace collisions across repos, PR review workspace creation now fetches PR heads via `refs/pull/<n>/head` into a dedicated local branch so fork-based PRs open reliably, resolved-thread filtering now considers up to 100 comments per thread instead of only the first, assigned-PR caching no longer gets stuck on a rejected in-flight promise, and assigned PR search now includes both `--review-requested=@me` and `--assignee=@me` results.
- MCP HTTP server hardening in `src/bun/mcp/mcp-http-server.ts`: workspace path segments are now validated to block traversal via encoded separators, JSON-RPC request parsing now rejects malformed/null payloads with `-32600 Invalid Request`, unknown methods now return proper JSON-RPC errors instead of transport-level failures, and batch requests are explicitly rejected instead of being partially processed.
- Markdown preview hardening in `src/bun/markdown`: file watching now observes parent directories so live reload survives atomic save/rename flows, markdown rendering now disallows raw input HTML to prevent script injection in previews, and fenced/indented code blocks now include `data-source-line` metadata for accurate "Ask Claude" citations.
- Main-process reliability hardening in `src/bun/index.ts`: PTY output/exit RPC sends are now guarded when the webview is unavailable during startup (post-ready failures are logged rather than silently swallowed), Claude session-file watching now auto-creates `~/.claude/sessions`, retries watcher startup after failures, and suppresses retry scheduling once shutdown has begun, and shutdown cleanup is now idempotent (single shared promise + `process.once` signal handlers) to prevent duplicate teardown work.
- Hardened Tempest Remote HTTP server security and robustness in `src/bun/http-server.ts`: removed dynamic inline-`onclick` string interpolation for repo/workspace/terminal values (replaced with `data-*` attributes + delegated click handlers), added strict JSON/body validation with `400` responses for malformed `/api/workspaces` requests, restricted query-string token auth to browser-only routes (`/`, `/terminal`, `/ws/terminals/*`) while keeping header-based auth for APIs, and bounded pending workspace prompt/mode queue growth via TTL pruning plus a max-entry cap.
- Hook/MCP reliability hardening in `src/bun/hooks`: MCP stdio framing now parses by byte length (fixing hangs on unicode payloads), SSE reconnect scheduling is deduplicated to avoid parallel duplicate event streams, and generated Claude hook commands now shell-escape hook/socket paths when they contain spaces.
- History parsing/search hardening: Claude tool-call `fullInput` now preserves nested JSON fields (fixing stripped nested `edits` payloads), ripgrep-backed history search now treats leading-dash queries as literals via `--` (so searches like `-n` work), and history metadata scanners now always close file descriptors even when reads fail.
- Hardened editor launch command construction to prevent shell interpolation issues: terminal editor commands now pass the editor binary and file arguments as positional parameters instead of string-interpolating quoted paths, and Neovim's "Open In" terminal command now passes the target directory positionally as well. This fixes failures on paths containing single quotes and closes shell-injection vectors from crafted file/workspace paths.
- AI Context timeline accuracy for VCS files: file matching now avoids basename substring collisions (e.g. `file.ts` no longer matches `file.tsx`), per-message tool calls now preserve the correct Edit/Write detail when multiple edits target the same file in one assistant message, and timeline entries are now ordered chronologically across sessions.
- Browser bookmark persistence is now robust under concurrent first-use access: bookmark loads are synchronized so parallel calls no longer see transient empty state or lose writes, and bookmark URL edits now preserve deduplication by rejecting updates that would duplicate another bookmark URL.
- Hardened config and migration startup behavior: config/repo-path JSON is now runtime-validated before use (with safe defaults for malformed data), migration markers are now written only after an error-free pass so failed copies can retry on next launch, and migration tests now exercise the real `runMigration()` flow directly.
- Usage tracking reliability in `src/bun/usage/usage-service.ts`: `--instances` project arrays are now fully aggregated across all returned entries (fixing undercounted multi-day/project totals), ccusage `stderr` is now consumed/logged on timeout and non-zero exits, and empty-cache failure responses are now marked stale so the UI can distinguish failed refreshes from fresh data.
- VCS reliability fixes in `src/bun/vcs`: git file-revert now fully restores staged-only tracked files (instead of leaving them as unstaged changes), and git/jj commit providers now invalidate cached binary paths when `config.gitPath` / `config.jjPath` changes so updated settings take effect without restarting.
- Workspace-manager hardening in `src/bun/workspace-manager.ts` + MCP plumbing: webpage preview storage is now keyed by workspace ID (preventing same-name cross-repo collisions during rename/archive cleanup), custom `scriptPath` execution now invokes zsh with the script as a file argument instead of `-c` command text, remote-repo discovery now resolves `git` via `PathResolver` with the login-shell PATH, and `removeRepo` now awaits repo-list persistence at the RPC boundary.

### Changed

### Removed

## [0.13.0] - 2026-04-14

### Added

- Tempest Remote can now attach to running terminals (shell and Claude Code) inside a workspace. Each workspace row on the remote dashboard gains a **Connect** button that opens a picker listing the workspace's live terminals; clicking one opens an xterm.js viewer in the browser that replays the cached scrollback and streams live PTY output over WebSocket. Gated by two new toggles in **Settings → Remote**: *Allow Terminal Connect* is a master switch that must be on for any remote terminal attach to work (it hides the Connect button and returns 403 from `/api/terminals`, `/ws/terminals/:id`, and `/terminal` when off), and *Allow Terminal Write* additionally lets remote viewers send keystrokes and resize events into the shared PTY. Both default to off, so out of the box the feature is fully disabled.
- Chat History viewer now supports both Claude Code and Pi sessions. A new Claude/Pi toggle in the viewer lists sessions from either provider (Pi reads `~/.pi/agent/sessions/*/*.jsonl`), with project-scope filtering keyed off the absolute `cwd` recorded in each Pi session header. The message stream also gains a "Resume in new tab" button that opens a new Claude or Pi tab pointed at the selected session — Claude via `--resume <sessionId>`, Pi via `--session <path>`. Backed by a shared `SessionHistoryProvider` interface and a `HistoryAggregator` so future features (e.g. VCS AI Context) can query both providers through one surface.
- Pi tabs now resume the previous session when Tempest restarts, matching Claude's behavior. A small Pi extension shipped with Tempest (`src/bun/hooks/pi-tempest-extension.ts`) reports the session file path on `session_start` over the existing hook Unix socket; Tempest persists the path in the saved pane tree and passes it back via `pi --session <path>` next time. Missing session files fall back to a fresh session.
- Sidebar repository collapse state now persists across restarts. Collapsing a repository in the sidebar is saved to session state, so previously collapsed repositories remain collapsed the next time Tempest starts.

### Fixed

- VCS view now correctly lists untracked files inside new directories. Previously a new file like `a/b.txt` appeared as just `a/` because `git status --porcelain=v2` collapses untracked directories by default — the row rendered with an empty filename and no diff when clicked. The status call now passes `--untracked-files=all` so each individual untracked file is reported and clickable.
- VCS view AI-tag indicators load much faster and no longer block the diff from appearing when a file is clicked. The pre-fetch is now scoped to the current worktree (via the session's encoded project path) instead of scanning every Claude session across every worktree, and parsed JSONL sessions plus their edited-file sets are cached in-memory keyed by file mtime so repeated lookups skip disk I/O and re-parsing.
- HistoryStore now prunes stale AI-context parse/edit cache entries for sessions that no longer exist, and bounds cache growth with LRU-style eviction to prevent unbounded memory usage in long-running app sessions.
- Restoring older session-state files no longer creates blank tabs from removed `diffViewer` pane tabs. Legacy unsupported tab kinds are now ignored during pane hydration.
- Updated user-facing copy to remove stale references to Diff View where VCS View is now the source of truth.
- Hardened Pi session-resume persistence: the bundled Pi extension now times out socket reporting if Tempest's hook socket is unresponsive, and pane-tree updates can request an immediate state flush so newly resolved Pi session paths are less likely to be lost on abrupt shutdown.
- Chat History now refreshes immediately when the selected workspace changes (not just when scope/provider changes), preventing stale "This Project" session lists after switching workspaces.
- Claude history search now strictly respects project scope: if a project-scoped search is requested without a resolved workspace/project path, it returns no results instead of falling back to searching all projects.

### Changed

- ⌘2 now opens VCS view (previously Diff View). ⌘4 no longer bound.

### Removed

- Diff View, superseded by VCS view which now has feature parity. The workspace view mode, pane tab type, `getDiff` RPC, diff parser/provider, and `DiffFile` shared type are all gone. Shared components (`AIContextPanel`, `InlineDiff`, `AIContextProvider`) moved out of `diff/` into new `ai-context/` folders since they're still used by VCS view.

## [0.12.0] - 2026-04-12

### Added

- New "Pi" tab type for launching the Pi coding agent. Available from the tab `+` menu, the workspace toolbar's New/Split dropdowns, and the command palette. Uses a new `piPath` / `piArgs` config and a `buildPiCommand` RPC that resolves the `pi` binary from PATH and runs it in a login shell.
- Browser URL bar now falls back to a Google search when the input doesn't look like a URL or host, instead of failing to navigate.
- Hovering over a workspace name in the sidebar now shows the full workspace path as a tooltip.
- "View PR in Browser" is now available in the command palette (previously only reachable via the PR button dropdown).
- Sidebar collapse/expand button in the view mode bar. Clicking toggles the left sidebar (equivalent to ⌘\ or the command palette's "Toggle Sidebar").
- "AI" badge in the VCS view file lists (git working changes, git scoped views, and jj revisions) marking files that Claude has edited in session history. Matches the indicator previously only available in the Diff View sidebar.

### Fixed

- Popups, dialogs, and command/file palettes now render correctly over browser panes without having to hide the whole browser. The browser stays visible behind the popup and clicks outside the popup dismiss it as expected. Uses the new `auto-mask` attribute on `<electrobun-webview>` from our Electrobun fork, which punches holes in the native WKWebView wherever host HTML overlays overlap it and routes pointer events through to the host when a modal-style wrapper is open.
- Traffic-light buttons (close/minimize/zoom) are now vertically centered inside the 40px top bar instead of being crammed into the top-left corner. Uses the new `setWindowButtonPosition` API exposed by our Electrobun fork.
- Markdown preview now scrolls with the mouse wheel. Previously only the arrow keys worked, because wheel events over the srcDoc iframe were not being forwarded to the sub-document by WKWebView. The wrapper now catches wheel events and scrolls the iframe's contentWindow manually.
- Pressing Enter inside the Open PR description textarea no longer submits the dialog; it now inserts a newline as expected. Enter still submits from the other fields.
- Clicking links with `target="_blank"` or `window.open(...)` inside a browser pane now navigates the current webview instead of being a silent no-op. Previously these clicks fired Electrobun's `new-window-open` event, which had no handler, so common links on Google results, news sites, etc. appeared dead.
- Usage footer cost for the day now matches `ccusage` output. The service was invoking ccusage with `-O` (offline pricing) between 3-hour online refreshes, but the bundled offline pricing table has incorrect rates for `claude-opus-4-6`, inflating the daily total by ~60% on cache-heavy days. Every fetch now uses live pricing.

### Changed

### Removed

## [0.11.1] - 2026-04-08

### Added

- Draft mode checkbox in Open PR dialog (checked by default)
- Browser DNS error page — when navigating to a hostname that can't be resolved, the browser pane now shows a styled error page instead of silently doing nothing.
- Uncommitted changes check when opening a PR in git repos — shows a dialog with changed files and options to commit, skip, or cancel

### Fixed

- Package scripts from the scripts dropdown now use the resolved login-shell PATH, fixing "command not found: bun" (exit 127) errors when running scripts on macOS.
- Progress view no longer offers to delete the "default" workspace
- Renamed "Archive Workspace" to "Delete Workspace" in the Progress view
- PR Review workspaces now properly run the repository's "Prepare workspace" script and propagate errors. Previously `startPRReview` silently dropped prepare-script errors from `createWorkspace`. The prepare script also now runs when reopening an existing PR workspace. Prepare-script error propagation is also fixed for regular workspace creation and the HTTP API.

### Changed

### Removed

## [0.11.0] - 2026-04-07

### Added

- Progress view (Cmd+5) — cross-workspace dashboard showing all workspaces grouped by lifecycle stage (Merged, Pull Request, In Development, New). Full-screen view with compact expandable rows, PR detail with review/check/comment status from GitHub, and quick navigation to workspace views.
- Light theme and Appearance settings tab — switch between dark and light modes via Settings → Appearance. Theme applies to all UI surfaces, terminal emulator, and Monaco editors, and persists across restarts.
- Selective package script management — "Manage Scripts" dialog now lists all detected package.json scripts with checkboxes, "Select All" and "Deselect All" buttons. Users can choose exactly which package scripts appear in the scripts dropdown.
- "Add Remote Repository" — clone a git or jj repo from a remote URL via the sidebar ellipsis menu or command palette. Supports Git and Jujutsu (with optional --colocate), auto-derives local path from URL, and adds the cloned repo to the sidebar on success.
- Rename workspace — right-click a non-default workspace and select "Rename..." to change its name. Works for both git (moves worktree) and jj (renames workspace + moves directory). Pane layout, selection, and all workspace state are preserved across the rename.

### Fixed

- Git workspace names are now derived from the directory name rather than the branch name, making workspace names independent of branches (consistent with how JJ workspaces already work)
- Open PR now correctly uses the workspace's current branch as the head branch for Git repos, instead of defaulting to "main"
- Open PR dialog now resolves the JJ bookmark from the current change (or parent if empty) instead of assuming the workspace name is the bookmark. Excludes main/master from auto-detection.
- Scripts dropdown no longer overflows the screen when a workspace has many package.json scripts. The dropdown now scrolls and "Manage Scripts" is always reachable.
- "Open In" dropdown now opens instantly — replaced per-binary shell spawning with PathResolver lookups and added a 30-second result cache
- Restore pane/tab focus when switching workspaces via sidebar
- PR Dashboard no longer floods stdout with `gh search failed` errors — assigned PRs are fetched once at startup and cached, with a manual refresh button

### Changed

- Unified Monaco editor theme ("Tempest") for both file editor and diff viewer, derived from the application's neutral-grey palette and accent colors so editors blend seamlessly with the rest of the UI
- Upgrade diff dependency to 8.0.3
- Renamed "Archive Workspace" to "Delete Workspace" in the workspace context menu

### Removed

## [0.10.0] - 2026-04-06

### Added

- "Open In" toolbar button — quickly open the current worktree in an external editor (Cursor, IntelliJ IDEA, Neovim, VS Code, Xcode, Zed), terminal (Alacritty, Apple Terminal, Ghostty, GNOME Terminal, iTerm2, Kitty, WezTerm), or file manager (Dolphin, Explorer, Finder, Nautilus). Automatically detects which apps are installed and shows them with icons in a dropdown, grouped by category.
- JJ VCS view: preset dropdown replacing raw revset input — "Since branch started" (range mode, default), "Recent Revisions" (single-revision mode), and "Custom revset" (manual entry)
- Branch health indicator in sidebar: the branch icon now shows green (up to date), yellow (needs rebase), or red (has conflicts) based on the branch's relationship to trunk. Works for both Git and JJ repos. Also replaced the branch icon SVG with a cleaner design.
- JJ VCS view: editable revset field below Revisions header (defaults to fork-point-based `heads(::@ & ::trunk())..@`) with aggregate file list and cumulative diffs across the full revision range — stable across `jj git fetch`
- "Restore From..." right-click context menu for JJ VCS file list — right-click any changed file and restore its content from another revision, with a live diff preview before confirming
- AI Context pane in Git VCS view — shows AI session history (messages, tool calls, timeline) for the selected file, matching the existing JJ view feature
- Git VCS View scope selection — view changes from any commit on the branch or all changes since main/master, in addition to the existing working tree changes view
- MCP `show_webpage` tool — Claude Code can now display HTML content (designs, mockups, diagrams) in a browser pane for visual discussions. Configurable via Settings > MCP Tools. Webpage previews persist across restarts and are cleaned up on workspace archive.
- "Revert Change" right-click context menu for Git VCS file list — right-click any uncommitted file (staged or unstaged) and choose "Revert Change" to discard modifications with a confirmation dialog. Handles modified, added, deleted, and untracked files.
- "Ask Claude" button in VCS View (both Git and JJ): select text in the Monaco diff viewer to ask Claude about it, matching existing Diff View functionality

### Fixed

- Disabled autocorrect, autocapitalize, and spellcheck on the command palette input

### Changed

- Consolidated all application data into `~/.config/tempest/` for cross-platform compatibility. Existing data is automatically migrated from `~/.tempest/` and `~/Library/Application Support/Tempest/`.
- AI Context Panel now renders Edit actions as inline unified diffs (red/green colored lines) instead of raw expandable parameters

### Removed

- Removed misleading ⌘1/⌘2/etc shortcut indicators from workspace sidebar rows (these shortcuts control view tabs, not workspace selection)

## [0.9.2] - 2026-04-05

### Added

- Add filesystem path browsing to the Open File dialog (Cmd+P) -- type an absolute path
  (`/etc/hosts`), tilde path (`~/bin`), or relative path (`./src`) to browse the filesystem
  directly. Selecting a directory drills into it; clearing the query reverts to project files.
- "Open Repo in Browser" command palette entry — opens the GitHub repo for the current workspace in a browser tab, navigating to the current branch if it has been pushed

### Fixed

- Fixed settings file proliferation in `~/.tempest/` — use content-hashed filenames instead of UUIDs, with startup cleanup of stale files
- Status indicators: only show "Working" for sessions that have received user input (`user_prompt`); 
  auto-resuming or initializing sessions stay Idle until the user actually types something
- Status indicators: `session_start` now maps to Idle instead of Working — Claude launching isn't active work
- Status indicators: unknown hook event types default to Idle instead of Working
- Status indicators: clear activity state when last Claude session ends instead of staying stuck on "Working"
- Status indicators: immediately clean stale PIDs on stop/idle events so transitions are instant
- Status indicators: sync activity state from backend on startup so webview reflects pre-existing sessions

## [0.9.1] - 2026-04-05

### Fixed

- Push initial Homebrew cask definition to the tap repo so `brew install --cask tempest` works

## [0.9.0] - 2026-04-05

### Added

- Accent line spanning the full window width below the view mode bar. Moved ViewModeBar to 
  App level so it sits above the sidebar/workspace split.
- Add HTTP server status indicator icon in the workspace toolbar — shows blue when the
  HTTP server is enabled, grey when disabled. Clicking opens the Remote settings tab.
- Auto-populate Scripts dropdown with scripts from package.json. Detects the package runner
  (bun/npm/yarn/pnpm) from lock files and runs scripts with the correct command. Refreshes
  on each dropdown open so mid-session edits to package.json are picked up.
- Add "Default Plan Mode" setting for HTTP-created workspaces — when enabled, new workspaces
  created via the HTTP remote control API start Claude in plan mode (`--permission-mode plan`).
  Configurable per-request via the `planMode` field or globally in Settings > Remote.
- Expanded terminal support to cover additional areas:
  - Add OSC 8 hyperlink support -- terminal apps can now emit clickable hyperlinks (used by GCC,
    cargo, gh CLI, and many other tools). Clicking opens in the system browser.
  - Add OSC 52 clipboard write support -- terminal apps like Neovim and tmux can now copy text to
    the system clipboard via escape sequences. Read/query is denied for security.
  - Add OSC 133 shell integration (FinalTerm protocol) -- tracks prompt and command boundaries.
    Use Cmd+Shift+Up/Down to jump between prompts in terminal scrollback.
  - Add focus event reporting (CSI ? 1004 h/l) -- apps like Neovim and tmux can now detect
    when the terminal gains or loses focus (e.g., auto-reload files on focus).
  - Add inline image support via @xterm/addon-image -- renders Sixel graphics, iTerm2 inline
    images (OSC 1337), and Kitty graphics protocol directly in the terminal.
  - Add desktop notification support (OSC 9, OSC 99) -- terminal apps can now trigger native
    macOS notifications for long-running builds, test completion, etc.
  - Add mouse pointer shape support (OSC 22) -- TUI apps can now change the cursor appearance
    (e.g., hand pointer on clickable elements).
  - Add VS Code shell integration (OSC 633) -- captures command text and CWD from VS Code's
    shell integration protocol. Deduplicates with OSC 133 prompt markers.
- Add documentation section to the website with a keyboard shortcuts reference page
- Add HTTP Remote Control Server -- an optional HTTP server that allows Tempest to be controlled
  remotely. Features bearer token authentication, configurable port, a web dashboard showing
  repos/workspaces with live status indicators, and the ability to create new workspaces with
  an initial Claude prompt. Configurable via a new "Remote" tab in Settings with enable toggle,
  listen address (with network interface selection), port, token generation, URL copy, and QR code.
- Add DMG distribution -- releases now include a polished DMG installer with drag-to-Applications
  in addition to the existing ZIP archive. Both are code-signed and notarized.
- Add Homebrew Cask support -- install via `brew tap MattFlower/recipes && brew install --cask tempest`.
  The tap is automatically updated on each release.

### Fixed

- Show error in the Remote Server settings UI and title bar icon when the HTTP server fails to
  start (e.g., port already in use) instead of silently failing with the status still showing
  as enabled. The icon turns red on error, and the settings panel displays the error message.
- Disable autocorrect and autocapitalize on workspace name input in the web dashboard
- Fix terminal process being killed when dragging a tab between panes
- Fix input becoming blocked after dragging tabs quickly between panes
- Include dotfiles and dot directories in Cmd+P file picker results

### Changed

### Removed

## [0.8.0] - 2026-04-04

### Added

- Add "Open Current Plan" command to the command palette, which finds and opens the Claude Code
  plan file for the focused Claude session in the built-in markdown viewer.
- Full Rewrite in Electrobun and Typescript, achieving parity (from what I can tell, at least)
- Introduce Monaco Editor as a built-in editor for those that don't love Neovim as much as I do
- Add dedicated markdown viewer
- Add workspace settings dialog which allows "Prepare Workspace" and "Archive Workspace" scripts
  to be run whenever a workspace is created or archived.
- For spec-driven development, add the ability to highlight text and "Ask Claude", automatically
  pasting in a reference into Claude Code to make the review process more interactive.
- VCS View -- providing similar capabilities to Diff View while also providing the ability to
  add VCS operations.
- Diff View and VCS View both have the same "Ask Claude" functionality.
- Add "Custom Scripts" -- you define parameters and a script that are run with a button.
- Add "PRs Assigned to Me" widget in Dashboard
- Capture Scrollback for terminals periodically and on shutdown -- when Tempest is started back
  up, it will be easier to see what you were working on before.
- Added ability to drag tabs to reorder panes, relocate to another pane, or drag into a new pane.

### Fixed

- Much better Claude session management -- filesystem watches immediately pick up the session
  ids for Claude sessions.

### Changed

### Removed

- Removed CEF support, as it made the distributions very large. Maybe that will come back later
  at some point.

## [0.7.10]

This was the last version of the private source Swift version of Tempest. Henceforth, this version
will be known as Tempest 1. Swift was great -- the UI may always be just a little bit better.

Seems how I don't plan to share this version with anyone else, here are the features that were the
foundation of Tempest.

### Added

- Claude Code use that is 100% legit and works with Claude Max subscriptions. My aim is to
  always remain 100% in the good graces of Anthropic.
- Add Workspaces or Archive Workspaces seamlessly, each having a separate visual space to use
  Claude, open Terminals, or open Browsers.
- Workspaces support both Git and [Jujutsu](https://jj-vcs.dev).
- "Diff View" allows you to see the changes in the most recent jj change or git commit or all
  changes since the "trunk".
- "AI Context" in Diff View provides context for the changes, linking additions, changes, or
  deletions in version control to the associated change conversions in claude.
- Multiple Panes in the main body of the application, each can contain Terminals, Claude Code,
  Browser, or Chat History
- Workspace-specific bookmarks, making it easy to link directly to places like your Github
  project, CI build, and the port your browser uses. No additional navigation needed.
- The beginnings of session storage -- Claude sessions attempt to be restored and browser tabs
  retain the urls they are looking at.
- Add "Command" menu (Cmd+Shift+p). Not only can you press enter on some tools to open in the
  current tab, but you can also use the left or right buttons to open to either side.
- Add "Open File" command (Cmd+p) that opens a Neovim in a new tab, pointing at a file.
- Ability to Open a new PR based on your local changes
- Ability to Open the current PR for your git branch / jj bookmark in the browser.
- A status indicator for each workspace indicating whether Claude is idle, working, or waiting
  for input from the user.

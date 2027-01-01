# Terminals, agents and herdr-core

How a terminal gets from a program's output to the screen, who owns it, and
how the app, the `tempest` command line and the hook helper each learn what
an agent is doing. Read this before changing `tempest-term`, `tempest-hc`,
`tempest-control`, `tempest-hook` or `app_view/agents.rs`.

## Who owns a terminal

Terminals are hosted by **herdr-core** (`hc`), a separate daemon, so that
they outlive the app. The app is one client of it among several:

| Client | Crate | What it does |
|---|---|---|
| The app | `tempest-app` through `tempest-term::hosted` | Starts terminals for tabs, attaches to the ones on screen, follows events |
| `tempest` (CLI and `tempest mcp`) | `tempest-cli` over `tempest-control` | Launches agents, sends to them, reads them, waits for them |
| `tempest-hook` | `tempest-hook` | Run by an agent's hooks; reports its status and session id |
| `tempest-companion` | `tempest-companion` | Off by default. Serves paired phones the companion API (`docs/companion-api.md`) over TLS: worktrees, agents and their status, events, reading and answering agents, starting agents and making worktrees (through `tempest-control`), and live terminal streams (a watch-only attach, typing into a shell only if Settings → Phone allows it). Sends notifications through the user's iCloud, when a phone turned them on. Run by launchd once Settings → Phone turns it on (see below) |

There is no server inside the app and no socket of the app's own
(PLAN.md, Phase 4). Everything they need to share is in herdr-core:
the terminal's screen and history, its status, and its **labels**.

`TEMPEST_NO_DAEMON=1` runs without herdr-core: terminals are then local
PTYs (`tempest-term`'s `LocalPty`) and end with the app.

### The phone daemon's lifecycle

Easy to get wrong, because it is the one client that runs on its own:

- **launchd runs it, not the app.** Settings → Phone registers the bundle's
  `Contents/Library/LaunchAgents/<label>.plist` with `SMAppService`
  (`native::login_item`); off unregisters it, which also stops it. Whether
  it is on is the registration itself: nothing in `config.json`.
- **It never gets Tempest's environment.** launchd starts it with no
  `TEMPEST_CONFIG_DIR` or `TEMPEST_HC_SESSION`, so it always uses its
  channel's data directory and session (`tempest_core::companion::launchd_paths`),
  even when the app was started on a scratch directory. The app reads the
  daemon's files from there too.
- **Channels never cross.** Label, port and directory come from the
  compiled channel: stable `com.tempest.app.companion`, port 7419,
  `~/.config/tempest`, session `tempest`; dev `com.tempest.app.dev.companion`,
  port 7420, `~/.config/tempest3-dev`, session `tempest3-dev`. A dev build
  only ever registers, restarts or probes its own.
- **The app learns its state from outside only**: the registration,
  `launchctl print`, `companion/state.json` and `companion.log` in the data
  directory, and `GET /v1/hello` on loopback. There is no channel into it.
- **After an update** the app, at startup, restarts it
  (`launchctl kickstart -k`) when `/v1/hello` reports another version or
  the bundle's `tempest-companion` is newer than the run in `state.json`.
  When launchd cannot start the one in the bundle (it moved, or its signing
  name changed, and launchd pins that name at registration), the app
  registers it again instead, at startup and after the switch is turned on,
  and only if it is on (`docs/companion-api.md`, "After an update").
- **The app tells it things only by writing files** in
  `<data dir>/companion/` (`tempest_core::companion::store`), which the
  daemon reads twice a second: `settings.json` (port, local network,
  Tailscale), `pairing.json` (the hash of the code in the QR code),
  `pairing-decision.json` (Allow or Deny) and `phones.json` (removing a
  phone, under `flock`). The daemon answers in `state.json`. Do not add a
  socket, a signal or a request for this.
- **TLS only, and nobody gets in without pairing**: not loopback, not the
  app, not a test. `probe_hello` pins `tls-cert.der`. There is no token;
  a test that needs the API pairs a key (`tests/common/mod.rs`).
- **Every app-side write is skipped when `live` is false**
  (`AppView::phone_write`): the folder is the user's real one, whatever
  scratch directory a test or a smoke run uses.
- `tempest companion status` shows all of this with Tempest closed.
- An ad hoc signed bundle can register it (tried on macOS 27.2). A run
  from `target/release` cannot: it has no bundle, so the page says so.

## Sessions

A herdr-core *session* is one set of terminals with its own socket.
`tempest_hc::session_name()` picks it:

1. `TEMPEST_HC_SESSION`, if set.
2. Otherwise, if `TEMPEST_CONFIG_DIR` names a directory other than the
   usual `~/.config/tempest3-dev`: `tempest3-<hash of the real path>`. Two
   data directories never share terminals, so `tempest sessions stop --all`
   in one cannot end the other's.
3. Otherwise `tempest3-dev`, or `tempest` in a released build (`CHANNEL=stable
   scripts/bundle.sh`, which also moves the data directory to `~/.config/tempest`).

Every terminal is started with `TEMPEST_CONFIG_DIR` and
`TEMPEST_HC_SESSION` in its environment, so the `tempest` command line run
inside it finds the same data and the same terminals.

The command line connects to the core of the terminal it runs in
(`HC_TERMINAL_SOCKET`) only when that is the session it would pick anyway,
or when neither `TEMPEST_HC_SESSION` nor `TEMPEST_CONFIG_DIR` is set (a
terminal on an SSH host, where those are not given). So a scratch session
named for a test run, from inside a Tempest tab, is that session and not
the tab's. `sessions stop --all` never stops the terminal it was run from.

## Labels

`crates/tempest-hc/src/labels.rs` is the list. They are what Tempest knows
about a terminal beyond what the core tracks, and because the core keeps
them they survive the app. The ones to know:

- `tempest` = `1`: one of ours. `tempest.terminal`: the id a tab refers to it
  by, which for an agent is also its agent id (`TEMPEST_AGENT_ID` inside it).
- `tempest.workspace`, `tempest.kind`: the worktree it belongs to and what it
  is. The first keeps the name from before worktrees were called that, so
  terminals already running stay where they were.
- `tempest.session`, `tempest.transcript`: the agent's own session id and
  transcript, set by the hook helper, used to resume and by the history.
- `tempest.seen`: the turn the user last looked at (drives "finished, unseen").
- `tempest.notify-on-complete`: `0` suppresses turn-completion notifications, sounds, OSC 9/99 notifications, and completion counts on the Dock and Attention badges (permission prompts still notify). Absent or any other value keeps normal notifications.
- `tempest.show`: a page an agent asked to be shown (a counter, a colon, a file).
- `tempest.titled`: when the terminal's agent last gave a worktree a title. A
  nudge only: see "Worktree titles" below.
- `tempest.archive`, `tempest.archive-answer`: the terminal's agent asks for its
  worktree to be archived, and what the app said: see "An agent archiving its
  worktree" below.
- `tempest.status`, `tempest.status-at`: see "Status" below.

## Worktree titles

A worktree's name is a directory name, usually its branch's, and often says
little. Its title is what the sidebar calls it instead: a few words from the
user (the row's menu, Rename…) or from an agent (`set_worktree_title`, the
`title` of `create_worktree`, `tempest worktree title`).

- Titles live in `worktree-titles.json` in the data directory, by worktree
  path (`tempest-core/src/worktree_titles.rs`). The app and every agent's
  `tempest` write it and cannot reach each other, so each change reads the
  file afresh and writes it whole, holding `worktree-titles.lock` from the
  read to the write.
- `WorktreeManager` puts the title on every `Worktree` it lists
  (`Worktree::title`, and `label()` for "title, or else name"), moves it when
  the directory is renamed and drops it when the worktree is archived.
  `check_for_worktree_changes` counts a changed title as a change, which is
  how the sidebar's 15-second refresh picks up one made elsewhere.
- So that an agent's title shows at once, `set_worktree_title` also sets
  `tempest.titled` on the caller's terminal; the app refreshes the worktrees
  when that label changes. Without a terminal of Tempest's (the command line
  run elsewhere) the refresh above is what notices.
- Each title records who gave it. An agent's never replaces the user's: the
  tool answers `changed: false` with a note. Anything that comes through
  `tempest mcp` counts as an agent's; from the command line, a caller with
  `TEMPEST_AGENT_ID` does, and anyone else is the user. MCP decides it, not
  the variable, because Codex starts its MCP servers with almost none of
  its own environment (so a Codex agent's title also gets no
  `tempest.titled` nudge and shows at the next refresh).
- A title left at a path by a worktree removed outside Tempest is cleared
  when a worktree is next created or moved there.
- Agents are asked to title their worktree in the MCP server's instructions
  (`TITLE_INSTRUCTIONS` in `tempest-control/src/mcp.rs`), which is the only
  standing text Tempest gives every agent kind. Not on SSH hosts, whose
  folders are not managed worktrees, and not with agent control switched off.
- The title is for people. `TEMPEST_WORKTREE_NAME`, `--worktree` matching and
  the companion API still go by the name.
- Claude's terminal title (OSC 0/2) was considered as a source and not used:
  it reaches the app only while the terminal is on screen (a hidden hosted
  terminal has no emulator), it belongs to a tab rather than a worktree, and
  the other agents do not set one.

## An agent archiving its worktree

`archive_worktree` (MCP only) archives the worktree its caller works in, and no
other. Unlike `create_worktree` it needs the app open, because only the app knows
of scripts in the Run pane (local ones are not in herdr-core) and of editors with
unsaved changes, and because archiving takes what it shows with it.

- The tool sets `tempest.archive` on its own terminal to an `ArchiveRequest`
  (`tempest_core::archive_request`), waits up to 20 seconds for a
  `tempest.archive-answer` naming the same request, and then clears both, unless
  another call has written its own there since. A terminal that ends while waiting
  counts as "archiving".
- The app (`app_view/fan_out.rs`, `archive_asked`) looks in the background, then
  decides and starts archiving in one update on the main thread, and answers after.
  **Do not put a wait between the deciding and the archiving**: a tab that got busy
  meanwhile would be ended without a word.
- **Nothing is archived until what is in the way is confirmed.** Busy tabs need
  `confirm_busy`: an agent working, waiting for an answer or reporting nothing
  (`service::busy_doing`), a program or a script in a shell, a running script, an
  editor with unsaved changes. Uncommitted changes need `discard_changes`, and so
  does a worktree whose changes could not be looked up (`changes_unknown` in the
  answer says why) and one with a submodule's commits (`submodule_commits`). One answer names them all, and confirming one says nothing of the
  other. The asking terminal is never counted.
- **A confirmation counts only for what an answer told the same terminal**
  (`ArchiveReport`, kept in `AppCore::archives_told`). Given on a first call it
  counts for nothing: the answer names what is in the way, as it does without. With
  nothing in the way there is nothing to confirm, and the worktree is archived.
  - Busy tabs are told apart by the ID of their terminal (an editor's by its tab),
    not by what they are doing, which changes all the time. One that got busy since
    was never told of, so it is asked about, alone. Those an answer had no room for
    (it lists 20) come in later ones. Changes are not told apart: more of them, once
    it was told that there are some, are covered.
  - It lasts 5 minutes (`REPORT_LIFETIME`) from the last answer. What was confirmed
    in time counts for the next call too, though the answer in between left it out:
    were each to age on its own, a user slow to answer could be asked about one after
    the other for ever.
  - **Only an answer that was read counts.** The tool takes `tempest.archive-answer`
    off the terminal once it has read it, and leaves it there when it gave up or lost
    herdr-core first. An answer still there at the next request was therefore never
    read, and the app tells everything again. Do not clear one that was not read.
  - The app keeps one report for each terminal, made anew with every answer: what that
    answer named, and what was confirmed then and is still in the way. A tab that was
    idle at the last answer is not in it, nor are changes if there were none. After a
    refusal there is no report. It is gone too when the app quits, which then tells
    once more.
- **A label outlives an app that never saw it.** A request therefore lapses after 15
  seconds, less than its asker waits: once the agent has been told that nothing was
  archived, nothing will be. It is also ignored when the label no longer holds it by
  the time the app has looked at the tabs, and when its answer is already there: an
  app started again has forgotten that it said no.
- **Changes that turn up after the answer stop the archive** unless losing changes
  was confirmed (`ArchiveReport::confirms_loss`): `discard_changes` where the agent
  was told of none counts for nothing here either. The agent is gone by then, so a notice tells the user:
  see "What archiving may delete" below.
- A request is found in `labels` events and in every listing of the terminals, which
  is how one made while the app was starting or cut off is heard.
- The caller's terminal is found by `HC_TERMINAL_ID`, then by `TEMPEST_AGENT_ID`,
  then by process ancestry, which is what finds a Codex agent's (its MCP servers
  get neither variable).
- **Which worktree a terminal is in is what its tab says**, in an open tree or in the
  saved session, and only without a tab what its label says. A renamed worktree's
  terminals keep the label with the old path, which a new worktree may have by now.
  A tab in a host's folder says nothing of a terminal here that has its id.
- Afterwards the app ends every terminal of the worktree by its address.
  `forget_worktree` ends only those with a tab, and looks for them by the
  worktree's path now, so it misses those of a worktree not shown since the app
  started and of a renamed one. Ending by terminal id would also end another
  worktree's terminal with the same id.
- The branch is always kept. The repository's own folder and a worktree that holds
  others are refused, whatever is confirmed.
- **On an SSH host** the same tool, labels and answers are used: herdr-core carries
  the labels between the two cores. What differs is in `ssh-hosts.md`, "An agent
  archiving its worktree there".

## What archiving may delete

The repository's archive script runs after the look for uncommitted changes, and it
or a program that is still ending can write files. So every way in (the dialogs,
`archive_worktree`, automatic archiving) says what may be lost with an `UnsavedWork`
(`tempest_core::worktree`), and `archive_worktree_deleting_branch` goes by it **after
the script, right before the removal**. `Discard` is only for what somebody was told
of (the dialog's warning, its checkbox, a confirmed `discard_changes`), and says
separately whether that was uncommitted changes and a submodule's commits. All of them
look for both before anything is ended.

- **The tabs are ended before the script runs**, so that nothing is at work in the
  folder during the last look. A worktree that is then kept gets them back from the
  saved session (`set_worktree_aside`, `put_worktree_back`), in the windows that show
  it, as after a restart of the app. While a dialog asks, they wait for the answer.
  So they do when the dialog's window is closed. What could not be made again, or not
  after the app was quit while the dialog asked, is not dropped until the worktree is
  gone (`forget_for_good`): the sign-ins of its agents' browser, where it was moved
  to, and pull request comments that wait for an agent to connect.
  Its pull request monitor is resumed with the drafts that were not sent. How posting
  one ended is noted on the paused monitor (`finish_pr_monitor_draft`).
- **Unsaved edits in the built-in editor are the one thing that cannot be given back**,
  so nothing is begun while there are any: the dialogs refuse, and automatic archiving
  is put off. An agent can confirm the tab as busy (`confirm_busy`), which ends it.
- The tabs of its detached windows are only in `set_aside` meanwhile, so
  `snapshot_windows_for_persistence` takes them from there: the app can be quit.
- **A removal that fails may still have removed the worktree**: Git and Jujutsu drop it
  even if its directory cannot be deleted. If it was listed before and is not after, it
  is archived, with a warning about what is left (`ArchivedWorktree::leftover`).
- With a dialog open, the changes are looked for once more before the tabs are ended:
  the user may have had it open for long.
- **The script runs once per archive** (`ArchiveScript::Skip`). Confirming in the
  dialog, which remembers that it has run, goes on from the last look. So does
  automatic archiving when it is tried again: the script would only write the same
  files again. Closing the dialog ends the archive, and the next one runs it.
- **Automatic archiving is tried again after a late stop**, once
  (`auto_archive_ended`). The watch ends only when the archive has, and until then it
  is put off as for a busy agent: nothing is begun while the first look finds
  something in the way. Both looks are the same one (`work_to_lose`), or what stopped
  it the first time could go unseen before the second. A second late stop ends the
  watch, or tabs could be ended and brought back at every poll. Which of this has
  happened is not saved: an app started again begins anew.
- **"Uncommitted" is not the test for a pull request that is done.** In Jujutsu its
  changes can be the working-copy commit itself. Automatic archiving passes
  `UnsavedWork::KeepIf` with `watch::archive_blocker`, which also finds commits that
  are not in the pull request. Files that no commit has, such as ones too large for
  Jujutsu to take in, are looked for besides, but first: each look takes the files as
  they are into the working-copy commit, so the last one has to be the one checked.
- **A worktree that was made inside the one being archived keeps it**, whatever was
  confirmed: the script, or a command still running, can make one after the app has
  looked (`kept_for_nested`, which goes by the app's list). `git status` says nothing
  of it in a folder that is ignored, such as `.claude/worktrees`. So
  `refuse_if_it_holds_others` asks the VCS of every open repository, asking the
  worktree's own repository last (as a nested worktree made while other repositories
  are asked most likely belongs to it). `commit_archive_worktree_with_policy` passes
  this check into `archive_clean_worktree_before` / `archive_worktree_checked_before`
  so it runs immediately before each destructive removal step: before Git's unforced
  removal, again right before the forced removal in `archive_clean_worktree` after the
  submodule scan, and in Jujutsu both before `jj workspace forget` and again before
  deleting the folder (keeping the folder and reporting it in `leftover` if a nested
  worktree appeared during `jj workspace forget`). It also asks once after the script,
  before changes are looked for: in a folder that is not ignored the worktree would be
  taken for uncommitted changes, and the user asked to discard them. Trying again from
  the dialog skips the script (`NotArchived::HoldsOthers`), which could make the
  worktree again. Jujutsu's own list has to be used for this (`all_worktree_paths`):
  the sidebar shows only workspaces where Tempest makes them. Jujutsu before 0.40
  cannot say where the others are, so they are not found there.
- Git removes no worktree with submodules in it unless forced. `archive_clean_worktree`
  first looks for changes, and for a submodule with commits or stashes of its own
  (`has_commits_only_in_submodules`): its repository is deleted with the worktree, and
  `git status` says nothing of them. It then lets Git try unforced, and forces it only after
  that has failed and a second look for both has found nothing new, for changes last, as a
  file can be saved while it looks for commits. When it was agreed to
  lose the commits but no changes (`Removal::CleanButCommits`, on hosts
  `HostRemoval::WithCommits`), only changes are looked for, but those again too: that is no
  leave to force it past a file written since. What is written between that look and the
  removal is still lost, as it is when Git looks itself: no command of its does both at once.
  **Any repository in the worktree counts, not only submodules**: one that a commit took
  out stays in its folder. In a folder that is ignored, Git deletes it unforced and without
  a word, so nothing may rely on Git refusing: `archive_worktree_checked` looks before every
  unforced removal, and so does every question, also without uncommitted changes. All that is
  ignored is searched, however deep, with `git ls-files --others --ignored`, which names a
  repository as a folder and does not go into it. That goes through `target/` and
  `node_modules` too (a third of a second for 150,000 files), so do not look while the
  manager is locked if you can help it. No folder is left out as a cache: `venv/src` has
  checkouts that people commit in. A scratch repository with commits is therefore asked
  about, which loses nothing.
  A commit on no remote branch may still have come from the remote, as with a
  submodule kept at a tag. The submodule's log of its `HEAD` tells (`HeadLog`): only
  what was made there counts, and without a whole log the commit it is on and all tagged ones do.
  Git drops old entries from the middle and the end of a log too, so one is whole only
  if each entry starts where the one before it ended, and the last ends at the commit
  the worktree is on. In a reftable repository git does not print where one started, and
  a log older than `gc.reflogExpireUnreachable`, but at most 30 days, is not whole.
  If nothing is found, but a log cannot be read or has a line that is not as git writes
  it, or a worktree of the submodule lost its `HEAD`, the answer is an error, not "none".
  So it is in a reftable repository on a branch without a commit that was on others
  before: git does not show its log.
  Two entries of a log file can have run together in one line, and the second can have
  lost its start. A line that ends like an entry without a message is damage, unless it
  can be the subject of a commit and the next line starts where it ended. So is one with a
  tab after what looks like that end, which git writes in no message. Where it passes for
  a subject, its commit counts as one that was left without a branch.
  Not noticed in a log file: a tagged commit, if all entries from leaving a commit to
  coming back to it were dropped.
  "Keep this one" leaves a worktree with submodules alone (`Removal::Unforced`), unless
  losing its uncommitted changes or the commits in it was confirmed. The dialog names both
  at once, and asks again about what turns up later.
  On hosts the same goes for "Keep this one" and for deleting a worktree
  (`ssh-hosts.md`, "Removing").
- **A branch is deleted only where it was seen** (`BranchAt`, `VcsProvider::delete_branch`):
  a commit made after the look is on the branch and nowhere else. From a dialog that is
  where it was when the dialog opened. With `UnsavedWork::KeepIf` it is read again
  right **before** the check, never after: a commit made between the two then counts
  as one the check did not see. Git compares and deletes in one step
  (`git update-ref -d`), so what `git branch -D` does besides is done by hand. Jujutsu
  compares the change, as the commit is made anew with every edit, and in two steps:
  the commits of a forgotten bookmark stay in the repository.
- `git status` is asked with `UNCOMMITTED_STATUS`, which overrides settings that hide
  untracked files or changes in submodules.

## From output to paint

Rule 2 of CLAUDE.md, in detail:

1. A **reader thread** (the PTY's, or herdr-core's attachment stream) feeds
   bytes to the emulator (`alacritty_terminal`) behind a lock.
2. It sets a flag and sends **one** `TerminalEvent::Wakeup` however much
   arrived; the flag is cleared when a snapshot is taken.
3. The view is notified; during **paint** it calls `Terminal::snapshot()`,
   which copies out runs of text, backgrounds and the cursor.

Nothing about output is computed on the main thread before paint. A hosted
terminal that is not on screen has no emulator at all: its view is dropped
and the core repaints it (with up to 5,000 lines of history) when it is
shown again. `--bench-echo --background N` measures this.

## Status

An agent's hooks run `tempest-hook <event> <agent>`. It writes **OSC 7501**
to `/dev/tty`; herdr-core reads that from the terminal's output and keeps
the status (`idle`, `working`, `done`, `blocked`, `error`), raising events
and counting a *turn* each time the status leaves `working`.

Where `/dev/tty` cannot be opened (some sandboxes), the helper instead sets
the labels `tempest.status` (`state` or `state:kind`) and
`tempest.status-at` (milliseconds). Readers use
`HcTerminal::reported_state()`, which takes whichever of the two is later.
The app also counts a turn itself when a status that arrived this way
leaves `working`, since the core never saw it.

Readers: `app_view/agents.rs` (`Hosted`, the activity dots, the Attention
list, notifications) and `tempest-control::service` (`agent list`,
`agent wait`).

## Launching an agent

`tempest-core::agents::AgentLauncher` builds the command for Claude, Codex,
Pi and Antigravity: resume flags, hook configuration, and Tempest's MCP
server (`tempest mcp`, a child of the agent). Both the app and
`tempest-control` use it, so an agent launched from the command line is the
same as one launched from a tab; the app adopts a terminal it did not start
when it sees it in herdr-core's events.

Keys for Pi, Codex and Antigravity (Settings, Environment) are named in
`config.json` and kept in the Keychain (service `AGENT_ENV_SERVICE`; on
Linux the Secret Service, through `secret-tool`). They
reach the agent in its environment, never on a command line, together with
`TEMPEST_AGENT_ENV_NAMES` listing them. The `tempest` binary removes those
names from its own environment before doing anything, so a prepare script
or `git` it starts does not inherit them.

## Things that bite

- **Calls to herdr-core block.** Make them on a background executor. Writing
  to an attached terminal does not wait.
- **A dropped `HcClient` must close its socket**: the reader thread holds the
  connection's state, so `HcClient` carries a separate handle whose drop
  shuts the socket down.
- **`hc server status` starts a server.** To be rid of a scratch session's
  core, use `hc server stop` and do not ask for its status afterwards.
- **Sending to an agent** goes through the core, which knows how to type
  into a terminal without trampling a person's unsent draft. The inbox
  (`tempest-control::inbox`) is a file per agent, locked across processes
  for the read-modify-write.
- **`terminal.send` always presses Enter.** To put text in an agent's
  prompt without sending it (the browser pick's ⇧Enter), use
  `Control::paste`: it attaches, reads bracketed paste mode from the
  repaint, and writes one bracketed paste. Writing raw bytes with
  newlines would submit at the first newline. The repaint begins by
  resetting every mode (`?2004l` and the rest) and only then sets the live
  ones, so read the *last* setting. A program that has just started may
  not have asked for bracketed paste yet.
- **The app sends to agents through `tempest-control`** (the browser
  pick, `app_view/browser.rs`), with a `Control` made on a background
  thread over the session host's client. Tests swap in a stand-in through
  `AppView::pick_post`, so no test types into a real terminal.

# Issue trackers: Linear and ptrack

ptrack is a self-hosted issue tracker whose `/graphql` speaks the part of
Linear's API that Tempest uses. Both are served by `tempest-linear`; the names
of its types (`LinearClient`, `LinearRepoConfig`, `linear_auto.rs`) are from
when Linear was the only one. `IssueTracker` says which is meant, and
`PerTracker<T>` holds one of something for each.

## Which tracker is meant

An identifier says nothing about where it is from: both can have a `TEM-9`,
and ptrack can hold issues imported from Linear with the same UUIDs.

- **An issue Tempest already knows** carries its `IssueSource` in
  `issue-links.json`, `linear-pending-launches.json` and every claim
  (`Ticket` in `linear_auto.rs`, which in ptrack also has the server: one used
  before can have had the same identifiers). Everything done to it later (Done on
  archive, a rollback) uses that tracker and *that tracker's* settings,
  whatever the repository has chosen since. A record without a source is from
  Linear.
- **Typed text** goes through `parse_any_issue_target`. A `linear:` or
  `ptrack:` prefix or an address decides. An identifier alone is in the
  repository's chosen tracker; without a choice, in the one that is
  connected, and in Linear if both or neither are (`provider::tracker_of`,
  which reads the Keychain: not on the main thread). In New Worktree it is in
  the tab's tracker.
- **Automatic pickup** follows `RepoSettings::auto_pickup()`, the only place
  that combines the choice with a tracker's settings. There is one choice
  (`issueTracker`), not two switches, so that both cannot be on.
  `choose_tracker` also turns the other's off, so switching back starts
  nothing by itself. A repository with `linear` settings and no `issueTracker`
  is on Linear, and nothing is written until something is chosen.
- **Pickup can be stopped for all repositories** in two ways, which
  `AppCore::auto_pickup_paused` combines; ask that, not either of them. The
  switch in the title bar and in Settings is for both trackers and is kept
  (`autoPickupDisabled` in `config.json`). Pause in Settings is for one tracker
  and ends with the app. `sync_auto_pickup_pauses` runs whenever either changes:
  it tells the polls under way, which look before they turn to a ticket, again
  right before they claim it, and last in the claim itself
  (`ClaimOutcome::Stopped`): right before each request that could be the first
  to change the ticket is sent, so after its lookups, after a sign-in had to be
  renewed, and after Claude's connector turned out unable to add the claim's
  attachment. Through Claude, that is before Tempest gets ready to start
  `claude` (an error there would roll back a claim that changed nothing), right
  before it is started, and again before it is started without a flag it
  refused; what Claude has been asked cannot be taken back. It also checks at
  once what may be picked up again. A ticket already claimed still gets its
  worktree and agent, with the switch off also after a restart
  (`may_have_pending_launches`), and agents at work are left to it.
- A repository does not take a ticket whose identifier it is already working
  on, from either tracker: after a move from one to the other it is most
  likely a copy.

## Tickets for one operating system

A ticket labelled `macos`, `linux` or `windows` (`HostOs`, in any case; several
mean any of them) is only taken where that runs. This concerns automatic pickup
only: a worktree someone asks for is made where they asked.

- **What a machine runs is never configured.** This Mac knows; a host says so
  when its helpers are probed (`HostHelpersStatus::os`, from `uname`, or from
  PowerShell where there is no `/bin/sh`), whether or not helpers are installed. `ticket_hosts` starts from what the app has on
  record (`core.host_helpers`) and asks a host that has none, or whose name
  leads to another machine by now.
- **Here while this Mac has room, or on a host when busy.** Tickets without
  such a label, and any that name this Mac's system, stay here while this Mac
  is under its `placement` limits (`placement::place_here_if_free`, which
  measures no host and holds a reservation on this Mac so several tickets in
  one poll count each other). A Jujutsu repository without a `.git` folder always
  stays here; one with it is placed as a Git one
  (`SourceRepo::can_have_host_worktrees`), and its agent on a host is told to use
  git (`PromptSettings::prompt`; "Jujutsu repositories" in `ssh-hosts.md`). Once this
  Mac is over its limits—and always for tickets whose labels exclude this Mac's
  system—pickup looks for a host that is connected, takes new worktrees
  (`takesWork`, the user's consent to clone and work there), is not ruled out by
  the repository's settings (`RepoSettings::automatic_hosts`; "Placement" in
  `ssh-hosts.md`), runs an allowed
  system (this Mac's own system when the ticket has no system label, or any
  system its labels name), has the agent where a launch would find it
  (`host_agent_probe_argv`: starting one that is missing would succeed and
  leave a claimed ticket to nobody; `windows_agent::find_argv` on Windows,
  which needs Git for Windows as well: `ssh-hosts.md`) and is not busy
  (`placement::place_on_host`). One where the repository cannot be
  had is passed over for the rest of the poll and the next is tried; once making
  the worktree has begun, no other is (and no fallback to this Mac is made
  either, as the worktree may already exist there). So whatever can be known to
  be wrong with a clone, such as a remembered one that is now a worktree of
  another checkout, is looked for before that (`TicketHosts::checkout_on`),
  which also confirms from `machine.list` that the host's name still leads to
  the chosen machine and refuses to touch the host when that cannot be
  confirmed or the name no longer leads to any machine.
  For a ticket that can run here, if no host can take it in `place` or before
  worktree creation has begun in `make` (`NotMade::BeforeStart`), it runs here
  instead, holding a reservation, rather than waiting or failing. A remembered clone has
  to have this repository's remote or the one on record in `hosts.json`
  (`probe_same_clone`), as another project can have been put at its path. The
  second is for a clone linked on purpose that has another remote: with none on
  record its link is taken at its word, and the first ticket records its remote.
  Only making a worktree there changes that record, by New Worktree or for a
  ticket: finding a worktree does not say that the clone is the same
  (`HostFolders::add_repo`, `find_clone`). So one worktree made on a host the
  user chose, in a clone whose remote was changed, is how they say it is still
  the right one. Where Tempest chose the host, as this Mac is busy, nobody said
  so: New Worktree and `tempest worktree create` then ask the same of the clone,
  and make nothing in one that fails; what is on record stays
  (`host_worktree_started`). What was accepted goes to `start_worktree`
  (`StartHostWorktree::accepted`), which makes nothing if the folder is anything
  else by then (`ssh-hosts.md`, "Making one").
  If the ticket gets no worktree, the error has what went wrong on each host
  tried, not only the last: the first one's is often what someone has to fix.
  Further lines of an error are indented (`listed_errors`), as what a program
  said there could pass for another host's. A clone that is another local
  repository's (same remote) is not used: its worktrees count against that
  repository's limit and follow its settings. Nor is a host that would have to
  clone from an address that looks like it has a token in it
  (`TicketHosts::clone_on`; "Tokens in a remote's address" in `ssh-hosts.md`).
- **Otherwise nothing is claimed** (for tickets whose labels exclude this Mac's
  system). The ticket stays as it is for another Tempest
  or a later poll, the tickets after it are still taken, and
  `RepoPickupStatus::waiting` says why in Settings, also when it is the
  repository's settings that leave no host: they are set to **This Mac only**, or
  none of the hosts selected there will do. When those are only full, it names the
  hosts of the right system that the settings leave out
  (`TicketHosts::why_no_room`). A host that takes new worktrees but did not
  answer when asked what it runs may be the one that is needed, so it is named
  for that, before it is said that no host will do. So is herdr-core, if it did not
  list the hosts, or listed one that could be the one and that this version
  cannot read, or whose connection state is missing or not one it knows
  (`candidates_in`, `Machine::connection`). A host can take a while to say what it
  runs, so herdr-core is asked again after each, until its answer has no connected
  host that was not asked yet. That last answer is the one that counts
  (`TicketHosts::place`): a host that connected meanwhile is asked too, and one
  that was lost is neither chosen nor blamed. The label is checked again on
  the claimed issue (`TicketTarget::suits`, which accepts a ticket without
  system labels placed on a host), which is given back if it changed.
- **A worktree on a host is a ticket's like any other**: its `ssh://` path is the
  key in `issue-links.json` and `linear-pending-launches.json`, and it counts
  against the repository's limit (`worktrees_on_hosts`). Whether it still exists
  is what `HostFolders` says, never `Path::exists`. Its link goes when it is
  deleted, when its host's git no longer lists it, or with the host.
- **It is made without the manager's lock**, since a first clone can take
  minutes. Nothing holds the repository's place meanwhile, and a worktree made
  by hand does not ask about the limit. So once the worktree is there, and
  before its prepare script runs, `TicketHosts::make` asks again whether
  anything is in the way (the limit, or work on the same ticket) and links the
  ticket, both under one hold of the lock. If something is, the worktree is
  removed and the ticket treated as if it had been found before; the clone
  stays for the next one. If its agent cannot be started it is taken back,
  unless an agent turns out to run there: the answer can be lost with the line.
  A launch left over from an earlier run goes ahead only if the folder is still
  this repository's (`TicketHosts::find`): in a clone of its remote as it is now
  or as it was when the worktree was made (`hostRemote`, a fingerprint: an
  address can hold a token). Elsewhere a clone the sidebar links to the
  repository is its clone whatever its remote is, but another project can have
  been put at that path since, so no agent is started there without one of those
  remotes (`not_to_start_in`). Ports, case and whose home a path over ssh starts
  in count there (`same_endpoint`), as they do not where a clone is linked
  (`same_remote`). A clone with no remote it can be known by has to have the
  commit the worktree was made at (`hostCommit`, its full name). All of it is
  asked again right before the agent is started (`launch_in_host_worktree`), as
  preparing that takes a while, and before a prompt too long for a Windows
  command line is saved in a file there. An agent that already runs there is
  left alone, and its worktree listed. The launch is kept
  while the host, or git there or here, cannot say, and the user is told when it
  is given up, unless the folder is simply gone.
- **Its claim is on record before cloning or making its worktree.** Before
  claiming a ticket, pickup records it in `linear-pending-claims.json`
  (`PendingLinearClaim`, mode `0600`), updating the record with the claimed
  issue, any clone Tempest is about to make on an SSH host
  (`MakeProgress::before_clone`, storing only `remoteFingerprint` and `RemoteId`
  digests, never remote URLs or tokens), and any worktree whose creation is
  about to start (`before_worktree`, both locally and on a host, right before
  `git worktree add`). If Tempest cannot write the claim record (e.g. a full
  disk), it stops before claiming or cloning. Once `PendingLinearLaunch::record_new`
  succeeds, the claim record is dropped; if Tempest quits in between, recovery
  sees the pending launch and drops the stale claim without touching the
  worktree or ticket. If Tempest quits earlier (during claim verification, image
  download, host clone, fetch, or `git worktree add`), the next run settles the
  interrupted claim—both at the start of a repository's poll and via
  `settle_interrupted_claims` when pickup is disabled, paused, at capacity, or
  the repository was removed—removing any unrecorded worktree (verifying no live
  agent, matching clone identity, and matching branch, without running
  `archive_script` locally), adopting any finished host clone into `hosts.json`
  (`AppCore::keep_adopted_clone`, clearing it from the claim record only after
  `hosts.json` saves), and returning the ticket via
  `LinearClient::release_interrupted_claim` only if it still carries our claim
  and no other live worktree is linked to it. If a host is unreachable at
  startup, the ticket is still returned immediately while host clone adoption
  and worktree cleanup stay on record (`ticketSettled: true`) until the host
  reconnects.
- **Its launch is on record before it is prepared (on a host or on this Mac).**
  A prepare script can take minutes, and a Tempest that ends meanwhile must not
  leave a ticket In Progress with no agent, nor a new clone that nothing lists.
  So `TicketHosts::make_recording` skips `start_worktree`'s redundant worktree
  listing (`StartHostWorktree::skip_list`) and returns the worktree linked and
  not prepared, and local pickup calls `create_worktree_from_issue_with_options`
  with `PreparePolicy::Defer` (also deferring local Jujutsu bookmark creation
  until preparation finishes so a script that runs `jj new` receives the
  bookmark on the new `@`). Pickup records the launch as `unprepared`
  (`PendingLinearLaunch::record_new`) before running the prepare script
  (`TicketHosts::prepare` on a host, `prepare_here` off `WorktreeManager`'s lock
  on this Mac) and listing the host clone (`list_again`: the script can have
  changed the branch). The next run **runs the script again**, as the repository
  has it by then, and tells the user so; an agent in a half prepared worktree
  would fail in ways nobody is there to explain. It asks right before whether
  the worktree is still the repository's (`not_to_start_at` on a host,
  `is_worktree_at` locally). On a host, the one that was cut off is not still at
  work: herdr-core ends a program on a host, and what it started, once the
  client that asked for it is gone or the line is lost (tried with `hc` 0.1.22).
  On this Mac, `prepare_worktree_exclusive` runs the script in its own process
  group holding an exclusive `flock` (`linear-prepare-locks/`), so the next run
  stops any cut-off process group and waits for the lock before running it
  again. No agent is started before the script was run: if the line is lost
  meanwhile or an earlier local script cannot be stopped, the launch fails as
  one that could not be started does, and stays on record as `unprepared` unless
  the worktree could be taken back. One that ran and failed, or took too long,
  has been run: the user is told (`prepareWarning`, on record until the agent is
  started, without the sign-ins in addresses the script printed) and the agent
  starts, as when a worktree is made by hand.
- **The record of a launch on a host outlives the launch**: it goes
  once the worktree and its clone are in the saved `hosts.json`
  (`AppCore::keep_on_host`). A Tempest that ended before then lists them from the
  record, whether or not pickup is still on (`list_started_launches`), and starts
  no second agent. A clone made for the ticket is on the record by its path
  (`hostNewClone`), so that it is still saved as Tempest's own (`managed`): only
  while it is there with the remote it had, as the user can have moved it or put
  another there. One already saved as `managed` stops being that when it is saved
  again and has another remote than the one on record, or none
  (`HostFolders::saw_remote`). Nothing looks in between, so look at the remote
  again before going by `managed`. That a launch did not make its clone says
  nothing about who did. That the agent was started is noted by taking a file away
  (`linear-unstarted-launches/`), since a full disk would not let a record be
  written again. If there is no removable mark (a launch that could not be
  recorded before starting, an unreachable marks folder, or an older record),
  `PendingLinearLaunch::note_started` writes it directly as `started: true` so
  the worktree still stays on record until `hosts.json` is saved, falling back
  to dropping the record only if that write fails too.
- **A clone made for a ticket is saved when it is made**
  (`AppCore::keep_made_clone`), not with the worktree. It stays on the host when
  the worktree cannot be made or is taken back, and no launch is on record then:
  the next pickup would find it there and take it for the user's.
  One that Tempest made and the user has deleted there is cloned again, by New
  Worktree too (`usable_clone`), even if another is on record: that one can be
  another repository's. Nothing is cloned to a place while a worktree of a clone
  that was there still is (`place_to_clone`): the new clone's git would not list
  it, and `sync_host_repos` would let go of it as gone. Which clone a worktree is
  of is what its `.git` file says, not the record.
- **A worktree on record counts before it is listed**, in the first poll after
  a restart and for as long as its host is out of reach: against its
  repository's limit, and its ticket as taken for every repository
  (`TicketHosts::count_launches`). It stops when the launch is given up, or when
  nothing would find out that the worktree is gone: its repository was removed,
  or its agent has yet to start and pickup is off there. A poll
  reads the records before it looks at which worktrees are listed, as a record
  goes once its worktree is; the other way round one could be missed.
- **The numbers shown count it too** (`AppCore::taken_ticket_places`: "Auto 1/2"
  in the sidebar, "1/2 active" in Settings), by the same rule (`is_seen_to`).
  They are drawn from `LaunchesOnRecord`, a copy in memory, as the records are on
  disk. It is read at startup, with the issue links every `SIDEBAR_REFRESH`, on
  `refresh_worktrees` and `sync_host_repos`, at the end of a poll, and when
  `list_started_launches` drops a record. A poll does not go by this copy: it
  can be a few seconds old.
- **No agent tab is added while an unstarted launch stays on record.** When
  pickup cannot start a ticket's agent and cannot take the worktree back either,
  it leaves the launch on record without adding an unstarted agent tab, so a
  later check that resumes it does not leave a second agent tab beside the first
  (only a launch that could not be written to disk still seeds a tab with the
  prompt, as nothing will resume it). Opening a worktree whose unstarted launch
  is on record (`LaunchesOnRecord::has_unstarted`, covering both local and host
  launches) opens a shell instead of the configured default agent, so it does
  not start an unprompted agent that recovery would count as the ticket's.
- **A reading of the disk can come in late**, after a link was added or removed.
  `IssueLinks` and `PrCheckouts` (`WorktreeLinks<T>` in `worktree_links.rs`) are
  the copies in memory of `issue-links.json` and `pr-checkouts.json`. A change
  is made there as of when it was on disk (`linked_at`, `link_moved_at`,
  `unlinked_at`, and `pr_checkout_at`, `pr_checkout_moved_at`,
  `pr_checkout_unlinked_at`), and not at all if it could not be saved. What was
  read or changed later stays, and `show` leaves the paths changed since a
  reading was begun as they are. `remove` only hides a link ahead of that, as
  when a worktree is set aside to be archived.
- **What pickup needs of the hosts is `TicketHosts`**, which knows nothing of the
  app's state; `AppCore::ticket_hosts` (`core.rs`) hands it over.
- Deleting it from the sidebar moves the ticket to Done (`finish_issue`, shared
  with Archive). A merged pull request does not delete it, as it does a local one
  with that option on.

## What went wrong in a check

A check has its own error, if something ended it (`check_error`), and one for
each ticket that failed. If two things go wrong with a ticket, as when something
is left on a host and the tracker does not take the ticket back, they are one
error (`failed_in_giving_way`).

**What is shown** is `RepoPickupStatus::error_text`: what ended the last check,
and why each ticket in `skipped` is. A ticket that failed is skipped for
`FAILURE_COOLDOWN`, five minutes, and its error stays for exactly as long: the
list that says which tickets to pass over is the one that is shown. Settings and
the title bar's tooltip have all of it, and the title bar and the sidebar are red
while there is any (`has_errors`), so they never point to a page with no error on
it, and a ticket that keeps failing does not have them change color every minute.

A ticket is skipped no longer, and its error goes, before the time is up when

- its agent runs after all, or the worktree that waited for one is gone
  (`PollOutcome::settled`). A launch that is given up is neither: its error stays;
- the repository has a worktree for it other than the one it failed with
  (`is_begun_in`): someone began it by hand;
- it was available and a later check does not find it so (`note_available`):
  someone took or changed it in the tracker. It was if it failed before anything
  was changed there, if it was given back and its status put back
  (`FailedTicket::available`), or if a check found it since. Otherwise that it is
  not available says nothing, as it may still be claimed, and that is just what
  the error is about. A tracker that does not give the ID of a ticket's status
  leaves nothing to put back, and that is no error in the rollback
  (`restorable`);
- someone chooses Check Now or changes the repository's settings.

**The notice** has the first three and names the other tickets that failed: every
one is named, since a launch that is given up is not heard of again. It stays
until it is dismissed or another takes its place, so it is only shown when an
error is new or something was picked up. A launch that cannot be resumed is tried
in every check, and would otherwise put a notice about itself alone over one that
has more. New is what the check before did not have (`last_errors`), and not what
is not shown yet: a ticket that fails again once its five minutes are over is told
of again, though its error can have been the same all along. `stop_skipping` forgets skipped and given-up tickets (`!retry_each_check`) from
`last_errors` as well (unless `check_error` or another still-skipped ticket
carries the same error), leaving retryable pending launches (`retry_each_check`)
in `last_errors` since they are retried on every check rather than skipped;
failure cooldowns use a sleep-inclusive monotonic clock (`CooldownClock`), and
holding back at the global agent limit clears `last_errors` like any other check
that had no errors, so this still holds when no check ran while the ticket was
skipped.

## What differs in ptrack

- **The address is part of the sign-in** (`Credentials::Ptrack`), http or
  https on any port. The key is only ever sent to that address: an issue
  address on another server is refused before anything is sent. In Settings a
  typed key stays beside the address it was typed for
  (`show_ptrack_address`), never beside the one a reload fills in.
- **Work on an issue stays on one server.** The sign-in is read again for each
  request and can be another server's by then, with an issue of the same
  identifier or UUID. `LinearClient`'s operations of several requests hold on
  to the server they began on (`on_connected_server`); what follows from an
  issue read before uses `on_server_of(url)`. A request for another server than
  the connected one is refused before it is sent.
- **Issue addresses are rewritten** to the connected address
  (`ptrack::set_issue_urls`). ptrack makes them from the request, and an
  archived worktree's ticket is only moved if its server
  (`LinkedIssue::workspace`) is still the one connected.
- **API keys only**: no OAuth, no Claude connector. Permissions are checked
  before anything else, so `connect_ptrack` finds out whether a key may write
  with an update to an issue that does not exist. A refusal for want of a
  permission comes with HTTP 200 (`Answer::Forbidden`) and does not mean the
  sign-in ran out.
- Emails are empty and the organization is always "ptrack", so the server's
  address is shown where Linear's workspace is.
- **No GitHub integration**: a merged pull request closes nothing. Prompts and
  pull request descriptions say `ptrack: TEM-9`, never `Closes TEM-9`, which
  Linear's own integration could act on. Tempest moves the ticket when the
  worktree is archived.
- Agents can use ptrack's MCP server (`<address>/mcp`) with a key the user
  gives them. Tempest never hands over its own.

## Labels

Both trackers give 50 of an issue's labels unless asked for more, and what is
done with a ticket can depend on any one of them.

- **Do not ask for more of them in a search.** Linear refuses a query over
  10,000 points, and a list in an issue counts for every issue asked for: 100
  issues with 100 labels each is over. The first page says whether there are
  more, and `read_all_labels` asks for those by issue.
- **Labels that cannot all be read are an error**, never a shorter list: a poll
  fails, and a ticket being claimed is given back.
- An issue returned by a change of status (`StateTransition`) has the first page
  only. One from `claim_issue_for_worktree` has them all, as they are after it
  moved.

## The key in answers

A server can repeat the key it was asked with, in an error or in an issue.
`LinearClient::ask` takes it out of the whole answer, data included
(`Answer::without_secret`, matching as written, lowercase, and uppercase),
before anything reads it, so a message may quote any field of an issue. Send a
new kind of request through `ask` (or `query`) and that holds for it too. What
Claude's connector returns is cleaned the same way in `call_claude`, and what
the token endpoint says about a sign-in it refused in `oauth::read_tokens`,
which is told what was sent.

What Tempest saved itself before answers were cleaned (a worktree's
`LinkedIssue`, whose identifier came from one, or a waiting launch in
`linear-pending-launches.json`, whose `issueLabel`, `issueTitle`, `prompt`,
`prepareWarning`, `imagesWarning` and `imagesOf` did) may still hold the key.
Text that names an issue from a saved link or a saved launch goes through
`LinearClient::without_secret` (or `without_secret_folded` for warnings already
folded with `one_line`), which takes out any kept key—including shorter
self-hosted ptrack keys, as written, lowercase, and uppercase—without
refreshing it: `finish_issue`, `update_issue_state_to_done`,
`fetch_with_warning` (for both saved and connected ptrack addresses, and
refusing non-identifier saved links when connected through Claude), and
automatic pickup's messages, warnings and prompts (`PendingLinearLaunch::failed`,
`shown_error`, `hide_worktree_in`, `shown_prompt`, `shown_prepare_warning`,
`prepare`, `save_images`, `get_images_again`, `list_started_launches` and
`RecoveredLaunch`, plus `list_again` and worktree creation notices) do, using
the record's own tracker and before uppercasing or `one_line`, and for the
workspace in a link's address too. `prepare` and `save_images` redact
`prepareWarning`, `imagesWarning`, and rebuilt prompts before writing them to
disk so rotating keys later cannot disclose an earlier key. Waiting launches
saved after answers are cleaned record `answersCleaned: true`; older launches
without it are given up cleanly instead of resuming an agent with `[REDACTED]`
or refetching `imagesOf`, and leave only a short alphabetic bare identifier
(`TEM-9`, never an 8+ character alphanumeric team prefix) for `issueLabel` even
after a key rotation or switch to Claude. If the sign-in cannot be read (a
locked Keychain), or there is none any more, `without_secret` leaves nothing
but an identifier alone, such as `TEM-9`. A worktree can be named after such an
identifier, in small letters and cut off, so `finish_issue`,
`PendingLinearLaunch::shown_error`, and `PendingLinearLaunch::shown_prompt`
leave its name/path out if a piece of the key is in it (`is_secret_in_name`),
or if that cannot be told.

A secret can come back broken up: with a color code in it, over two lines, or
with other line endings. `redact.rs` looks for it with any of that in the middle.
It can also come back encoded: as JSON (`\n` for a line break), or as the
sign-in's form had it (`%2B`), which `redact_sent_in_form` looks for too. Those
are found in a decoded `View` that knows where in the text it is from.

- **Never clean the text first.** Escape sequences are stripped in more than one
  way (`strip_terminal_escapes`, `sanitize_terminal_text`), and each can join a
  secret that was split, or take a piece of one so that the rest is not found.
  Something new that strips text can join one too: add it to the test in
  `redact.rs` that goes through them.
- **Find everything, then take it out together.** Taking out one secret first
  can hide the next: a password `ear` is part of the word `Bearer`.
- **Leave the rest of the message alone.** It is read for what went wrong: an
  issue is missing if the error says `not found`. So a secret under eight
  characters is not looked for over two lines, and what comes on the line after
  `Bearer` is only taken out if it looks like a token.

## Images

An agent cannot open an image from an issue's text: both trackers want a
sign-in, and ptrack's addresses (`/images/ID`) do not name the server. So every
place that makes a prompt from an issue does three things:

1. `LinearClient::download_images`, **before** the worktree is made. Connected
   through Claude, Linear's connector signs each address for five minutes
   instead, and a prepare script can take longer.
2. `DownloadedImages::save`, into `.tempest/issue-images` in the worktree. All
   agents may read there without asking. The folder has a `.gitignore` of `*`,
   so nothing is committed, and it goes with the worktree. Only this user can
   read it, and nothing already there is written over: where that name is taken
   the folder is `issue-images-2`, and so on up to 9.
3. `SavedImages` into `issue_agent_prompt` or `auto_pickup_agent_prompt`, and its
   `warning` to the user.

- **Only the tracker's own files are fetched** (`file_address`): the sign-in goes
  along, and Tempest does not ask for whatever address an issue names. Images
  elsewhere on the web stay links in the text.
- **Images are given as `@path`.** Mistral Vibe, whose tool for reading files
  does not take images, attaches those to the prompt; Claude, Codex, Pi and
  Antigravity open the path. Vibe refuses a whole prompt with more than 8
  attachments or one over 7.5 MiB, so the rest (Tempest stops at 7 MiB) are
  plain paths. Vibe cannot look at those, so for it
  (`AgentKind::sees_attached_images_only`) they are saved but count as images
  the agent did not get, and both it and the user are told.
- **One image can have several addresses**, which differ in their query: a
  signature that expired, say. Up to three are tried until one works.
- **Two forms of image** are read: Markdown (parsed, so an example in a code
  block is not one), and the `<linear-image>` element with JSON in it that
  Linear's connector returns.
- GitHub issues are not covered: they do not go through `tempest-linear`.
- **On a host** the images are sent over herdr-core instead
  (`tempest-control::host_images`), into the same folder of the worktree there.
- **Automatic pickup records the launch before it saves them**, too
  (`PendingLinearLaunch::record_new`, then `save_images`): on a host they take several calls
  each, and a Tempest that ends meanwhile must not leave a ticket In Progress
  with no agent. The prompt on record says the images are missing until they are
  there, and `imagesOf` says whose they are. The next run reads the ticket again
  (the addresses can have expired), saves them in a new folder, since the host
  can still be writing in the old one, and makes the prompt anew. Right before
  it saves them it asks again whether the worktree is still the ticket's. If the
  host cannot be asked, `imagesOf` stays for the next try. If the ticket
  cannot be read, or fewer of its comments than the prompt on record has
  (`comments`), the agent starts with that prompt and the user is told. What the
  user is to hear of the images is on record too (`imagesWarning`), for when
  Tempest ends once more before the agent is started.
- **A launch that cannot be recorded is not begun**, on a full disk say: nothing
  would start its agent if Tempest ended. Its worktree is taken back and its
  ticket given back before it is prepared on a host or an image is copied. If the
  worktree cannot be taken back, the agent is started at once without running a
  host prepare script or copying images, and both it and the user are told what
  was skipped. Either way the poll takes no other ticket, whose launch could not
  be recorded either. On a host the launch
  is only recorded as unstarted with its mark in `linear-unstarted-launches/`,
  and nothing later adds an unstarted record that is not there
  (`PendingLinearLaunch::record`). Once its agent has actually started,
  `PendingLinearLaunch::note_started` records it as `started: true` (without
  needing a mark) so a quit before `hosts.json` is saved does not lose the
  worktree from the sidebar. Updating `linear-pending-launches.json` reads it
  strictly (`read_pending_launches_unlocked`): only a missing file counts as
  empty, so an unreadable file or invalid JSON refuses the write instead of
  replacing waiting launches, and individual entries this version cannot read
  are preserved verbatim across writes instead of being dropped. Later writes
  may fail: what is on record then still says that the images are to be got, or
  the script to be run.

## Testing

`FakeLinear::start()` and `FakeLinear::start_ptrack()` are in-process servers
that share issues, claims and statuses; the second checks permissions and
serves ptrack's addresses. `add_file` gives either an image to serve.
`app_view/ptrack.rs` has both connected with the same `TEM-9` in each. App tests
never touch the Keychain: give `core.trackers` a client over a `MemoryStore`. In
a smoke run set `TEMPEST_KEYCHAIN_SERVICE` (ptrack's item is that name with
`-ptrack`).

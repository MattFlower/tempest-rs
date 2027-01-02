# SSH hosts

Terminals and agents on another machine, reached with ssh. Read
`terminals-and-agents.md` first: a host is one of herdr-core's `machine`s,
and a terminal there is an ordinary hosted terminal whose address is
`machine/t7`.

## Who does what

| Part | Where | Does |
| --- | --- | --- |
| herdr-core (`hc`) | external | Dials the machine over ssh (the user's own `ssh`, config, agent, jump hosts), runs a core there, lists its terminals among ours, carries attach streams, redials when the line drops, resumes a stream that was open. |
| `tempest-hc` | `Machine`, `machines`, `add_machine`, `connect_machine`, `remove_machine`, `exec`, `exec_argv`, `file_read`, `file_read_range`, `file_write`, `RunParams::on` | The API calls. `add_machine_via` reaches a machine through a command instead of ssh; the tests use it. |
| `tempest-term::hosted` | `OpenSpec::machine`, `await_machine`, `waiting_line` | A terminal for a machine waits until herdr-core has a line to it before it looks for, or starts, its program. |
| `tempest-core::hosts` | host paths, `HostFolders` / `HostSettings` (`hosts.json`), `ssh_config_hosts`, `login_line`, `host_agent_command`, `remote_editor_command`, `posix_cksum`, POSIX listing/stat/pre-save/create/delete/git-toplevel/agent-prep scripts and parsers | Everything that needs no UI and no core. |
| `tempest-core::host_helpers` | `HostTarget`, `HostHelperPaths`, `HostHelpersStatus`, `PROBE_HOST_HELPERS_SCRIPT`, `resolve_helper_binaries` (local copy / verified release download + SHA-256), chunked staging scripts, remote session-id and `SHOW` label validators | Finding, verifying, and staging `tempest` and `tempest-hook` for remote hosts. |
| `tempest-core::vcs::git_changes` | `GitHost`, `LocalGit`, `GitChanges::on_host` | Backend-neutral Git operations shared between local worktrees and hosts. |
| `tempest-app/src/host_fs.rs` | `HostFs`, `RemoteGit`, `probe_host_helpers`, `install_host_helpers`, `fetch_remote_mcp_page`, `prepare_host_agent_launch` | Remote directory listing, symlink-safe create/delete, paged `file.read`/`file.write` with pre-save checksum checks, stat polling, Git execution, helper installation, and host agent preparation over `HcClient` (rebindable across core reconnects). |
| `tempest-app/src/app_view/hosts.rs` | sidebar section, toolbar, helper banner, dialogs, Settings page (helpers, opt-in Keychain toggle, which hosts take new worktrees and the busy limits), `host_terminal_for` | The app's side. |

Tempest keeps no list of machines: herdr-core's is the list (`machine.list`,
asked every three seconds). Tempest keeps only the folders the user added on
them and the repositories those turned out to be, in `hosts.json` beside
the settings.

An answer without a list in it is an error, like no answer: it does not say that
there are no machines. A machine in it that this version cannot read, or whose
name is blank, does not keep the others from being used, so `machines` leaves it
out. Where it matters that a machine is not there, ask with `machine_list`, which
says what was left out, and look it up with `MachineList::named`: one left out
without a name may be any machine that is not there.

## A folder on a host is a worktree

Its path is `ssh://<machine>/<absolute path there>` wherever a worktree
path is used: the pane trees, saved session state, terminal labels. The
machine part is herdr-core's name for the machine, which Tempest chooses
when it adds one (`machine_name_for`: a-z, 0-9, `-`, `_`, at most 32, never
shaped like a terminal's address) and never renames. The name is also kept
free of any machine that folders are still kept for, so that old folders
never come to mean a new machine.

On the host Tempest uses an hc session of its own, `tempest-<client id>`
(`HostFolders::remote_session`; the id is made once and kept in
`hosts.json`). Another Tempest logging in to the same account has another,
so neither sees nor ends the other's terminals.

Host worktrees are not in `AppView::worktrees` and have no local repository
(one may have a repository on its host: see the next section).
Code that looks a worktree up there finds nothing, which is what keeps
local-only features away from them; `refused_on_host` turns the commands
that are still local-only (`LOCAL_ONLY`: Check Out Pull Request for
Review, Change Review, fan-out, Replace in Files, workspace Claude settings) into a notice. If you
add a command that reads local-only state for the worktree, add it to that
list.

`SessionStateStore::load` drops saved worktrees whose directory is gone; a
host path is exempt, and goes when the folder is removed
(`forget_worktree`).

## Repositories and worktrees on a host

A folder on a host that is the top of a Git working copy is kept as a
repository: `HostRepo` in `hosts.json` (`repos`), named by its main
checkout, and its working copies are ordinary host folders whose `repo`
field names it. Everything above still holds for them: they are worktrees
with `ssh://` paths, in no `AppView::worktrees`, with no local repository.

| Part | Where | Does |
| --- | --- | --- |
| `tempest-core::hosts` | `HostRepo`, `HostFolder::{repo, branch}`, `HostListing`, `HostFolders::{add_repo, sync_worktrees, add_listed, hand_over, worktrees_of, repos_linked_to, remove_repo, takes_work}` | The model. `sync_worktrees` makes the kept folders those git lists. |
| `tempest-core::host_worktrees` | `HostRunner`, `probe_repo`, `list_worktrees`, `list_again`, `is_there`, `ensure_clone`, `create_worktree`, `remove_worktree`, `run_prepare_script`, `start_worktree`, `normalize_remote_url` | What git is asked on the machine. No UI and no herdr-core: the tests' runner runs the same calls here, against real repositories in a scratch home. |
| `tempest-core::placement` | `PlacementConfig` (`config.json`'s `placement`, and a host's own in `hosts.json`'s `hostSettings.<host>.placement`), `MachineLoad`, `choose`, `Snapshot`, `place` / `place_here_if_free` / `attach` / `release` / `counted` (the reservations in `placement-reservations.json`) | When a machine is busy, which host gets the work, and remembering placements until they show up in the measurements. Pure apart from the reservations file. |
| `tempest-control::placement` | `snapshot`, `count_agents`, `host_load`, `candidate_hosts`, `place_new_worktree`, `parse_want`, `ReservationGuard`, `HcRunner` | Measuring against herdr-core: this Mac's `getloadavg`, each host's `LOAD_SCRIPT`, Tempest's agent terminals on each machine. Shared by the dialog, `create_worktree` and fan-out. |
| `tempest-control::host_launch` | `prepare_host_agent_launch(_with, _unsaved)`, `probe_host_helpers` | Preparing an agent's command on a host (helpers, hooks, MCP, Keychain only where allowed). The app re-exports it from `host_fs`; `Control::launch_on_machine` uses it for agents the command line starts in host worktrees from this Mac. |
| `tempest-app/src/app_view/host_repos.rs` | `HcRunner`, `PlaceState`, `host_worktree_request`, `start_host_worktree`, `sync_host_repos`, `remove_host_worktree`, `remove_host_repo`, `render_host_repo`, `render_place` | The app's side. |

- **Finding them.** `sync_host_repos(machine, probe)` asks each kept
  repository for `git worktree list --porcelain`. With `probe` (when the
  line comes up, and when a folder is added) it also asks each plain
  folder whether it is the top of a working copy (`probe_repo`); one that
  is becomes a repository, with all of its worktrees, unless its main checkout
  is one that is kept by another path (`kept_main` asks the host; if it does
  not say, the folder stays as it is until the next probe). Without `probe` it
  runs every 30 s for connected machines (`SYNC_EVERY_TICKS`), which is
  how worktrees made or removed outside Tempest are followed. A listing
  that fails changes nothing: out of reach is not gone.
- **Bound to the machine the folders were saved for.** A host's saved
  folders and repositories remember which machine its name led to
  (`HostSettings::machine_identity`, saved as
  `machineIdentity: { targetDigest, id }` in `hosts.json`, storing a SHA-256
  digest of the target so a `via` command with credentials is never written in
  plain text). `sync_host_repos`, `ask_for_worktrees_again`,
  `remove_host_worktree`, `submit_add_host_folder`, `open_add_host_folder`,
  `start_host_worktree`, sidebar timestamp probes (`core.rs`), pull-request
  Git operations (`pr.rs`), branch PR scanning (`pr_watch.rs`), and ticket
  placement all run through `BoundHcRunner::for_host`, which refuses when the
  saved identity differs from herdr-core's current machine and verifies
  `(target, id)` against local herdr-core (`machine.list`, local Unix socket
  only) before each command. When a host's name now belongs to another
  machine, `apply_machines_update` keeps the old identity, skips syncing or
  retrying saved paths against the new machine, and the sidebar and host
  toolbar flag the host as another machine (hiding Add a Folder / New
  Worktree until the old folders and repositories are removed from the
  sidebar, which clears the old identity).
- **A listing can be out of date when it is used.** `list_worktrees`
  returns a `HostListing`, which says when git was asked and when it had
  answered. `HostFolders::seen` keeps when each worktree was last in an
  answer, and `sync_worktrees` forgets one that is not listed only if it
  has not been seen since the listing was asked for. A path alone does not
  tell: a worktree can be deleted and another made in its place meanwhile.
  What is kept wrongly leaves with the next listing.
- **One listing never closes a worktree.** Another may have been made in its
  place that no answer has listed yet: by hand, by the `tempest` command line
  (perhaps with an agent in it already), or by New Worktree, whose prepare
  script can run for minutes before `start_worktree` lists anything. So
  `sync_worktrees` returns what is missing as `in_doubt`, and
  `apply_listed_worktrees` asks git again (`ask_for_worktrees_again`) and passes
  those as `said_gone`; what is still not listed is closed. If the host does not
  answer, nothing is closed, and the next sync begins again. A worktree that
  Tempest has just had git delete is `said_gone` with the first listing. Tabs
  left open in a deleted worktree are therefore kept for one made at its path
  only if it is there by the second answer: what counts is the path, as
  everywhere else, not which worktree the tabs were opened in. One made in the
  moment between that answer and its use still loses them.
- **The new one can be another repository's.** The listings of the repository it
  was made from before do not say so, and the other one may be one that nothing
  asks: it is not kept, or only the first was asked, as after New Worktree or a
  deletion. So `list_again` also asks what is at each path in doubt, before it
  lists the first repository again. A worktree of another repository goes to
  that one (`HostFolders::hand_over`), whose listing is used first
  (`take_over_worktrees`); it is kept as a
  repository from then on if it was not, as when a folder is added that turns
  out to be one, and linked to the one here with its remote. One that is kept by
  another path is still that one (`kept_main`). A worktree of a bare repository
  stays as a plain folder (`HostFolders::hand_over` to none), as such a one does when
  it is added, and so does a link to a main checkout. Neither side alone tells whose worktree a folder is.
  The folder of a worktree that was copied names a repository too, so git's
  record of it has to name the folder (`IS_OWN_SCRIPT`). And git goes on listing
  a locked worktree whose folder is gone, so what is at each path is always
  asked. The issue and pull requests of the old worktree are not the new one's,
  and are forgotten although nothing is closed (`forget_replaced_worktrees`). A
  path the host cannot tell about (`unsure`) is not closed either; it stays in
  `host_worktrees_in_doubt` until the answer is used, or it would be asked about
  again at once, without end.
- **Git lists worktrees that are another repository's by now.** One whose folder
  was deleted by hand is `prunable` only while nothing has a `.git` at its path,
  and never when it is locked. With a worktree of `/c` there, `/b` lists it too,
  with the old branch. So `list_worktrees` asks whose working copy is at each
  path (`leave_out_others`) and leaves out those of other repositories and
  clones, for everything that uses a listing. A locked one whose folder is just
  gone stays listed, as its disk may only not be connected. One the
  host does not tell about in time, as on a network disk that hangs, is in
  `HostListing::unsure` and not in `worktrees`: it is not taken for this
  repository's (added, taken over, deleted, moved to), nor for gone. Do not add
  it back to `worktrees`, except one Tempest just made or found to be this
  repository's (`is_known`). Before something is done with one, `ask_whose` asks
  about it alone, and `worktree_at` tells `Unsure` from `Nothing`: do not take an
  answer that did not come for a worktree that is gone.
  One whose deletion failed stays in the sidebar, unless the host lists nothing
  for its repository and says that both folders are gone (`is_gone_with_repo`).
- **A fan-out's record says which clone each contestant was made from**
  (`FanOutContestant::host_repo`), whoever started the run. Keep asks that one, not
  another that has something at its path by now, and not the sidebar, which may
  not have the contestant yet. The record is no reason to take an `unsure`
  worktree for that clone's: it can be old. The path can hold a sign-in, so the
  command line and MCP tools leave it out.
- **A listing does not take over a worktree that is kept for another
  repository**: `sync_worktrees` returns it as `contested`, and the host is asked
  whose it is, as for one in doubt. Only then does it change hands and lose its
  old issue and pull requests, in the regular sync too. Two repositories can
  still list one path, as when it is locked in both and its folder is gone; then
  every sync asks. The answer to that is used without asking about others
  that are contested in it (`apply_listed_again`), or two repositories that each
  list one of the other's would have the host asked without end. If the old
  repository is gone and lists nothing (`ListedAgain::listed` is none), the
  worktree still goes to the new one, but keeps its issue and pull requests: a
  clone that was moved, with no link left, looks the same, and its worktrees are
  the same ones. A worktree that New Worktree just made is
  handed over at once, as Tempest knows whose it is.
- **Where nothing can be closed.** Code that cannot close what is open in a
  worktree (`keep_on_host`, Move Worktree to Host) hands over the worktree it
  just made first (`AppCore::hand_over_made_worktree`) and forgets what was
  known of another repository's worktree at that path alone — pull request state
  and watches for `keep_on_host` (leaving `issue_links` intact so pickup's own
  ticket is never removed, unless linking it failed), and issues too for Move
  Worktree to Host — before calling `add_listed_uncontested`, which forgets
  nothing and leaves any other repository's paths in the listing with their
  current owner (so a locked worktree whose folder is gone, or a path another
  concurrent move or pickup is completing, is settled by that caller or the next
  regular sync). The New Worktree dialog does the same handover before
  `apply_listed_worktrees`, or before `add_listed` when `start_worktree` has a
  `list_error`, as it then lists the new worktree alone (see "Making one").
- **Listings can be used in another order than they were asked for in.** The
  sync asks every repository of a host and uses the answers together at the
  end, while a worktree is made or deleted. Of two listings the one asked for
  later counts (`add_listed`, for `sync_worktrees` too): an older one does not
  change the branch or repository of a worktree, as Delete with Branch would
  then offer one that is not its own, and does not list one that has left
  since. `HostFolders::as_of` keeps when the answer that each worktree follows
  was asked for, or when the user took it out (`remove`). `synced` keeps the
  same for each repository's whole list, and tells which worktrees are gone from
  it. It counts for that repository's answers only: a worktree can have moved to
  another repository at the same path, whose answer is used even if it was asked
  for a little earlier. Neither is saved. The order is that of asking, not of
  answering, so that a sync git is still at does not hold back a worktree
  Tempest just made, which it lists after making it. Of two that git was at
  together the later one can be wrong; the next listing puts that right.
- **Paths are git's.** `probe_repo` reports the main checkout as git names
  it (`--git-common-dir` without `/.git`), and `create_worktree` and
  `start_worktree` return paths with links resolved (`pwd -P`), because
  `git worktree list` does: a home behind a link would otherwise give one
  folder two names. Bare repositories and submodules are plain folders.
  A name can have a line break in it, and end in one, in a space or in a `\r`.
  So ask `git rev-parse` for one path at a time and take only the last `\n` off
  what was printed (`printed_path`), not `trim` or `str::lines`; Git for Windows
  ends its lines with `\n` alone too. The list of worktrees is asked for with
  `-z`. A git before 2.36 does not have that (it exits with 129, its usage) and
  is asked again without: there, a path with a line break in it is still
  misread (`printed_worktrees`).
  A git before 2.31 (Ubuntu 20.04 has 2.25, Debian 11 has 2.30) does not know
  `--path-format=absolute`, and **does not fail**: it prints the option back as a
  line of its own, then the path, which can be relative (`.git`). So a fallback
  for when git fails never runs. `ask_for_path` takes that line off and resolves
  what is left; a script that can `cd` leaves the option out (`GIT_DIR_SCRIPT`).
  Either way, look whether it printed back what it was asked for as well: one
  before 2.5 does with `--git-common-dir`. `git diff` refuses what it lacks, such
  as `--no-relative` (2.28), and so does `git check-attr` with `--source` (2.40):
  what `.gitattributes` said at a commit is then read from an index of that commit
  (`linguist_attrs_at`, and the one in `vcs/diff_filter.rs` for this Mac's git).
  Tests have such a git in `OldGit`. To try a real one, build it and put it first
  on `PATH` for the `host_worktrees` and `move_to_host` tests. What fails then is
  what needs a newer one: `git init -b` and `GIT_CONFIG_COUNT` in the tests
  themselves, names with a line break in a list, and relative links between
  worktrees.
  A path kept in `hosts.json` can come to go through a link later (the clone
  was moved, and a link left in its place), so do not compare it with git's
  as text: `probe_main_checkout` and `leads_to` resolve it first. Such a
  repository stays known by the path it was kept under, and so does its main
  checkout in the sidebar: when git does not list the path it was asked about,
  `list_worktrees` says which one is the main checkout (`HostListing::moved`,
  the first git lists), and `sync_worktrees` keeps that entry by the kept path.
  So too when the host could not say where that path leads, or there would be
  two folders for one checkout; not when it is known to lead elsewhere, to
  another worktree or a folder in one (`MovedMain::leads_elsewhere`). A main
  checkout kept by git's path, by an older Tempest, stays; ask
  `HostFolders::is_main_checkout`, not the folder's own, which only compares
  paths. A worktree can come to go through a link too, when a folder above it
  is moved. It stays known by the path it is kept by: `note_links` asks the
  machine, once for all listings of a sync, which kept folders lead to a
  worktree git lists by another path (`HostListing::linked`), but only when one
  is missing or a listed one is not kept. `HostFolders::linked` remembers where
  each leads, for the folders a listing was not asked about: all of them after
  New Worktree, all but those in doubt in `list_again`. That one fails if it is
  not told, as what is missing after it is closed. A worktree is kept once.
  `AppCore::settle_linked_worktrees` chooses the path before a listing is used:
  one that a listing without links had added by git's path makes way for the
  folder with the tabs, unless anything (an agent, an issue, a fan-out run) goes
  by git's path. One that leads to another repository's worktree is contested, as
  one at the same path is, and goes to it once the host was asked
  (`take_over_worktrees`). When git's path is kept, the folder that leads there becomes a plain one, whose tabs
  stay and which is not offered for deletion. `remove_worktree` takes git's path only: ask
  `worktree_at` before the user is asked, as the link can lead to another worktree
  afterwards. To find a kept path in a listing
  use `listed_at`.
  Going from a path git gave to a folder in the sidebar, use
  `HostFolders::kept_path_of`. Add a Folder by git's path goes to
  the main checkout that is there: it asks the host with `kept_main`, as the
  link can lead elsewhere since the last listing. It asks through
  `BoundHcRunner`, as the paths it sends are for that machine alone, and adds
  the folder itself if the main checkout was taken out of the sidebar
  meanwhile. An agent moved into such a checkout still starts
  by git's path (its tab's `shell_cwd`): its transcript was copied for that
  path, and that is the checkout that was checked.
- **Linking to a repository here.** A host repository whose remote is a
  local repository's (`normalize_remote_url`: `host/owner/repo`, whichever
  of the scp, `ssh://` and `https://` forms each side has, read from
  `remote.<name>.url` as configured rather than as `insteadOf` rewrites
  it) gets `local_repo`, and is drawn under that repository in the sidebar
  (`is_linked_host_repo`, `render_host_folder(.., tagged)`), not under
  Hosts. A path on the machine itself is not a remote two machines share.
  Capitals in the path count (`team/App` is not `team/app`), except on servers
  known to ignore them (`IGNORE_CAPITALS`: github.com, gitlab.com and such):
  one repository taken for two is only not linked, two taken for one put work
  in the wrong clone. An id in `hosts.json` from before that does not say which
  capitals the path had. `RemoteId::may_be` tells it from a newer one, and the
  clone is asked for its remote before it is linked or used (`clone_to_use`,
  `probe_same_clone`).
  A link made before that stays until the clone is taken out of the sidebar.
  Removing the local repository clears the link.
- **Making one.** `start_worktree`: if no checkout is known, clone the
  local repository's remote to `~/tempest/repos/<name>` with the host's
  own git and access (or this Mac's keys, when the ssh-agent is forwarded
  there: see "SSH agent" below) (a directory already there is used only if it is a
  main checkout of the same remote; what its address may hold is under
  "Tokens in a remote's address" below); fetch `origin` (a failure is a
  warning); look at the clone again, and stop if its folder or remote is not
  what it was before the fetch, or when the caller accepted it, as another
  project can have been put at its path; `git worktree add` under `~/tempest/worktrees/<repo
  slug>/<name>`, a new branch from the remote's default branch, or an
  existing branch by name; then the linked local repository's prepare
  script through the login shell. Nothing of a repository is sent from
  this Mac, so unpushed commits are not there. herdr-core stops a program
  without a terminal after 600 s (`NETWORK`), which bounds a clone.
  Once `git worktree add` has answered, `start_worktree` does not fail, even
  if the machine is lost: a caller told of a failure would leave the worktree
  behind, and automatic pickup would make another beside it. A prepare script
  that could not be run is a `prepare_error`. A listing that failed is a
  `list_error`, and `listed` then has only the new worktree, without a branch
  (`HostListing::of_one_made`): the prepare script may have checked out
  another, and Delete with Branch would offer the wrong one. It counts as asked
  for once the script had ended, so that a sync from while it ran does not
  bring the branch back. Ticket pickup, which skips `start_worktree`'s initial
  listing (`StartHostWorktree::skip_list`), runs the prepare script itself once
  the agent is on record (`issue-trackers.md`), and lists the clone after it,
  does the same. The command line
  and the MCP tools pass a `list_error` on as a warning. The worktree's path is
  resolved before it is made, as the machine may be lost afterwards.
- **Tokens in a remote's address.** They can be this Mac's or the host's, and
  neither is written down here or shown.
  - *This Mac's sign-in* (`https://token@…`) is not given to a host
    (`without_sign_in`). A token in the path is part of where the address
    leads, so a host cannot clone without it. `may_hold_token` guesses from how
    the parts of the path look; then New Worktree asks before it sends the
    address, and a ticket, with nobody to ask, does not go to a host that would
    have to clone (`TicketHosts::clone_on`). An address with a query is not
    cloned at all (`clone_name`).
  - *The host's* are in its Git's settings. `hosts.json` has no address:
    `HostRepo::origin` is a `RemoteId`, a digest of the normalized one, equal
    for two addresses exactly when `same_remote` is true of them. That of a path
    on the machine itself is equal only to the same path's. It is saved as
    `remoteId`. Up to 0.55 the address was, as `origin`; one that is read is
    turned into an id, and `HostFolders::load_to_keep` takes it out of the file
    when the app starts.
    `probe_repo` returns the address without its sign-in, to be compared and
    then dropped.
  - *What a host's Git says of a failure* can name an address from its
    settings, such as one `url.*.insteadOf` sent it to. Show it with
    `RunOutput::reason()`, never from `stderr` directly: it drops text that was
    cut off and passes the rest through `without_secrets_in_output`, which
    leaves out the sign-in, the query and fragment, and every part of the path
    that looks like a token (the last one too) of each `scheme://` address it
    finds, of JSON-escaped `https:\/\/` (or `https:\/`) addresses, and of
    known schemes with a single slash (`https:/…`, as POSIX path normalisation
    leaves one); over ssh and in `file:` addresses all after the sign-in is
    kept, as there the path is a path, except any address nested inside it. Git
    puts an address between apostrophes, and one can have an
    apostrophe of its own, so only the last one before a space ends it
    (`address_end`). Standalone paths and names go through
    `without_secrets_in_path`, where addresses do not end at spaces, quotes,
    brackets or line breaks. An error from herdr-core itself
    does not go through `reason()`, so `HcRunner` (the app's and the command
    line's), `probe_repo` and `ensure_commit` pass theirs
    through `without_secrets` too. Do not call `without_sign_ins` on text
    first: it hides all up to the last `@`, and with it the `?` that says that
    what follows is a query and not a host.
  - A server can name a token in other ways, such as `token 'a1b2…' was
    revoked`. Where the address is known, `without_tokens_of` hides those lines
    as well, and those with its password, a value from its query, or its user
    name unless that is a plain word such as `git` (`secret_values`, which
    looks for the sign-in before the path and before each `?` and `#` there,
    as a password can have one and a query an `@`). A `+` in the query counts as a space too, so look for them before the text is
    trimmed (`failed_with` does). Secrets of any length are hidden even inside
    another word, multiline secrets have each non-blank line matched per line
    so Git's per-line `remote: ` prefix cannot break the match while unrelated
    diagnostics on other lines stay visible, non-UTF-8 percent escapes (such as
    `%FF`) match in any hex case as well as lossy `U+FFFD`, and a secret only
    partially redacted by `without_secrets` (such as a URL-shaped password whose
    query became `?…`) still hides its line because its surviving raw bytes are
    checked. After a failed fetch
    or clone, `failed_with` asks the host's Git
    for the address it went to (`git remote get-url` for a remote's name,
    `git ls-remote --get-url` for an address: both contact nothing and apply
    `insteadOf`, but the second takes the name of a remote that was removed since
    for an address), and its last part counts too. Non-truncated lossy output
    still hides secrets from an intact authority/query (plus token-like words),
    and fails closed if a replacement character sits inside the scheme,
    authority, query or fragment. When `git remote get-url`
    exits non-zero for a remote's name (no such remote, or removed since), it
    also asks `git ls-remote --get-url` and hides both what is secret in any
    rewritten address and every word that looks like a token; if that fallback
    lookup cannot answer, the raw error is withheld rather than risking an
    ordinary password. If the first lookup cannot say,
    or the command was stopped, every word that looks like a token is
    hidden, a commit's name too; a password that does not look like one is then
    still shown. It is used for
    `create_worktree`'s fetch warning, the
    "Host failed to fetch" error of moving a session, and `ensure_clone`, which
    also hides the tokens of the address it was given. An error from
    herdr-core about running a fetch or clone goes through `without_secrets`
    as well. An address itself is shown with `shown_address`.
  - What a prepare script says is shown to people and given to agents, so
    `run_prepare_script` passes it through `without_secrets` too, after leaving
    out the last line of what was cut off, which may end inside an address. It
    has the script write to one stream, as an address can be split over two, and
    reads `https:\/\/`, as JSON may have it, as an address
    (`without_secrets_in_output`). `script_failure` does the same for the
    scripts run on this Mac. These filters are in `redact.rs`, which depends on
    nothing, as `worktree.rs` may not depend on `host_worktrees.rs`.
- **Removing.** Right-clicking a worktree and choosing **Archive…** opens
  `Dialog::ArchiveHost` (matching local `Dialog::Archive`) and deletes it on
  the host (`git worktree remove`, forced when there are uncommitted changes,
  which the dialog warns about; the branch too if checked), after its tabs are
  closed.
  A branch is deleted only if it still points to the commit it was seen at
  (`BranchAt`, `branch_target` read before checking changes and before asking,
  or the commit a new ticket worktree started at): `remove_worktree` runs a
  single host script (`DELETE_BRANCH_SCRIPT`) that waits briefly for any
  in-flight worktree `index.lock` / `HEAD.lock` / reftable lock to clear
  (failing closed if still locked), checks no worktree has it checked out or
  is rebasing/bisecting it, deletes it atomically with
  `git update-ref --no-deref -d`, re-checks locks, `HEAD`, and rebase/bisect
  afterwards (re-checking locks/`HEAD` again after the rebase scan) and
  restores the ref only if absent (`""` oldvalue) when a concurrent checkout
  or rebase slipped in, and removes its local `branch.<name>` config only if
  it had settings before deletion, was not recreated, and its settings did not
  change, keeping the branch and reporting `BRANCH_MOVED_ERROR` if a commit
  was made in the meantime.
  It also deletes commits and stashes that only a submodule or another repository
  in it has, unforced too if that is in a folder that is ignored, so the question
  always tells of those as well (`has_commits_only_in_submodules`).
  `HostRemoval` says what was agreed to: unless it was to lose them, they are looked
  for once more right before the removal, and keep the worktree. With `WithCommits`,
  uncommitted changes do, looked for in the same command as forces the removal
  (`REMOVE_UNCHANGED_SCRIPT`). A script on the host
  lists the submodules' repositories and the logs of their `HEAD`. What these
  mean is decided by the code for local worktrees (`vcs::has_own_commits`), and
  `tempest-core/tests/submodule_commits.rs` runs the same cases through both.
  The main checkout's right-click **Remove Repository from Sidebar…** takes the
  repository and its worktrees out of the sidebar and touches nothing on the
  host. A plain folder's right-click **Remove from Sidebar** is as before. Host
  folders and worktrees share the right-click context menu model with local
  worktrees (Copy Branch Name, Hide/Show in Sidebar, Mute/Unmute Notifications,
  Rename…, and Archive… / Remove).
- **Placement.** Why reservations: a host's load average and its count
  of working agents both lag a placement by a minute or more, so without
  them every worktree made in a burst sees the same numbers and goes to
  the same host. `place` runs under a lock (`.placement-reservations.lock`):
  it reads the ledger, drops entries older than `RESERVATION_TTL_MS` (ten
  minutes) or whose worktree now has a live agent terminal (the snapshot's
  `occupied`; that terminal is counted itself from then on), counts each
  remaining one as `starting` on its machine, chooses, and writes the new
  entry before letting go. The worktree's path is attached after it is
  made (`attach`), or the entry is let go if making it failed (`release`,
  or `ReservationGuard`'s drop). Letting go waits two seconds for the lock;
  if it is still held then, a thread goes on trying until the entry would have
  run out, or the process ends. Counting: an agent terminal (kind label
  is an agent) is live while herdr-core says so, and working when its
  reported state is `working` or it has reported none yet. Busy is load
  per core over `maxLoadPerCore`, or working + starting at
  `maxWorkingAgents`, or live + starting at `maxLiveAgents`. Hosts are
  ranked by `utilization` (the fullest of those three as a share of the
  host's own limits), then fewest committed sessions, then name.
  A repository's settings can narrow which hosts are chosen for it
  (`RepoSettings::automatic_hosts`, `automaticHosts` in
  `repo-settings.json`: `mode` is `selected`, with the machine names in
  `hosts`, or `thisMac`; absent for any host). It never adds a host: one has
  to take work (`takesWork`) as well. `AutomaticHosts::allows` is asked
  wherever Tempest picks the host: in `candidate_hosts` (tickets,
  `create_worktree`, fan-out), before anything that has to ask the host, and
  in `AppView::takers` (the dialog). With no host left the work stays here as
  it does when none has room. A host whose load could not be read (it did not
  answer in time, or `LOAD_SCRIPT` failed there) is not chosen either, but it
  may have room: `Placement::Here` names such hosts (`BusyHere::unread`), and
  the dialog and `create_worktree` say so rather than that none has room.
  `create_worktree` does the same when herdr-core did not list the hosts, or
  listed one that could take the work and that this version cannot read or
  whose connection state it does not know (`Machine::connection`; such a host
  is not asked for its clone, as it may be out of reach;
  `BusyHere::unlisted`, set by `place_new_worktree`). The agents are listed
  again before the hosts are measured; if that fails, or the answer has no
  list in it, the first list counts, as with no agents this Mac and the hosts
  would seem to have room. A host
  asked for by name is used whatever the setting says; the dialog's hint and
  `create_worktree`'s `placement` then mention it. The names are herdr-core's,
  and are kept when such a host is out of reach or removed: Repository Settings
  lists those too (`automatic_host_rows`), so that they can be cleared.
  The New Worktree dialog (Blank mode, a connected host, and a
  repository that can have worktrees on hosts) carries a `PlaceState`:
  Automatic, This Mac, or a host.
  `measure_place` takes a `tempest_control::placement::snapshot` of this
  Mac and every connected host, and keeps it twice (`Measured`): with the
  reservations on file counted, for the hint, and without, for `place`, which
  counts those on file by then (given the first, it would count them twice).
  If the repository has no remote it leaves out the hosts that keep
  no clone of it, which could not make one. Submitting first calls
  `decide_place`, which runs `place` off the main thread against the hosts
  Automatic may choose at that moment (`AppView::may_take`: still connected,
  since the measurement is as old as the dialog, set to take work, and
  allowed) and stores the result
  in `PlaceState::decided`, then submits again; `host_worktree_request`
  follows `decided`. Connected is what herdr-core last said, which is kept when
  it stops answering, so `may_take` takes its word only for
  `AppCore::MACHINES_RECENT_FOR` (`machines_recent`), and only while the
  connection is up (`AppCore::knows_connections`): one failed or slow look
  over a connection that is up changes nothing, but a call that hangs may wait
  for longer than that. Once
  the connection to herdr-core is seen to end (`session_host_lost`), its word
  is dropped at once, and an answer from that connection handled later is not
  taken (`take_machines_answer`, which also refuses one whose connection has
  closed before `session_host_lost` heard of it). Without its word the hint says that Tempest cannot tell (`Takers::Unknown`), and the
  worktree is made here. A host asked for by name does not go by this. If
  Automatic may no longer choose the host it chose by the time `place` answers
  (`AppView::still_stands`: it disconnected meanwhile, or herdr-core has not
  answered for too long), nothing is stored: `decide_place_without` lets that
  reservation go and decides again without the host, which is not chosen again
  for that submission even if it is back (hosts that come and go could otherwise
  keep it from ever being decided). A host chosen by name is not replaced, and
  `start_host_worktree` says it is out of reach. A failed creation lets the
  reservation go (`fail_dialog` → `forget_dialog_placement`), so submitting again
  decides afresh.
- **Tickets.** Automatic pickup makes worktrees on hosts too
  (`app_view/ticket_hosts.rs`; see "Tickets for one operating system" in
  `issue-trackers.md`): always for tickets labelled with a system this Mac does
  not run, and when this Mac is over its `placement` limits for tickets
  that could run here (same-system hosts when unlabelled, or any labelled
  system; falling back to this Mac if no host can take the ticket before
  worktree creation begins, and holding a reservation either way so several
  tickets in one poll count each other). It clones as the dialog does, chooses
  among the eligible hosts with `place_on_host` (those the repository's
  settings allow, `TicketHostsParts::allowed`), and its agent is started by
  `Control::launch` with `Control::host_env`, which carries the forwarded
  ssh-agent's address.
- **Jujutsu repositories.** One with a `.git` folder beside `.jj` is a Git
  repository on a host: a clone and ordinary worktrees, without `jj`, listed
  under the repository here, whose own worktrees stay `jj` workspaces. All
  that places work asks `SourceRepo::can_have_host_worktrees`, not the
  `VcsType`; one without `.git` stays here. What differs there:
  - A worktree starts from the remote's default branch, a `jj` one here from
    local commits. The dialog says so once a host is chosen (`place_hint`).
  - An existing bookmark given for it is where it starts, as here, and not the
    branch it has out: `start_from`, taken from the remote (`StartOnHost`
    turns `jj`'s `name@origin` into the branch). Automatic placement stays here
    for one that was not pushed, or has commits here that were not. `jj` is asked
    where the bookmark is: git's own branch stays behind when it is moved in a
    `jj` workspace. A host asked for by name starts from what the remote has, and
    refuses one it does not have, also when its clone has a branch of that name,
    which is another worktree's. What is typed in New Worktree is always taken
    for a bookmark, in the dialog's list or not.
  - `jj` commands in the prepare script fail there, and are reported as any
    failure of it is. An agent Tempest starts there with a prompt is told to use git
    (`prompt_on_host`), as instructions can name `jj`; a prompt that is a slash
    command is left alone. `Control::launch_on_machine` sees to it for every
    launch there from this Mac, also in a worktree the app has not listed yet.
  - Whether there is a `.git` folder is looked at again with the worktrees
    (`refresh_worktrees`), so turning colocation on needs no restart.
  - A fan-out run's base is often a commit that was not pushed. No host has it,
    so its contestants stay here (`ensure_commit`).
  - Move Worktree to Host is for Git worktrees only.
- **From the command line.** `Control::create_worktree` places plain new
  worktrees of Git repositories, and of Jujutsu ones with a `.git` folder (`place`: auto, here, or a host's name)
  with `place_new_worktree`, which measures the hosts only when this Mac is
  busy. It finds that out with `place_here_if_free`, which reserves the room in
  the same step: were it only looked at first, two made at once could both find
  the last room here, and the second would be decided on without the hosts
  (TEM-190). A host is a candidate only if it is connected, takes work, is allowed
  by the repository's settings, and keeps a clone of the repository
  (`HostFolders::repo_for`: linked to it, or with the same remote) — the
  command line reads `hosts.json` but never writes it, since the app holds it
  in memory and would overwrite it, so
  it clones nothing. The worktree is made with `start_worktree` through
  `HcRunner`; the app finds it on its next `sync_host_repos` of that
  repository, and adopts the agent's terminal when it appears
  (`adopt_created`). `Control::launch` sends an `ssh://` worktree to
  `launch_on_machine`, which prepares the command as the app does and
  runs it with `RunParams::on`. A launch that fails once the worktree is
  made (here or on a host) is no error of `create_worktree`'s: the result
  has the worktree and `launch_error`. `CreateWorktreeResult::to_json`
  makes that read as an error (`agent_launch_failed`) with the worktree
  beside it, for `--json` (exit code 1) and the MCP tool (`isError`); as
  text, the worktree goes to standard output and the error to standard error.
  Every launch, not only this one, can fail without it being known whether
  the agent started (`HcError::may_be_done`): no answer came, it could not be
  read, or the line to the host was lost during the call. `run_error` then
  sets `agent_may_be_running` and has the message name the agent to look for
  before starting another.
- **Fan-out.** `ContestantPlacer` (control) places each contestant in turn
  with a reservation, so a run spreads over this Mac and the hosts. A host
  qualifies only if the repository's settings allow it and it keeps a clone
  (`clone_to_use`) that is still the same repository (`probe_same_clone` when
  placed automatically; `probe_main_checkout_if_present` when the host was named,
  as in `create_host_worktree`, so a missing or non-main checkout is refused as
  `host_repo_missing` rather than `host_unreachable`) and has, or can fetch, the
  run's base commit
  (`ensure_commit`, memoized per host along with the accepted `RepoProbe`); each
  contestant is then made by `create_worktree_at_commit_checked` (re-checking
  `probe_main_checkout` right before `git worktree add` and running git in the
  verified physical checkout so a clone replaced during a fetch or between
  contestants is never used, on a new branch at that exact commit, `--no-track`),
  and its prepare script runs there.
  Otherwise it stays here. Both the dialog and `fan_out_agents` use it.
  `fan_out_agents`' `place` (`tempest run fan-out --place`) sets its `Want`
  (`ContestantPlacer::wanting`): `here` keeps every contestant here, a
  host's name sends every one there. A named host is checked before
  anything is made, and before the run holds any agent slots
  (`check_host_reachable`, then `ContestantPlacer::check`: a clone with the
  base commit). It is refused as `host_not_found`, `host_unreachable`
  (also when the host cannot be asked about its clone) or
  `host_repo_missing`. The run's names are planned again with what that
  clone already has (`host_worktrees::taken_names`: the worktrees
  directory's entries and the local branches), so a repeated run gets
  suffixes there as it does here. `ensure_commit` fetches from the remote
  the clone is matched by (`origin`, or its only remote), as `probe_repo`
  reads it. A
  host contestant has no `WorktreeIdentity`: its path is its `ssh://`
  path. In the Agent Runs view its numbers come from `changes_since`
  (numstat, untracked files and their lines, status, by the host's git);
  Agent and Diff work, Open PR and the side-by-side file compare do not.
  Keep checks a host contestant by finding it in its host's
  `git worktree list` at its path on its branch (`WinnerIdentity::Host`),
  counts its agents there as busy (`is_worktree_agent_busy` with host
  addresses), asks once for all losers on hosts (`delete_host_losers`, which
  names those with uncommitted changes or a submodule's commits), removes them
  with `remove_worktree`, and then goes on to the local
  losers' Archive dialogs as before.

## Files, editor and Git over herdr-core

Files and directories under a host folder keep the same `ssh://<machine>/<absolute>`
path form in the file tree, editor tabs, saved session state and layout
(expanded directories and editor view states).

- **File tree (`app_view/files.rs`, `host_fs::HostFs`)**: lists directories
  via `machine.exec` (`argv`, no shell interpolation of paths) with a POSIX
  `/bin/sh` script, rejects truncated outputs and omits non-UTF-8 filenames
  rather than aliasing them with `U+FFFD`, marks `.gitignore` matches with
  `git check-ignore -z --stdin`, and reads Git badges through `RemoteGit`.
  There is no local mirror on disk and no filesystem watcher in herdr-core:
  listings stay in memory and refresh on demand (opening the Files sidebar,
  expanding, creating/deleting/reverting, saving in the editor, and a Refresh
  button in the header) plus every 5 s while the Files sidebar is visible on
  that host and the machine is connected. Tree refreshes list expanded
  directories sequentially in one background task with per-directory request
  sequence numbers so refreshing never saturates herdr-core's concurrent
  `exec` slots or applies out-of-order results. Transient errors (machine
  unreachable) show an error without dropping expanded directories. Creating
  and permanently deleting entries walk ancestor path components from the
  host folder root and refuse ancestor symlinks or traversal outside the
  folder (final symlinks are unlinked without dereferencing). Copy Path strips
  `ssh://<machine>`; dragging onto a terminal checks machine identity so a
  host file drops only onto terminals of the same machine.
- **Editor (`editor_view.rs`, `host_fs::HostFs`)**: built-in editor tabs read
  in pages through herdr-core's `file.read` (up to 8 MiB raw) and save through
  `file.write` (atomic swap, preserves permissions, 8 MiB limit; read-only
  files and dangling symlinks are refused). External change detection computes
  a POSIX `cksum` directly from the bytes read, polls a lightweight `stat`
  stamp (`mtime:size:inode`, or `"missing"`) every 3 s, and runs a pre-save
  check (`PRE_SAVE_CHECK_SCRIPT`) verifying existence, regular file type,
  writability, and exact `cksum` match before every save so same-size or
  same-second remote edits and external deletions trigger the conflict banner
  instead of clobbering or recreating the file. Failed remote loads offer a
  Retry button and re-bind cleanly if the local `herdr-core` daemon reconnects.
  Formatting (Format Document, Format Selection, format on save, `.editorconfig`
  indentation and whitespace rules) probes `.editorconfig`, formatter config
  files and candidate binaries on the host in one `machine.exec` call (`HostFs::probe_format_env`),
  runs external formatters (`Prettier`, `Ruff`, `Black`, `clang-format`, `gofmt`,
  `rustfmt`, `dart format`, `terraform fmt`, `shfmt`) on the host via `machine.exec`
  with stdin piped, and falls back to the host's language server when no external
  formatter applies. Language servers run on the host through `tempest-lsp::remote::HcRemoteHost`
  using an ephemeral unlabeled `herdr-core` terminal running a Python 3 stdio
  bridge (`REMOTE_LSP_BRIDGE_PYTHON`), speaking the host's own `file://` URIs
  (never `ssh://`), omitting the Mac's local `processId`, and sampling resident
  memory with `ps` on that host rather than locally. Managed auto-installers are
  disabled on SSH hosts: servers are resolved from `<worktree>/node_modules/.bin`
  (for npm recipes) and the host's login `PATH`, reporting a clear error when
  missing. Local import links remain disabled on host folders. Committed-content
  gutter change markers and the baseline diff overlay fetch `HEAD:./<name>` via
  `git show` on the host.
  Terminal editors (`nvim`, `vim`, `hx`, etc.) run on the host through
  `hosts::remote_editor_command` (`login_line`); local GUI editors (`code`,
  `zed`) fall back to the built-in editor.
- **Go to File (`⌘P`) and Open Recent File (`⌘E`)**: Go to File lists files on
  the host via `git ls-files -z` (or `find` pruning `DEFAULT_IGNORED_DIRS`
  outside Git), capped at `MAX_FILES`.
- **Find in Files (`app_view/find.rs`, `HostFs::search`)**: runs whole on the
  host, as tempest2's design has it: one `machine.exec` of
  `find_in_files::host_search_script` with the folder as `cwd` and the query
  as an argument (never in the script). The script uses `rg --json` if the
  host has it, else `git grep -z` in a repository (with the `grep.*`
  settings that change its output pinned, and `DEFAULT_IGNORED_DIRS`
  excluded by pathspec), else `grep -r --null`, names the tool on its first
  line, and stops the search with `head` after `HOST_OUTPUT_LINES`.
  `parse_host_search` reads grep records name first (a name can hold a
  newline), finds the highlights again for the grep tools (with Rust's
  `regex` for a regular expression, so ERE-only syntax is listed but not
  highlighted), drops paths that are absolute, climb out with `..`, or pass
  through `DEFAULT_IGNORED_DIRS`, and only then applies the
  `MAX_LINES_PER_FILE` and `MAX_RESULTS` caps.
  `SearchWithSnapshots::from_matches` groups the matches by file for the
  panel without reading them (no snapshot, so nothing to replace against).
  Host searches from a window run one at a time behind an async lock
  (`FindSearches`); one whose cancel flag a later query has set skips its
  turn, so typing never fills herdr-core's `exec` slots. Replace in Files
  stays local-only: the Show Replace toggle is hidden on a host folder and
  `replace-in-files` is in `LOCAL_ONLY`.
- **Git view (`vcs_view.rs`, `host_fs::RemoteGit`)**: shares `GitChanges` via
  the `GitHost` trait. Every Git command runs through `machine.exec` with
  `argv` (`["git", "--literal-pathspecs", ...]`, no shell quoting, `-z`
  NUL-delimited output so filenames with tabs or special bytes are never
  quoted, rejecting truncated output) and `cwd` set to the remote folder.
  `RemoteGit` verifies that the host folder is the Git repository root
  (`GIT_TOPLEVEL_SCRIPT`) before running Git operations, reads working-tree
  diffs through `file.read`, and reverts untracked files via the symlink-safe
  contained delete script. AI Context is disabled (`history = None`) because
  agent transcripts are not on this machine.

Host file operations require a POSIX `/bin/sh` host (Linux, macOS, WSL). On
one that runs Windows itself they are refused: see the next section.

## Hosts that run Windows

herdr-core starts programs there directly (`machine.exec` and `run` take argv),
so which shell ssh gives, `cmd` or PowerShell, does not matter. What is missing
is `/bin/sh`. Git for Windows comes with one, and no worktree can be made
without git, so that one stands in (`tempest-hc/src/windows.rs`, and
`HcClient::exec_posix`).

- **How a host is recognised**: `/bin/sh -c :` cannot be started there
  (`spawn_failed`), *and* its `powershell.exe` runs `look_for_windows.ps1`, which
  prints the processor, the home folder and where Git for Windows is. Not by
  PowerShell alone: a WSL host has Windows' own. Nothing is asked of a host until
  a script has failed to start on it, so other hosts pay nothing; only a
  `posix_only` connection asks earlier (see "What is refused").
  `HcClient::known_windows` is what was found, per machine name and connection.
  It is dropped when `machines()` shows that the name leads to another core, or
  its shell cannot be started, and one without Git for Windows is asked again
  every time. A Cygwin host is Windows by its `uname` but has a `/bin/sh`, so it
  is worked on as any POSIX host is; ask `windows_machine`, not `HostOs`, which
  way to go.
- **What runs instead**: `HcClient::exec_argv` (and `exec` with a machine) runs
  `/bin/sh`, `sh`, `env` and `mkdir` by Git's `bin\sh.exe`, and `git` as Git's
  `cmd\git.exe`. Everything else runs as given. The script and its arguments
  travel in the variable `TEMPEST_SH`: as arguments they would be quoted for
  Windows and read back by MSYS' rules, which lose a `'`, expand `*` and turn
  `/c/x` into `C:/x`. Windows takes at most 32,767 characters of either, so send
  what may be long as input. `RunParams` (terminals) is **not** translated. No
  locale is set there, so a script that looks at letters outside ASCII sets
  `LC_ALL=C.UTF-8` first.
- **Paths are `C:/Users/me`**, as git prints them: `ssh://box/C:/Users/me/app`.
  `hosts::is_full_path_there` is the check for "absolute there"; never
  `starts_with('/')`. The shell itself would say `/c/Users/me`, which nothing
  else there understands, so scripts get a `$HOME` and a `pwd` that say `C:/…`.
  A repository's prepare script runs in a login shell of its own (Git Bash),
  where `pwd` is the usual one.
- **Capitals**: a folder there usually answers to its name in any, but that is
  set per folder, so never compare paths without regard to them. Add a Folder
  asks the host (`find_folder_line`), which prints the path in the capitals the
  folders really have. The path is the folder's identity, so one kept in other
  capitals is not renamed: `HostFolders::alike` finds those, and the host says
  whether one of them is the same folder. When `alike` has paths to send, Add a
  Folder checks the machine with `BoundHcRunner` first, as those paths are for
  that machine alone; when `alike` is empty and no machine identity is recorded
  yet for the host, adding a folder still works without a known machine id. The
  same goes for a network share (`//server/share/…`, or typed with backslashes
  `\\server\share\…`), but for the names of the server and the share, which stay
  as typed: git prints those as they were first connected to. Backslash share
  paths are Windows-only (on other hosts `find_folder_line` and
  `LIST_FOLDERS_SCRIPT` exit with `NOT_WINDOWS_PATH_EXIT` so `\\usr\bin` is
  refused even though `//usr/bin` exists there, while `/srv/a\b` keeps its
  backslash). Do not go by `-ef`
  alone there: on WSL's share (`//wsl$/…`), and others without Windows
  permissions, Git's shell compares the paths in capitals, and says that `App`
  and `app` are one folder where there are both.
- **Helpers**: there are none; `probe_host_helpers` answers
  `Unsupported { os: "Windows", … }`, which is also how tickets know the host.
- **Agents** (`tempest-control/src/windows_agent.rs`): there is no login shell to
  go through, and `cmd`, which npm's `.cmd` files need, cannot pass on a prompt
  with a line break or a `%`. `find_agent.ps1` looks on the registry's `PATH`,
  in `~\.local\bin` and in `%APPDATA%\npm`, and reads from such a file what it
  would start (`node.exe` and a script, or an `.exe`); herdr-core starts that
  (`host_launch::windows_command`). The first folder that has the agent counts,
  as in a terminal: if there is no telling what its file starts, as when two of
  its lines differ, that is said. A
  prompt that does not fit on a command line is saved in the worktree, in a new
  folder under `.tempest/prompts/` that git ignores, and the agent is told to
  read it. The images attached to it are attached to what the agent is told.
  `prepare_host_agent_launch_unsaved` leaves the saving to its caller
  (`PromptToSave`): `launch_on_machine` first asks whether the folder is still
  the one that was meant (`may_start`), asks again once the prompt is saved, and
  takes it away if the agent is not to be started there after all.
- **Load**: over ssh an account that is not an administrator's may not ask WMI;
  `LOAD_SCRIPT` measures Git's `/proc/stat` over one second. That never says more
  than one busy processor for each there is, so with next to none idle it adds
  one: a limit above 1 for each core is not reached by load alone there.
- **What is refused**: `HostFs`, `RemoteGit`, language servers and moving a
  worktree there use `HcClient::posix_only`, which refuses every program,
  terminal, `file.read` and `file.write` there (`NOT_ON_WINDOWS`), whether or not
  it would work. Some of their scripts delete and overwrite, and rely on links,
  inodes and Python as POSIX has them; none has been tried on Windows. Use it for
  anything new that has not been, too. The general `HcClient::call` and
  `call_within` refuse the same on it, given `machine.exec`, `terminal.run`,
  `file.read` or `file.write` with `on` (`POSIX_ONLY_METHODS`); the typed methods,
  having checked, and asking a host what it runs go by the unchecked `send_call`.
  Scripts in the Run menu and terminal editors fail to start, and ssh-agent is
  not forwarded.
- **Asking first**: a `git`, a `python3` or a `file.read` can succeed on Windows,
  so such a connection cannot wait for something to fail. It asks a host what it
  runs before the first of them, and remembers the answer for all copies of the
  connection, that it is a POSIX host included. That is one `/bin/sh -c :` for
  each host and connection, and none before a `/bin/sh` script, which says as
  much by starting. A host that has no `/bin/sh` and is not known to be Windows is
  left alone too, and asked again the next time.
  - **The answer is the machine's, not the name's.** Any connection can give a
    name to another machine, and herdr-core announces nothing when one does. So
    before each operation the id the answer was kept with is compared to the one
    `machine.list` gives now, and a machine not asked yet is asked. That call is
    answered from the local core's memory (about 60 µs, against 260 µs for a
    `file.write` to a machine with no network in between), so it is not cached.
    What remains is a name given away between that call and the operation.
  - **Asking is on the caller's time.** All of it comes out of the timeout given
    to `exec_argv` or `call_within` (20 s for the rest). `exec_argv` gives its
    program what is left. A `machine.exec` by `call_within` only waits that long:
    the `timeout` in its parameters is sent as given, so the program can outlive
    the wait. With nothing left the operation is not sent. For all but
    `exec_argv`, which waits 20 s longer than its program is given, the deadline
    is looked at right before the send, with the connection in hand
    (`send_before`). `Timeout` still never means that an operation was not
    carried out: one sent in time can be answered too late, on any connection.
    A plain connection waits for the answer beyond its timeout, since there it
    is needed to run a script at all, not only to refuse it.

Nothing on a Mac can stand in for such a host.
`crates/tempest-control/tests/windows_host.rs` does all a ticket needs on a real
one; `.github/workflows/windows-host.yml` runs it, with `cmd` and with PowerShell
as the shell of ssh, when what it covers changes. (The test runs in WSL beside
Windows' own sshd, as an account that is not an administrator's and whose name
has a space and an accent.) What a new script does on Windows belongs there.

## What runs there

- A shell tab waits until the host is connected and its helper status is known
  (an already-live shell tab reattaches immediately without waiting for a helper
  check or install, and a transient probe error is retried once per new shell
  tab). When matching Tempest helpers are installed on a POSIX host
  (`HostHelpersStatus::Ready`), it starts the user's shell through
  `hosts::host_shell_command` (verifying `tempest` and `tempest-hook` still
  match the app version; Bash 4+ `--posix --noprofile -l -i` login shell,
  Bash 3.2 `--rcfile … -i`, zsh `.zshenv` + `precmd_functions` shim restoring
  `ZDOTDIR` immediately before global configs run, fish `--init-command=…`,
  POSIX `ENV` shim with `--noprofile -l -i` when `sh` is Bash 4+) so
  `~/.local/share/tempest/bin` is put first on `PATH` after the shell's
  start-up files run (keeping `argv` empty when helpers are missing,
  mismatched, or unsupported, such as on Windows).
  It always gets `TEMPEST_HOST_MACHINE`, `TEMPEST_HOST_FOLDER`,
  `TEMPEST_MCP_TOOLS`, `TEMPEST_CHANGE_REVIEW` and `TEMPEST_HOST_AGENT_ARGS`
  so `tempest review` and `tempest agent launch` from a host shell work by name
  and honour the Mac's effective agent arguments, MCP policy and Change Review
  setting.
- An agent tab starts through the user's login shell (`hosts::login_line_with_path`,
  compatible with bash, zsh, fish and sh) so that start-up files set `PATH`.
- **When matching Tempest helpers (`tempest` and `tempest-hook`) are installed
  on the host** (`~/.local/share/tempest/bin/`):
  - `~/.local/share/tempest/bin` is prepended to `PATH` inside the login shell
    wrapper so `tempest` is also callable from subshells.
  - Hooks are injected per agent the same way local launches inject them:
    - **Claude**: `--settings` and `--mcp-config` JSON files written (`0600`)
      under `~/.local/share/tempest/runtime/`.
    - **Codex**: hook trust hashes probed remotely via `codex app-server`
      (`REMOTE_CODEX_PROBE_SCRIPT`, cached per `(machine, hooks_toml)`), then
      passed with `-c hooks=…` and `-c mcp_servers.tempest=…`. Codex starts an
      MCP server with next to nothing of its own environment, so on a host the
      latter names what `tempest mcp` needs in `env_vars`
      (`agents::codex_host_mcp_server_toml`); without it the server takes the
      host for a Mac, with the wrong data folder and session.
    - **Antigravity**: `.agents/hooks.json` and `.agents/mcp_config.json`
      written (`0700`/`0600`) inside a private per-launch `mktemp -d` directory
      directly under `/tmp/tempest-agy-XXXXXX` (or `/var/tmp/tempest-agy-XXXXXX`,
      verified so both raw and canonical paths sort after the remote folder) and
      passed via `--add-dir`.
    - **Pi**: `pi-tempest-extension.ts` written under
      `~/.local/share/tempest/runtime/`, passed with `-e` and `TEMPEST_HOOK`.
  - `tempest-hook` writes OSC 7501 to `/dev/tty` (falling back to
    `tempest.status` labels on `HC_TERMINAL_SOCKET`) and sets `tempest.session`
    / `tempest.transcript` on the remote herdr-core. The existing herdr-core
    event stream drives activity dots, the Attention list (showing `folder (host)`),
    notifications, Dock badge, and Next Waiting Agent identically to local agents.
  - Session ids reach the tab (validated) and remote session existence is
    checked before passing `--resume`, `--conversation`, or `--session`.
- **When helpers are missing or their version does not match the app**:
  - Agents still launch and work as plain remote programs without hooks or MCP.
  - A slim banner below the host toolbar (when an agent tab is open) and
    Settings → SSH Hosts report that agents are running without status (or that
    the installed helper version differs from the app's) and offer **Install
    Helpers…** / **Update Helpers…**.
  - Nothing is downloaded or copied to a host until the person explicitly agrees
    in the confirmation prompt.

## Scripts in a host folder

The Run menu, Run Script and the Run pane work in a host folder as in a
local worktree (`app_view/run.rs`):

- **Found**: `gather_scripts` reads `BuildFiles` either here
  (`BuildFiles::read_local`) or on the host (`HostFs::build_files`: one
  `PRESENT_FILES_SCRIPT` call in the folder to learn which build and marker
  files are there, then `file.read` of each build file). The same parsers
  (`package_scripts_in`, `maven_scripts_in`, `gradle_scripts_in`) run on
  both. Custom scripts and the hidden/disabled lists come from the settings
  of the local repository the folder's `HostRepo` is linked to
  (`worktree_repo_settings`); a plain folder has none. Without herdr-core,
  or with the machine out of reach, only the custom scripts are offered.
- **Run**: `scripts::host_launch` builds a `/bin/sh -c` line that execs
  `"${SHELL:-/bin/sh}" -l -c <text>` (or `-l <file>`), so a script runs in
  the user's login shell there as one runs in `zsh -l` here. No `PATH` from
  this Mac goes with it. A script file under this Mac's home directory (or
  `~`) is taken as `"$HOME"/…` there; a relative one is in the folder.
  `REMOTE_REPOS` is the host's `git remote -v`. The terminal is a hosted one
  on that machine, `kind` `run` (`RUN_KIND`).
- **Bound to its machine**: the machine's ssh target and herdr-core id are
  taken when the script is started (`HostBinding`) and given to the launch
  (`expected_machine_target`/`_id`), and to a restart: an alias pointed
  elsewhere meanwhile gets nothing.
- **Owned by the Run pane, not by herdr-core**: a hosted terminal outlives
  its view, so Stop, Restart, closing the tab, forgetting the folder,
  removing the host (before the machine is let go of) and quitting end it
  (`end_host_runs` → `HostRun::end`, off the main thread). Each run has a
  cancel flag and a `LaunchGate` that its launch passes (`PreLaunchLock`)
  until herdr-core has registered the terminal, and that ending it also
  takes: a run is either ended once registered or never started, even when
  stopped while its machine is out of reach. Ending one only counts on a
  connected machine with the bound target; Restart starts the new run only
  after the old one is confirmed ended, and says why otherwise.
- **Left runs**: a `run` terminal is never adopted as a pane tab
  (`adopt_created`, the startup `running` list). One no tab has
  (`left_run`) is ended at startup, whenever a machine connects
  (`end_left_runs`), and when herdr-core reports it created.
- **Output of a quick script**: a remote terminal that has ended before it
  is attached normally shows "history omitted"; a `RUN_KIND` one has its
  history read, with the machine and terminal identity verified before and
  after the read (`verified_run_history`).
- The local worktree refresh that forgets Run panes of vanished worktrees
  leaves host paths alone. Test Run in Repository Settings runs in the
  selected host folder when Manage Scripts was opened from it.

## Pull requests for a host folder

Create Pull Request, Link Existing Pull Request, View PR in Browser,
Open Repo in Browser and pushing more work to a pull request
(`open_or_update_pr`) work in a host folder that is a Git checkout with
a GitHub `origin` (`tempest-core::pr::host`, `app_view/pr.rs`). tempest2
deferred pull requests for hosts, so this split is Tempest 3's own:

| Operation | Where | Why |
| --- | --- | --- |
| The branch (`git rev-parse --abbrev-ref HEAD`), `origin`'s address (`git remote get-url origin`, parsed to `owner/repo` here), the last commit's subject and body, uncommitted files (`git status --porcelain=v1 -z`) | host | The work is there. |
| `git push -u origin refs/heads/<branch>:refs/heads/<branch>` (Create, and pushing more) | host | From the host's clone with the host's own access, as placement's clones are made; with **Forward SSH agent**, this Mac's keys (`HcRunner` passes `host_fs::agent_env`). No commit is copied through this Mac. |
| `gh repo view` (the default branch), `gh pr list --head --state=open` (an open pull request already there), `gh pr create --repo owner/repo --base <default> --head <branch>`, `gh pr view` (finding a branch's pull request, and checking a linked one before pushing to it), the PR detail and the PR watch's polls | this Mac | They need only `owner/repo` and a branch name, and `gh` is signed in here; the host needs no `gh` or token. `gh` runs in `std::env::temp_dir()` (`gh_cwd_here`), since the folder is not here and `--repo` names the repository. |

- Every value goes to the host as an argument (`HostRunner`, argv through
  `machine.exec`, no shell): the branch name, which may hold `;` or
  `${IFS}`, is never in a command line; title and body only ever reach
  `gh` here, as arguments too.
- `PrPlace` is chosen per worktree path (`AppCore::pr_place`): `Here`, or
  `Host { runner, folder }` for an `ssh://` path. Without herdr-core it is
  an error in words. `pr_worktree` lets a host folder stand as a worktree
  of itself (`repo_path` = its own path, Git), so the dialog and
  `OpenPrState` (keyed by the `ssh://` path) are the local ones.
- Checks before the push, so a refusal never leaves the remote changed:
  `origin` is GitHub; none of its push addresses is another GitHub
  repository (a fork as push address would publish the branch where the
  pull request is not looked for; a non-GitHub push address is let be,
  as for a local worktree); HEAD is on a branch; that branch is not the
  default branch (the push would land on it); and it has no open pull
  request yet (Create refuses and names it, rather than push and then
  fail). The branch is pushed by name, not as HEAD, so a checkout made
  between reading the branch and pushing cannot send another one.
- Pushing more (`update_pr`) first asks GitHub about the linked pull
  request: it must be in `origin`'s repository, not from a fork, and
  from the branch the folder is on now; otherwise nothing is pushed.
- **Create Pull Request…** (`pr.create`) goes through `open_or_update_pr` there: it pushes to the
  linked open pull request, or opens the form.
- What git prints on the host must arrive whole and as UTF-8 (`git`
  refuses otherwise), and only git's final newline is taken off, so the
  branch named to `gh` is the one pushed. The form says when the host's
  uncommitted files could not be counted, rather than show none.
- A host out of reach, or no herdr-core, is said as such (also by Open
  Repo in Browser), not as "no origin".
- Jujutsu is not offered: a host folder is taken as Git, also when it is a
  worktree of a repository that is a Jujutsu one here.
- Still local-only: **Check Out Pull Request for Review…** (`pr.review`;
  it makes a worktree on this Mac), PR Review's "checked out here" matching (`local_repos`
  lists local worktrees only: PR Review reads files and runs language
  servers on that checkout), so the review-comment monitor cannot be
  turned on for a host folder, and with it the `tempest-pr` channel for
  host Claude tabs: that needs `pr-channel.sock` reachable from the host
  (an ssh `-R` stream-local forward, as `agent_forwards` keeps for the
  SSH agent). Auto-archive of a merged pull request's worktree finds no
  local worktree for a host folder and ends the watch without archiving, so
  the Session panel does not offer it there.

## The Session panel for a host folder

`tempest-history/src/remote.rs` reads a session where it is; the panel
(`tempest-panels/src/session_panel.rs`) and the editor's session change marks
get it as a `HostSession` from `AppCore::host_session` (`app_view/hosts.rs`).

- **The transcript stays on the host.** One `/bin/sh` script per look
  (`TRANSCRIPT`; `VIBE` for Mistral Vibe's folder of files) finds it, and sends
  the bytes from the offset already read. They are taken in as they come and
  only what was gathered is kept, in memory: nothing is written to this Mac
  but a copy of a Vibe session, in a temporary folder for this user alone,
  while it is parsed. Another inode, or a shorter file, is read from its start. A
  look reads 16 MB at most (`CHUNKS_PER_LOOK`), a long transcript over several.
  A compressed rollout and a Vibe session are read whole, up to 64 MB.
  No helpers are needed there.
- **One question at a time** (`host_asked`): a host slower than the 3 s polling
  would otherwise have every answer thrown away as out of date. Nothing is
  asked while the panel is hidden or covered (`SessionPanel::hide`).
- **Branch and changes** are asked for every 15 s (`RemoteGit::branch_and_changes`),
  since the sidebar has only times for a host's worktrees. They and the
  transcript are read apart: one failing takes nothing from the other, nor
  from what was read before. `linguist-generated` in a `.gitattributes` is not
  looked at, so the totals can differ from a worktree's here.
- **Out of reach**: the reason is shown above what was last read, which stays.
- **Not trusted with this Mac**: session ids are validated again before they
  are given to a script; a path in a transcript becomes `ssh://<machine>/…`
  (`session_path` in `app_view/history.rs`), so it can only open there; the
  file of a shown page is left out and looked-up addresses are kept only if
  they are `http(s)` (`distrust`).
- **Change marks** of a file the session changed come from Claude's backup on
  the host or from undoing the session's edits, else from the last commit.
- **Whose pull request**: only Claude's and Codex's sessions tell which ones
  they opened (`lists_only_opened_prs`). What the others mention is shown, but
  ties the pull request to no worktree or agent (`note_mentioned_prs`), here as
  on a host: Auto-fix would send its feedback to an agent it is no matter of.
  A command counts when it runs `gh pr create`, not when it only names it
  (`insights/shell.rs`), and only when it is plain that what it printed is what
  it opened: not after a `gh pr view` that may have printed another.
- **A Vibe session** is read as it was when its files were listed (`VIBE`, then
  `VIBE_PARTS`), so one written to all the time is still read. Only a file that
  was replaced or written over meanwhile (its `cksum` tells) makes a look begin
  again, three times at most.
- Not there: hosts that run Windows (the panel says so: `HostFs` and
  `RemoteGit` are POSIX only), the change reviews run on the host, plans in the Markdown viewer
  (they open in the editor), and finding pull requests in transcripts of
  sessions that are not in front (`discover_session_prs`; the branch is still
  matched).

## Host helpers: where they come from and where they go

- **Install location on the host**: `~/.local/share/tempest/bin/tempest` and
  `~/.local/share/tempest/bin/tempest-hook` (`0755`). Runtime hook/MCP files go
  in `~/.local/share/tempest/runtime/` (`0700`/`0600`), shown pages in
  `~/.local/share/tempest/mcp-pages/`, staged multi-line agent messages in
  `~/.local/share/tempest/messages/` (`0700`/`0600`, written inside the
  zero-disclosure bound-channel send helper after verifying non-writable
  ancestors, pruned on subsequent successful multi-line sends after 24 h / 50
  files, unlinked on pre-dispatch errors or definite refusals, and preserved
  on ambiguous post-dispatch disconnects), and agent inboxes in
  `~/.local/share/tempest/inbox/`.
- **Supported targets**: `linux-x86_64` (`x86_64-unknown-linux-musl`),
  `linux-aarch64` (`aarch64-unknown-linux-musl`), `darwin-aarch64`
  (`aarch64-apple-darwin`), and `darwin-x86_64` (`x86_64-apple-darwin`).
- **Binary resolution order** (`tempest-core::host_helpers::resolve_helper_binaries`):
  1. `TEMPEST_HOST_HELPERS_DIR` override directory (for development and tests).
  2. This Tempest installation's own `tempest` and `tempest-hook` beside
     `tempest-app`, when the host has the same OS and architecture as this Mac.
  3. Bundled helpers under `Contents/Resources/host-helpers/<target>/`, if present.
  4. Verified local cache under `<config_dir>/host-helpers/<version>/<target>/`.
  5. GitHub release `v<version>` asset `tempest-helpers-<target>.tar.gz`,
     downloaded on this Mac (`TEMPEST_HOST_HELPERS_FEED` overrides the URL for
     tests), verified against `SHA256SUMS` (or the asset's GitHub SHA-256
     digest; downloads without a SHA-256 are refused), and safely unpacked
     (rejecting traversal, symlinks, and unexpected entries).
- **Transfer**: uploaded from the Mac over herdr-core's `machine.exec` in
  1 MiB chunks (so the remote host needs no outbound internet and no second SSH
  login), staged in a private `0700` directory, checksum-verified on the host
  (SHA-256, falling back to POSIX `cksum`), `chmod 755`, and atomically `mv`ed
  into `~/.local/share/tempest/bin/`.
- **Version check**: probing runs `tempest --version` and `tempest-hook --version`
  read-only when a host connects. If either version differs from the app's
  version, Tempest does not silently overwrite it; agents fall back to hookless
  mode until the user approves **Update Helpers…**.

## MCP tools on host agents

When `tempest mcp` runs on a host (`TEMPEST_HOST_MACHINE` set), it connects to
the host's herdr-core via `HC_TERMINAL_SOCKET`, stores its data under
`~/.local/share/tempest/`, and honors the Mac's `mcpTools` setting passed via
`TEMPEST_MCP_TOOLS`:

- **Working on the host**:
  - `show_webpage`, `show_markdown`, `show_mermaid_diagram`: rendered into
    `~/.local/share/tempest/mcp-pages/<uuid>.html` on the host; `tempest.show`
    is set to `<counter>:id:<uuid>` (never a raw file path). The Mac fetches
    only that validated UUID from the host via `tempest read-remote-page` (or
    Python 3 `O_NOFOLLOW | O_NONBLOCK`, failing closed without a safe reader),
    mirrors it into `<config_dir>/mcp-pages/remote/<machine>/<uuid>.html`, and
    opens or reloads it in a confined opaque-origin browser pane beside the host
    agent tab.
  - `launch_agent`: launches a new coding agent on that same host (defaulting
    to the caller's folder, or an explicit absolute path / `ssh://<same_machine>/…`
    directory on that host) with full hooks and MCP tools; the Mac adopts the
    new terminal as a tab via herdr-core's `created` event.
  - `list_agents`, `agent_whoami`, `send_agent_message`, `reply_to_agent`,
    `read_agent_output`, `wait_for_agent`, `get_agent_messages`: operate on
    agents running on that host in this Tempest session.
  - `browser_*` MCP tools (`browser_tabs`, `browser_open`, `browser_navigate`,
    `browser_snapshot`, `browser_screenshot`, `browser_console`, `browser_click`,
    `browser_type`, `browser_press`, `browser_wait`, `browser_request_user`,
    `browser_eval`, `browser_close`, `browser_forward`, `browser_forwards`,
    `browser_unforward`) and matching `tempest browser …` CLI commands: relayed
    over the existing `herdr-core` link via short-lived docs
    (`tempest-brq-<id>` / `tempest-brp-<id>`, with AEAD-encrypted chunks
    bounded below `herdr-core`'s 1 MiB doc cap) and the calling terminal's
    `tempest.browser-rpc` label without opening any extra socket or reverse
    tunnel. Every host terminal or agent launched by Tempest on the Mac receives
    a Mac-minted per-terminal capability in `TEMPEST_BROWSER_TOKEN`
    (`<grant_id>.<secret>`, held only in process `env`, never in `hc` labels or
    docs, and never inherited by host-launched child agents); requests, ACKs,
    responses, chunks, and manifests are `CHACHA20_POLY1305` AEAD-encrypted and
    bound to `(grant_id, req_id, dir, index)` with non-evicting replay tracking,
    strict ACK CAS version `0`, and `(target, machine_id)`-pinned publication so
    neither a sibling worktree on the same host core nor a machine alias rebind
    can read, forge, or cross boundaries. Loopback URLs automatically set up or
    reuse a port forward from the worktree's host.
  - `start_change_review`, `wait_for_change_review`, `handle_follow_up` and the
    `change-review` prompt, as `TEMPEST_CHANGE_REVIEW` says: the review runs on
    the host (`change-review.md`, "On SSH hosts").
  - `archive_worktree`: deletes the caller's worktree on that host (see "An agent
    archiving its worktree there" below).
- **Refused with a clear error (`unsupported_on_host`)**:
  - `list_repos`, `list_worktrees` (`list_workspaces`), `create_worktree`
    (`create_workspace`): host folders are opened individually and have no
    managed Tempest repository or worktree creation on the host.
  - Cross-host targets (`ssh://<other_machine>/…` or replying to an agent on
    another machine) are refused with `cross_host_unsupported` / clear
    `agent_not_found` messages.

## An agent archiving its worktree there

`archive_worktree` on a host goes as it does here (`terminals-and-agents.md`, "An
agent archiving its worktree": the labels, what has to be confirmed and for how
long), with these differences:

- **The app deletes the worktree as the sidebar's × does** (`HostDeletion::run`,
  shared with `remove_host_worktree`), always keeping the branch. No archive script
  runs: a repository's is written for this Mac, and × runs none either.
- **Which worktree it is comes from this Mac**: the folder of the terminal's tab, or
  without one its label's, and only if it is kept on the machine in the terminal's
  address. A plain folder, a main checkout and one that holds others are refused,
  also where another folder in the sidebar is in it only by a link.
  What a program on a host can bring about here by asking is that the tabs of a
  folder there close and the ticket linked to it moves to Done.
- **A request is timed by the host's clock**, which can be minutes off from the one
  here. So whether it has lapsed is known only once the host was asked what time it
  is (`host_worktrees::clock_ahead`), and never decided before. It stands for 40
  seconds and the tool waits 50 (`HOST_REQUEST_LIFETIME`, `HOST_ANSWER_WAIT`), as
  git is asked over the line; some agents give up on a tool after a minute.
- **What would be lost is asked with one `BoundHcRunner`** (`work_to_lose`) that the
  deletion then uses too, so both are about the same machine. `HostRemoval` says what
  was confirmed (`Clean` for one with nothing to lose, which Git would keep if it has
  submodules), and `remove_worktree` looks for the rest once more after the
  terminals have ended. A worktree that is kept then gets its tabs back
  (`set_worktree_aside`, `put_worktree_back`) and stays in the sidebar meanwhile,
  unlike with ×, whose tabs are closed for good.
- `remove_worktree` refuses one that holds other worktrees of its repository
  (`held_in`), for × as well: Git deletes those in an ignored folder without a word.
  × looks for them before it asks the user (`check_holds_no_others`), so that no tab
  is closed for a worktree that stays. It also refuses when it cannot tell, unless the
  folder and its repository are both gone: then only the sidebar's entry is left.
- **Answers on one terminal are written one at a time** (`archive_answering`), each
  after another look at the request there: a late answer to an older request is dropped.
  What an earlier answer told (`archives_told`, by ID with the address it was told at, as
  another terminal can have the ID by then) stops counting when the next request is
  decided on, not when that one's answer is written, and does not count at all if the
  agent has asked again before it is known to be there: it may not have read it.
- **The terminals looked at are those of that machine** (`SessionHost::hosted_on`), and
  all of them: `hosted()` has one for each ID, and the one here if a host has the same
  ID, so that a busy tab would not be told of. Two can have one ID on one machine too: a
  renamed worktree's terminal keeps its old path in its label while its tab starts
  another. Only the one a tab shows (`is_hosted`) is taken at the tab's word. Another
  that the tab and its label put in two places is told of in both, under its own name,
  and ends with neither (`WorktreeTerminal::is_sure`): it may be in the other.
- **What is told of busy tabs is cleaned all at once** (`BusyTab::secrets_in`, then
  `without_secrets`): a password that one name tells to be one can be repeated in
  another, and the folders above an unsaved file can tell that its name is one. The tool
  cleans it again with what its own worktree's path tells, as the app that answers can
  be older.
- Keep's cleanup of a fan-out run asks about no contestant that holds a worktree. After
  the answer it goes one by one: `check_removal` looks for all that `remove_worktree`
  would keep it for before its tabs are closed, as those do not come back.

## Port forwarding into browser panes

`herdr-core` (`hc 0.1.22`) does not carry TCP port forwarding, so Tempest
supervises the user's own `ssh -N -L` to `Machine.target` off the main thread
(`tempest-core::port_forward`, `tempest-app/src/app_view/port_forwards.rs`):

- **No listening socket in `Tempest.app`**: `ssh` itself owns the local
  listener, invoked in its own process group with `-N -T -o BatchMode=yes
  -o ForkAfterAuthentication=no -o ExitOnForwardFailure=yes -o GatewayPorts=no
  -o ControlMaster=no -o ControlPath=none -o ControlPersist=no
  -o ServerAliveInterval=15 -o ServerAliveCountMax=3 -o ConnectTimeout=10
  -o LogLevel=DEBUG2` and explicit loopback forwards
  `-L 127.0.0.1:<local>:127.0.0.1:<remote>` (plus
  `-L [::1]:<local>:127.0.0.1:<remote>` when IPv6 loopback is available).
  Local port probing uses short non-listening `connect()` checks before letting
  `ssh` bind authoritatively; readiness confirms our child bound `127.0.0.1`
  (and records whether `::1` actually bound) and requires an affirmative
  `open confirm` (refusing unconfirmed resets/timeouts as `HostUnreachable`)
  on a probe connection. The remote target is always `127.0.0.1:<port>` on the
  host — never another host on the remote network.
- **WebKit default-deny confinement**: host-worktree isolated agent tabs (and
  forwarded host tabs) enforce a strict default-deny destination allowlist
  (blocking all unforwarded loopback spellings AND arbitrary DNS hostnames that
  could resolve to Mac loopback, admitting only confirmed active forwarded
  `(family, port)` listeners plus explicitly approved non-loopback origins)
  across main frames, subframes, redirects, and subresources (`fetch`, XHR,
  images, scripts, WebSockets) via both `WKNavigationDelegate` and
  WebKit-parser-safe `WKContentRuleList` rules (no `|` or `{m,n}`). Revocation
  synchronously installs a pre-compiled deny-all rule list, calls `stopLoading`,
  and blanks affected tabs BEFORE tearing down `ssh`, and both ordinary and
  persistent isolated host tabs persist logical remote URLs and restore blank
  with the **Forward & Open** banner.
- **Local port choice**: prefers `remote_port` so `localhost:3000` stays
  consistent in links and redirects; if taken on this Mac or claimed by another
  forward, picks a free unprivileged port (`>= 1024`) and surfaces the remapping
  plainly in the toolbar badge (`host:3000 → :3001`), notice, and agent replies.
- **Ownership, lifetime, and session restore**: forwards are process-wide state
  on `AppCore` (`PortForwardTable` + supervised handles), keyed per
  `(worktree, machine, remote_port)`. Non-manual tab forwards end after a 15 s
  grace period once their last browser tab closes or navigates away; all
  forwards for a worktree end immediately when it is archived/forgotten; host
  disconnect stops the `ssh` process (keeping tab-backed forwards as
  `HostDisconnected` to auto-reconnect when the host comes back, and removing
  tabless forwards); removing a host or changing its SSH target drops its
  forwards; quitting Tempest (`request_quit` / `Drop for AppCore`) stops and
  reaps every `ssh` child. **Session restore**: forwards are intentionally
  *not* auto-restored on app launch (avoiding surprise background SSH tunnels
  or stale remapped ports); restored host-worktree browser tabs on `localhost`
  never hit this Mac's loopback and instead show the one-click **Forward & Open**
  offer bar.
- **Agent security policy**: default-on for a host worktree's own host,
  loopback targets only, and unprivileged ports (`1024–65535`), capped at 16
  per worktree / 64 total, with a per-host **Allow agents to forward ports**
  switch in Settings → SSH Hosts (`hostSettings.<machine>.disableAgentPortForwards`
  in `hosts.json`, default `false`). Privileged ports (`< 1024`) require manual
  forwarding by the user. `NavigationGate` confines a host-worktree agent tab's
  loopback origins strictly to its own worktree's active forwarded local ports,
  so a remote page or agent can never pivot to unforwarded Mac loopback
  services or another host's forwards.

## Keys (Keychain environment variables)

- By default, **no Keychain value is ever sent to any SSH host**.
- Settings → SSH Hosts has a per-host checkbox **Send Keychain keys to agents**
  (stored as `hostSettings.<machine>.forwardKeys` + `forwardKeysTarget` in
  `hosts.json`, default `false`). Turning it on shows a warning confirmation
  naming the configured variables and the exact SSH target, and binds the grant
  to that target; turning it off takes effect immediately and invalidates any
  cached or in-flight launches. If `hc`'s registration for that name is replaced
  with a different SSH target, forwarding is automatically revoked. Removing a
  host deletes its `hostSettings` entry so a later host with the same name never
  inherits it.
- When enabled, values are read from the Mac's Keychain in memory at launch and
  passed only in `RunParams.env` (never on the command line or in any file on
  disk), together with `TEMPEST_AGENT_ENV_NAMES` so `tempest` on the host
  strips them before running child tools. The one exception is a change review,
  which hands them to its own runs of the kind of agent that was given them.
- **Claude on a macOS host.** Over ssh the host's login Keychain is locked
  (`security` says "User interaction is not allowed"), so Claude Code falls
  back to `~/.claude/.credentials.json` there. That file goes stale once the
  Keychain copy's refresh token rotates, and Claude then reports "Remote
  managed settings failed to load (authentication rejected (401))". The
  cure is a `CLAUDE_CODE_OAUTH_TOKEN` (from `claude setup-token`) in
  Settings → Environment → Claude (`claudeEnvVarNames`), forwarded with
  this checkbox.
- **Current `herdr-core` (`hc 0.1.22`) transport limit**: Tempest verifies the
  live `Machine.target` and atomic launch-epoch guard immediately before
  dispatching `terminal.run` and before every `machine.exec` stage during helper
  installation. Because `hc 0.1.22` routes `terminal.run` and `machine.exec`
  strictly by mutable machine alias (`on`) without an `expected_target` or
  opaque per-registration `machine_id` parameter, closing the microsecond
  TOCTOU window if an alias is externally removed and re-added between
  `machine.list` and `terminal.run`/`machine.exec` requires `herdr-core` to
  accept an `expected_target` or opaque `machine_id` on those RPCs.

## SSH agent (git on the host with this Mac's keys)

A host's own key is often passphrase-protected, and the programs herdr-core
runs there have no ssh-agent to unlock it, so `git clone`/`fetch`/`push`
over ssh fail there with `Permission denied (publickey)` (as cloning for a
new worktree did). The per-host checkbox **Forward SSH agent** in Settings →
SSH Hosts lets git there use this Mac's agent instead.

| Part | Where | Does |
| --- | --- | --- |
| `tempest-core::hosts` | `HostSettings::{forward_agent, forward_agent_target, forward_agent_socket}`, `forward_agent_socket_for`, `set_forward_agent_for`, `revoke_forward_agent_if_target_changed` | The grant: off by default, bound to the exact SSH target like `forwardKeys`, revoked when the target changes, gone with the host; with the path programs there are given. |
| `tempest-core::port_forward::agent` | `AGENT_LINK_SCRIPT`, `socket_name`, `socket_path`, `build_agent_forward_args`, `AgentTunnel` | The forwarding session and the link it keeps there. |
| `tempest-app/src/app_view/agent_forwards.rs` | `AppCore::supervise_agent_forwards`, `resolve_agent_socket`, `allow_agent_forward`, `disallow_agent_forward` | One session per allowed, connected, ssh-reached (not `via`) host, checked on every machine-list tick (3 s), started again when it ends (at once, then backing off to 5 min), stopped when turned off, when the host goes, and whenever herdr-core cannot be asked for its machines, or its connection closed before what it said was handled (`machines_verified`). That its connection ended stops them at once, not at the next tick (`machines_unverified`, from `session_host_lost` and from any look that finds it closed); after a reconnect they wait for a regular look to be answered. The `ssh` processes are in `port_forward_tracker`, so quitting ends them. |
| `tempest-app/src/host_fs.rs` | `set_agent_socket`, `agent_socket`, `agent_env` | Process-wide map of machine → path there, kept in step with the settings by the supervisor, read where git or a terminal starts on a host. |

- **OpenSSH's own forwarding, not a socket tunnel.** The session is
  `ssh -T -o ForwardAgent=<SSH_AUTH_SOCK here> -o ClearAllForwardings=yes
  -o RemoteCommand=none … -- <target> "/bin/sh -c '<AGENT_LINK_SCRIPT>'
  tempest-agent <path>"`. A raw `-R` of the agent socket would hide from
  the agent that requests come from a forwarded session, losing the
  restrictions OpenSSH's agent applies to those (`session-bind`, refusing
  remote PKCS#11/FIDO provider loads). `ClearAllForwardings` keeps the
  user's `LocalForward`/`RemoteForward`/`DynamicForward` from ssh_config
  out of this session.
- **The link.** sshd makes the session's agent socket at a path of its
  own; the script points the fixed path at it (`ln -s` to a temporary name,
  then `mv -f`), prints `TEMPEST-AGENT-READY` (`TEMPEST-AGENT-NONE` if sshd
  gave the session no agent: `AllowAgentForwarding`), and waits on its
  input. Tempest holds the session's stdin open; closing it (stop, quit,
  crash) ends `cat`, and the script removes the link if it still points at
  its own socket, so a newer session's link is left alone. Anything at the
  path that is not a link or socket is refused, never removed.
- **The path** is `~/.local/share/tempest/ssh-agent/<client id>-<hash of
  machine name>.sock`, in a directory made `0700`: one per installation
  and machine name, so two names for the same account never take each
  other's link. It is worked out when the setting is turned on (the host
  is asked for `$HOME`; the client id is made then if hosts were only ever
  added with `hc machine add`) and kept in `hosts.json`, so terminals
  started before the session is up, including at startup, are given it.
  Only plain characters are allowed in it (it goes into a remote command).
- **Who is given it**: `HcRunner` (clone, fetch, worktree add for new
  worktrees, and the repository sync), `RemoteGit` (the Git view's fetch,
  pull and push), and terminals and agents started by `host_terminal_for`
  (not editor tabs). Terminals already running when it is turned on do not
  get it. The variable is a path only; no key leaves this Mac.
- **Starts and stops.** Each start has a cancel flag, set when its entry is
  dropped (turned off, host gone, unverified, replaced); the start checks it
  while waiting and puts its tunnel in `agent_tunnels` only under the lock
  and only if not cancelled, and stops find tunnels by generation, so a
  turned-off forward never comes up late and an old start never replaces a
  new one.
- **Trust**: while the session runs, anyone with root on the host can use
  the agent. The confirmation says so.
- **Testing**: `agent_forwards::tests` runs it against a scratch host with a
  fake `ssh` (`AppCore::agent_forward_ssh`) that runs the session's command
  locally with the scratch home and a stand-in agent socket, and a fake
  agent path (`agent_forward_local`), so it never touches `SSH_AUTH_SOCK` or
  the real home. A scratch host reached through `--via` has no ssh target,
  so the test gives the machine one.
- A clone refused with `Permission denied (publickey)` gets a hint in the
  New Worktree dialog (`host_repos::agent_hint`): turn the setting on, why
  the forward is not running, or, for a `via` host, set up credentials
  there.

## What comes back from a host is not trusted with this machine

herdr-core forwards a remote terminal's labels, and the remote machine can set
them. `Hosted::from_terminal` takes a remote terminal only for a folder on its
own machine (the machine in its address):
- Remote session ids are strictly validated (`validate_remote_session_id`:
  alphanumeric/dash/underscore for Claude/Codex/Antigravity; absolute path
  without `..` or control chars for Pi) and are **never** opened on the local
  Mac (`open-plan` remains disabled on host folders; the Session panel reads
  the session on its host).
- Remote `tempest.show` labels accept **only** `<counter>:id:<strict-uuid>`.
  Arbitrary file paths from a host are ignored; the Mac fetches only
  `$HOME/.local/share/tempest/mcp-pages/<uuid>.html` from that machine and
  writes it into its own isolated `mcp-pages/remote/<machine>/<uuid>.html`.

## Quitting, closing, removing

- "Stop sessions on quit" stops what runs on this machine. What runs on a
  host is never stopped by a quit (`SessionHost::close_all` skips remote
  addresses, and the busy question does not count them).
- Closing a tab ends its program, if the host is in reach. If it is not,
  the program runs on, and is given a tab again the next time the folder
  is opened with the host connected (`adopt_running_terminals`).
- A folder with open terminals cannot be removed while its host is out of
  reach, for the same reason. Removing a host leaves what runs there
  running, by design; adding it again shows it again.

## Losing the line

Found by experiment with hc 0.1.22, and pinned by tests in
`tempest-hc/tests/core.rs`:

- While a machine is `unreachable`, its terminals are **not listed** and no
  event says they were removed. Absence from the list does not mean a
  program ended. This is why `connect_terminal` waits for the machine
  first, and then believes "not there" only from a `terminal.list` answer
  that itself shows the machine connected (`list_with_machines`): looking
  at once, or after the line dropped again, would find nothing and start
  the program a second time. For the same reason a restored tab of a host
  folder always keeps its terminal id (`select_worktree`), where a local
  tab whose terminal is not listed gets a new one.
- `terminal.run` and `machine.exec` are refused with kind `unavailable`. So
  is a call that was under way when the line was lost, which may have been
  carried out: only the words differ (`lost the line to box during the call`,
  not `box is unreachable: …`), and `HcError::may_be_done` goes by them.
- An attach stream that was open stays open and carries on when the line
  is back. Nothing has to reattach.
- Removing a machine ends its streams and listings here and leaves the
  programs running there.

## Adding a folder

Add a Folder (`open_add_host_folder`) fills in the host's `$HOME` (asked
as `printf %s/`, since herdr-core trims the end of what a program prints
and a home may end in a space) and lists, under the field, folders there
(`app_view/host_folder_picker.rs`). `hosts::folder_query` splits the field
at its last `/` into the folder and the start of a name (for network shares,
only once `//server/share/` is reached, and `parent_of` stops at the share
root); the host is asked
only for folders that begin with it (`folder_glob`: ASCII letters in either
case, pattern characters quoted) and at most `FOLDER_LIST_LIMIT` (10) of
them, then a `/` record if there were more (`LIST_FOLDERS_SCRIPT` over
`exec_argv`, after a 150 ms pause in typing). `HostFolderList::covers`
narrows a complete listing locally as the name grows, and asks again for a
listing that had more, failed, or left out hidden folders when a `.` is
typed. Each listing gets a number from one counter for every dialog, and a
reply is shown only if it is the number the open dialog last asked for: a
late reply from another host's dialog, or from an earlier visit, is
dropped. `matching_folders` filters locally (case folded a character at a
time; trailing spaces are kept). Tab in the field (`dialog_key` asks
`complete_host_folder` before the modal's Tab trap) always stays in the
field, and completes only with the caret at the end and every match known
(no `more`). While the dialog is busy adding, rows and Tab change nothing.
Adding still checks `test -d` on submit, and keeps trailing spaces.

## Adding a host

`machine.add` dials and checks that hc answers. It is refused with
`hc_missing` or `incompatible` when the machine has none, or one too old;
only then does the dialog offer "Install and Add", which runs
`hc machine add --install` (the API cannot copy hc; the command line can).
Nothing is ever installed without that click.

A host that needs a typed password or code ends up `needs_login`; ssh asks
on a terminal, so the Settings page copies `hc machine login <name>` to run
in a Tempest terminal (where `hc` reaches this core through
`HC_TERMINAL_SOCKET`).

## Testing without a real host

`add_machine_via` with a script as the command gives a second core in a
scratch state directory, reached exactly as one over ssh is. The `Far`
helpers in `tempest-hc/tests/core.rs` and `tempest-term/src/hosted.rs`
do this, and can cut the line (`pkill -P` of the script's noted pid) or
make the machine unreachable (a flag file the script checks).

For a smoke run of the app: add such a machine to the `tempest3-smoke`
session with `HC_SESSION=tempest3-smoke hc machine add --via 'sh -c' --name
loop --session tempest3-smoke-far`, write a `hosts.json` naming a folder on
`loop` into the scratch config directory, and run without
`TEMPEST_NO_DAEMON`. Afterwards remove the machine and stop both cores
(`hc server stop` with each `HC_SESSION`).

## Moving a local worktree to a host

**Move Worktree to Host…** (`worktree.move-to-host`, in-app only — intentionally no CLI command or MCP tool) moves a local Git worktree's branch and agent session from this Mac to a linked checkout on a connected SSH host (`tempest-core::move_to_host`, `tempest-app/src/app_view/move_to_host.rs`):

- **Preflight & safety invariants**: refuses unreachable hosts, unlinked repositories, detached HEAD, unborn branches, the repository's default branch (and shared remote's default branch), missing shared remotes (local filesystem paths never match), dirty worktrees unless the user explicitly opts in to a WIP commit (file list shown; gitignored files such as `.env` are never committed or copied), and busy/permission-waiting agents (offering **Wait for Agent to Finish**, reacting via `AppCore` notifications with no polling).
- **Git transport**: pushes locally with `-c push.default=nothing push -- <remote> refs/heads/<branch>:refs/heads/<branch>` (never `--force`, never the default branch), fetches the shared remote on the host, creates the worktree via `host_worktrees::create_worktree` (running the repository's prepare script), and verifies the host worktree's `HEAD` equals the pushed commit before carrying the agent on. A half-finished move can be retried/resumed (reusing a clean existing host worktree on the branch) or abandoned (`abandon_host_worktree`); any pushed branch remains on the remote and is stated plainly.
- **Agent carry-on**:
  - By default starts a fresh agent of the same kind on the host with a structured hand-off prompt (branch, commit, recent commits, last user request and assistant summary read off-thread via `tempest-history`, and WIP note).
  - Opt-in exact session resume is offered only for agents proved with the real CLI: **Claude Code** (`~/.claude/projects/<encoded(host_cwd)>/<id>.jsonl` with `cwd` rewritten, resumed via `--resume <id>`) and **Pi** (`~/.pi/agent/sessions/--<encoded(host_cwd)>--/<file>.jsonl` with the required string `"session"` header `cwd` verified and rewritten, resumed via `--session <path>`). Consent defaults off, names the file and discloses that its conversation contents will be stored on the host at the exact destination path, binds to that destination and the preflight local transcript SHA-256, and resets on host switch, preflight refresh, or drift. **Host dependency: Python 3.6+** (`python3`, required for `dir_fd`-based `O_DIRECTORY | O_NOFOLLOW` traversal, `O_CREAT | O_EXCL` staging, `os.link` no-clobber publication, post-link FD+SHA-256 verification, and the FD-bound strict pre-launch probe — guarantees the existing `file_write` helper cannot provide). Move preflight checks `python3` ≥ 3.6 and greys out the exact-resume checkbox with the reason when it is missing or too old instead of failing mid-move. Transcripts are read locally with `O_NOFOLLOW | O_NONBLOCK` + root/inode/ownership checks and incremental output bounds, streamed over `machine.exec` stdin (never `argv`), verified by SHA-256, and published atomically without clobbering (`os.link`, accepting identical retries and refusing to overwrite different host transcripts) with `0600` permissions; cleanup removes only caller-reserved temporary staging files and never deletes an uncertain final transcript. On any copy, strict pre-launch probe, or launch failure, Tempest fails closed (no automatic downgrade), leaves the local agent intact, reports what failed, and offers an explicit **Continue with Hand-off Prompt** button (clearly recorded as a hand-off, never as exact resume). **Codex** and **Antigravity** always use the hand-off prompt.
- **Local retention, handover, and multi-window coordination**: the local worktree is kept on disk and recorded in `moved-worktrees.json` (`AppCore::moved_worktrees`, migrated on directory rename and cleared on archive or host removal), shown as a clickable **Moved to `<host>`** badge in the sidebar and toolbar to jump to the host folder. The local agent is stopped **only after** the host agent tab fires `TerminalViewEvent::Started` (`AppCore::pending_move_handovers`); if starting the host agent fails, the local agent stays running. `AppCore::moves_in_flight` prevents a second window on the same worktree from starting a doubled move, and completing a move closes stale move dialogs for that worktree in other windows.

## Not built

From the design agreed for tempest2's `ssh-remotes` workspace (its
`AI_DOCS/ssh-hosts.md`): jj view, the pull-request pieces listed under
"Pull requests for a host folder", moving a session
host → Mac or host → host, detecting a dev server's port automatically from
terminal output, history and AI Context for host sessions.

Of worktrees on hosts and placement, which are built: `list_worktrees` does
not list host worktrees, the command line does not clone a repository onto
a host, and From Issue, From PR and Scheduled Work make worktrees on this
Mac only; `.worktreeinclude`
and archive scripts are not run on a host; the Worktree Manager does not
cover host worktrees; `jj` itself (workspaces, bookmarks, the jj
view) is not used on hosts, and Jujutsu repositories without a `.git` folder are
not placed.
Fan-out contestants on hosts cannot open a pull request from Agent Runs
(the worktree identity that guards it is checked on local paths only;
selecting the host folder and using Create Pull Request works),
are left out of the side-by-side file compare, and are not archived (no
archive script, no archive lock) but deleted.

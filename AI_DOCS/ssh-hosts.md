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
| `tempest-core::hosts` | host paths, `HostFolders` (`hosts.json`), `ssh_config_hosts`, `login_line`, `agent_command`, `remote_editor_command`, `posix_cksum`, POSIX listing/stat/pre-save/create/delete/git-toplevel scripts and parsers | Everything that needs no UI and no core. |
| `tempest-core::vcs::git_changes` | `GitHost`, `LocalGit`, `GitChanges::on_host` | Backend-neutral Git operations shared between local worktrees and hosts. |
| `tempest-app/src/host_fs.rs` | `HostFs`, `RemoteGit` | Remote directory listing, symlink-safe create/delete, paged `file.read`/`file.write` with pre-save checksum checks, stat polling, and Git execution over `HcClient` (rebindable across core reconnects). |
| `tempest-app/src/app_view/hosts.rs` | sidebar section, toolbar, dialogs, Settings page, `host_terminal_for` | The app's side. |

Tempest keeps no list of machines: herdr-core's is the list (`machine.list`,
asked every three seconds). Tempest keeps only the folders the user added on
them, in `hosts.json` beside the settings.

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

Host worktrees are not in `AppView::worktrees` and have no repository.
Code that looks a worktree up there finds nothing, which is what keeps
local-only features away from them; `refused_on_host` turns the commands
that are still local-only (`LOCAL_ONLY`: scripts, pull requests, Find in
Files, the Session panel, workspace Claude settings) into a notice. If you
add a command that reads local-only state for the worktree, add it to that
list. The things that follow the selection by themselves are guarded where
they start: `refresh_scripts`, `find_changed`, the Session panel
(`select_worktree` closes Find, while keeping the Files sidebar open).

`SessionStateStore::load` drops saved worktrees whose directory is gone; a
host path is exempt, and goes when the folder is removed
(`forget_worktree`).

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
  In-memory whitespace save actions run on save; local LSP, import links and
  external formatters are skipped. Committed-content gutter change markers and
  the baseline diff overlay fetch `HEAD:./<name>` via `git show` on the host.
  Terminal editors (`nvim`, `vim`, `hx`, etc.) run on the host through
  `hosts::remote_editor_command` (`login_line`); local GUI editors (`code`,
  `zed`) fall back to the built-in editor.
- **Go to File (`⌘P`) and Open Recent File (`⌘E`)**: Go to File lists files on
  the host via `git ls-files -z` (or `find` pruning `DEFAULT_IGNORED_DIRS`
  outside Git), capped at `MAX_FILES`.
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

Host file operations require a POSIX `/bin/sh` host (Linux, macOS, WSL);
native Windows SSH hosts are not supported yet.

## What runs there

- A shell tab is the machine's own shell (`argv` empty).
- An agent tab is the agent as it is installed there, started through the
  login shell so that its start-up files have set `PATH`
  (`hosts::agent_command`). The settings' extra arguments are passed.
  Nothing else of this machine is: no hooks, no MCP server, no keys, no
  `TEMPEST_*` variables. Those are files and secrets here, and
  `tempest-hook` and `tempest` are not on the host.
- The login shell may be fish, which reads quotes its own way. So it is
  given a fixed line (`exec /bin/sh -c "$TEMPEST_RUN"`) and the command
  travels in that variable, quoted for `/bin/sh`, which unsets it again
  (`hosts::login_line`, tested against fish when it is installed).
- So an agent on a host reports no status (no activity dots, no Attention
  entry) and its session id is not known; "Continue" resumes its last
  conversation in the folder.

## What comes back from a host is not trusted with this machine

herdr-core forwards a remote terminal's labels, and the remote machine can
set them. `Hosted::from_terminal` takes a remote terminal only for a folder
on its own machine (the machine in its address), and neither a session id,
a transcript path nor a page to show (`SHOW`) is taken from one: each
names a file, and the file would be read here.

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
- `terminal.run` and `machine.exec` are refused with kind `unavailable`.
- An attach stream that was open stays open and carries on when the line
  is back. Nothing has to reattach.
- Removing a machine ends its streams and listings here and leaves the
  programs running there.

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

## Not built

From the design agreed for tempest2's `ssh-remotes` workspace (its
`AI_DOCS/ssh-hosts.md`): hooks and MCP for agents on hosts, per-host
switches for keys, managed clones and real worktrees on hosts, Find in
Files, jj view, external formatters and LSP over the line, scripts and pull
requests for host folders, a machine pool with automatic placement, moving
a session between machines, port forwarding into browser panes, history and
AI Context for host sessions.

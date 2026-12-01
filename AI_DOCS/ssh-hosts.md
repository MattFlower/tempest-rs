# SSH hosts

Terminals and agents on another machine, reached with ssh. Read
`terminals-and-agents.md` first: a host is one of herdr-core's `machine`s,
and a terminal there is an ordinary hosted terminal whose address is
`machine/t7`.

## Who does what

| Part | Where | Does |
| --- | --- | --- |
| herdr-core (`hc`) | external | Dials the machine over ssh (the user's own `ssh`, config, agent, jump hosts), runs a core there, lists its terminals among ours, carries attach streams, redials when the line drops, resumes a stream that was open. |
| `tempest-hc` | `Machine`, `machines`, `add_machine`, `connect_machine`, `remove_machine`, `exec`, `RunParams::on` | The API calls. `add_machine_via` reaches a machine through a command instead of ssh; the tests use it. |
| `tempest-term::hosted` | `OpenSpec::machine`, `await_machine`, `waiting_line` | A terminal for a machine waits until herdr-core has a line to it before it looks for, or starts, its program. |
| `tempest-core::hosts` | host paths, `HostFolders` (`hosts.json`), `ssh_config_hosts`, `login_line`, `agent_command` | Everything that needs no UI and no core. |
| `tempest-app/src/app_view/hosts.rs` | sidebar section, toolbar, dialogs, Settings page, `host_terminal_for` | The app's side. |

Tempest keeps no list of machines: herdr-core's is the list (`machine.list`,
asked every three seconds). Tempest keeps only the folders the user added on
them, in `hosts.json` beside the settings.

## A folder on a host is a workspace

Its path is `ssh://<machine>/<absolute path there>` wherever a workspace
path is used: the pane trees, saved session state, terminal labels. The
machine part is herdr-core's name for the machine, which Tempest chooses
when it adds one (`machine_name_for`) and never renames.

Host workspaces are not in `AppView::workspaces` and have no repository.
Code that looks a workspace up there finds nothing, which is what keeps
local-only features away from them; `refused_on_host` turns the commands
that would otherwise act on the path (`LOCAL_ONLY`) into a notice. If you
add a command that reads the workspace's files, add it to that list.

`SessionStateStore::load` drops saved workspaces whose directory is gone; a
host path is exempt, and goes when the folder is removed
(`forget_workspace`).

## What runs there

- A shell tab is the machine's own shell (`argv` empty).
- An agent tab is the agent as it is installed there, started through the
  login shell so that its start-up files have set `PATH`
  (`hosts::agent_command`). The settings' extra arguments are passed.
  Nothing else of this machine is: no hooks, no MCP server, no keys, no
  `TEMPEST_*` variables. Those are files and secrets here, and
  `tempest-hook` and `tempest` are not on the host.
- So an agent on a host reports no status (no activity dots, no Attention
  entry) and its session id is not known; "Continue" resumes its last
  conversation in the folder.

## Losing the line

Found by experiment with hc 0.1.22, and pinned by tests in
`tempest-hc/tests/core.rs`:

- While a machine is `unreachable`, its terminals are **not listed** and no
  event says they were removed. Absence from the list does not mean a
  program ended. This is why `connect_terminal` waits for the machine
  first: looking at once would find nothing and start the program again.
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
switches for keys, managed clones and real workspaces (worktrees) on hosts,
the file tree, editor, search and VCS over the line, a machine pool with
automatic placement, moving a session between machines, port forwarding
into browser panes, history and AI Context for host sessions.

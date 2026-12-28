### Fixed

- **You are told when an agent may be running although its launch failed.**
  Sometimes Tempest cannot tell whether an agent started: herdr-core's answer
  is lost or cannot be read, or the connection to an SSH host drops during the
  launch. `tempest agent launch`, `tempest worktree create --agent`, fan-out
  runs, and the tools agents use for these now say so. They name the agent to
  look for before you start another, which could otherwise put two agents on
  the same task. With `--json`, the first two also have
  `"agentMayBeRunning": true`.
- **A failed prepare script no longer shows the sign-ins in addresses it
  printed.** Its output is shown to you and given to the agent that asked for
  the worktree. If it named an address such as
  `https://user:password@example.com/app.git`, the password was in it, for
  worktrees on this Mac and on SSH hosts. The sign-in is now left out. On SSH
  hosts, so are the address's query and any part of it that looks like a token.
  The output of a failed archive script no longer shows sign-ins either. What
  a script printed is also shown in the order it was printed, rather than with
  everything from standard error last.
- **The error of `tempest worktree create --agent` goes to standard error.**
  If the worktree was made but its agent could not be started, the worktree is
  printed to standard output and the error to standard error. With `--json`,
  both are still in the one answer on standard output.
- `tempest worktree create` printed skipped `.worktreeinclude` patterns, and
  `tempest schedule run` and `tempest schedule history` printed what a prepare
  script said, with their control characters, which could garble the terminal.
  They are now shown escaped.

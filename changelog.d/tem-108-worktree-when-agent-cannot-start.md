### Fixed

- **Creating a worktree with an agent says where the worktree is when the agent
  cannot be started.** `tempest worktree create --agent` and the
  `create_worktree` tool gave only the agent's error, for example when an SSH
  host was lost just after the worktree was made. Nothing said that the worktree
  existed, and trying again failed because its name was taken.
  - Both now give the worktree with the agent's error beside it, and say to
    launch an agent in that worktree instead of creating it again.
  - It still counts as an error. The command exits with 1, and `--json` and the
    tool have `"ok": false`, the code `agent_launch_failed` and the reason in
    `launchError`. The code used to be that of the agent's own error.
  - If Tempest got no answer about whether the agent started, both say so and to
    look for it before starting another (`agentMayBeRunning` in the JSON).

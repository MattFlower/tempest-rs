### Fixed

- **Automatic ticket pickup no longer runs a host prepare script when a launch
  could not be saved and its worktree could not be removed.** Before, if
  Tempest could neither save the launch record nor remove the new worktree on
  the SSH host, it still ran the repository's prepare script before starting
  the agent; quitting during that script left the ticket In Progress with no
  agent and nothing on record to recover it. Tempest now skips the prepare
  script in that case, starts the agent at once (as it already does without
  copying issue images), and tells both you and the agent that the prepare
  script was not run.

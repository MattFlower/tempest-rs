### Fixed

- **An agent that was waiting to start on an SSH host no longer starts in
  another project.** If Tempest quit before a ticket's agent was started on a
  host, it starts the agent the next time it runs. If someone had meanwhile
  replaced the repository's clone there with another project, with a worktree at
  the same path, the agent was started in that project and given the ticket.
  Tempest now checks that the clone still has the remote it had when the
  worktree was made, or the repository's own. If it has neither, the agent is
  not started, and Tempest tells you why.

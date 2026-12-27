### Fixed

- **An agent that was waiting to start on an SSH host no longer starts in
  another project.** If Tempest quit before a ticket's agent was started on a
  host, it starts the agent the next time it runs. If someone had meanwhile
  replaced the repository's clone there with another project, with a worktree at
  the same path, the agent was started in that project and given the ticket.
  Tempest now checks, right before it starts the agent, that the clone still has
  the remote it had when the worktree was made, or the repository's own. A clone
  without a remote has to contain the commit the worktree was made from. If not,
  the agent is not started, and Tempest tells you why.
- **The notice about automatic pickup names every ticket that failed.** It named
  only the first, and none if another ticket was picked up at the same time.
- A repository whose `origin` has several addresses is now known by the first,
  which Git fetches from. Tempest used the last, so a clone on an SSH host could
  be listed under the wrong repository.

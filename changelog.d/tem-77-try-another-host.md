### Fixed

- **A ticket goes to another SSH host when a host's clone can no longer be
  used.** If the clone Tempest remembered on a host had since become a worktree
  of another checkout, automatic pickup gave up on the ticket until its next
  attempt, even when another host could have taken it. It now tries the other
  host right away.

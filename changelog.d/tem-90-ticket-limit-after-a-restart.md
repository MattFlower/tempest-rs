### Fixed

- **Automatic pickup keeps to a repository's ticket limit right after a
  restart.** If Tempest quit just after it made a ticket's worktree on an SSH
  host, it found the worktree again the next time it ran, but the first check
  for tickets did not count it yet. A repository with a limit of one could then
  get a second ticket. With **Move ticket to In Progress status when a worktree
  is created** turned off, the same ticket could even be given to a second
  agent. Such a worktree now counts from the first check on, also while its host
  is out of reach.

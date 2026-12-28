### Fixed

- **A ticket no longer goes without an agent when Tempest cannot note that one is
  to be started.** Automatic pickup notes this before it copies a ticket's
  images, so that an agent is still started if Tempest quits meanwhile. If the
  note could not be saved, because the disk was full for example, nothing said
  so. If Tempest then quit, the ticket stayed In Progress with nobody working on
  it, and a repository just cloned to an SSH host was missing from the sidebar.
  Tempest now removes the worktree again, moves the ticket back to its earlier
  status and tells you why. If the worktree cannot be removed, the agent starts
  at once without the ticket's images, and both you and the agent are told.

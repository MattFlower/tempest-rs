### Fixed

- **A ticket no longer goes without an agent when you quit while its images are
  being copied.** Automatic pickup made the ticket's worktree and saved its
  images before it noted that an agent was still to be started. If Tempest quit
  or crashed in between, which was most likely while it copied images to an SSH
  host, the ticket stayed In Progress with nobody working on it, and a repository
  just cloned to the host was missing from the sidebar. The next time Tempest
  runs, it now gets the images again and starts the agent. If it cannot get them,
  the agent starts without them, and both you and the agent are told.

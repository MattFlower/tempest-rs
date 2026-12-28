### Fixed

- **A ticket picked up for an SSH host no longer goes without an agent when you
  quit while the repository's prepare script runs there.** Tempest noted that an
  agent was still to be started only once the script had finished, which can take
  minutes. If it quit before then, the ticket stayed In Progress with nobody
  working on it, and a repository just cloned to the host was missing from the
  sidebar. The next time Tempest runs, it now runs the prepare script again,
  since quitting stops it halfway, then starts the agent and shows the worktree
  and its repository. The notice says that the script was run again, and what
  went wrong if it failed.

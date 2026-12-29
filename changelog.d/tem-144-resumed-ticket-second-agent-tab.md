### Fixed

- Automatic ticket pickup no longer leaves a duplicate agent tab when a ticket's
  agent could not be started at first (for example, after losing an SSH host
  while preparing the worktree) and a later check resumes it. Opening such a
  worktree before its agent resumes now opens a shell tab instead of starting an
  agent without the ticket's prompt.

### Fixed

- Closing **New Worktree** while Tempest is still deciding where the worktree goes no
  longer counts an agent as starting on the chosen machine for up to ten minutes, which
  could send the next worktree elsewhere. The same goes for closing it while the
  worktree is being made, if making it then fails.

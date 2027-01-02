### Fixed

- **Archiving a worktree now narrows the window in which a newly created nested
  worktree can be deleted with it.** Previously, Tempest stopped checking for nested
  worktrees before starting the underlying Git or Jujutsu removal commands, leaving a
  gap—especially when archiving a Git worktree with submodules (which runs extra
  checks before forced removal), when archiving a Jujutsu workspace (between
  forgetting the workspace and deleting its folder), or while checking multiple open
  repositories. Tempest now checks the worktree's own repository last and re-checks
  for nested worktrees immediately before each removal step, keeping the outer
  worktree (or its folder if Jujutsu already forgot the workspace) whenever one
  appears in the meantime.

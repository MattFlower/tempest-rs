### Fixed

- **Archiving a worktree no longer deletes a submodule's unpushed commit without asking
  when Git has dropped the commit from the middle of its log.** This could happen to a
  tagged commit once Git had cleaned up old log entries. It could also happen to a commit
  made in a damaged worktree of the submodule. Both are now asked about, and automatic
  archiving waits, also for worktrees on SSH hosts.

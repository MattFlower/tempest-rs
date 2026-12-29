### Fixed

- **Archiving a worktree no longer deletes a submodule's unpushed commit without asking
  because of what the commit is called.** This happened in a submodule that uses reftable,
  if the commit's subject ended like an entry in one of Git's logs, such as
  `Parse Jo <jo@example.com> 1700000000 +0000`. In any other submodule, such a commit kept
  automatic archiving from removing the worktree even after it was pushed. This also goes
  for worktrees on SSH hosts.

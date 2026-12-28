### Fixed

- Archiving a worktree no longer asks about commits in a submodule that has none of its
  own only because it uses Git's reftable storage, or because Finder left a `.DS_Store`
  file among its worktrees. Automatic archiving no longer waits for these either.

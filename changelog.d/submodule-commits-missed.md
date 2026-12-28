### Fixed

- Archiving a worktree also asks about commits in a submodule that it could miss: ones
  made in another worktree of the submodule, ones that only a tag of yours keeps after
  Git has dropped its older log entries, and ones whose message has words such as
  "fast-forward" in it.

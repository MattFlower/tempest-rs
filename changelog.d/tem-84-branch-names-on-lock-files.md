### Fixed

- **Automatic ticket pickup keeps clear of Git's lock files on a Mac.** On a
  disk that ignores case, as a Mac's does by default, a branch such as
  `topic.LOCK/old` is where Git puts its lock file for `topic`. A ticket that
  suggested `topic` was then given back, and failed the same way at every later
  attempt; it now gets a numbered branch name. A ticket that suggested
  `topic.LOCK/fix` got that branch, and `topic` could no longer be updated;
  Tempest now names the branch after the worktree instead.

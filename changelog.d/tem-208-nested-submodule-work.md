### Fixed

- Deleting a worktree also warns about a commit in a submodule inside another submodule
  when the outer one is not checked out, but still points to that commit, and the inner
  one has since left it with `git reset`. It was deleted without a word.

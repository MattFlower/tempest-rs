### Fixed

- Deleting a worktree also warns about an unpushed commit in a submodule that only an
  earlier commit of the worktree's repository points to. It was deleted without a word
  once the submodule had left it with `git reset` and that was committed too, although the
  earlier commit cannot be checked out in full without it. This also goes for worktrees
  on SSH hosts.

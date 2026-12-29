### Fixed

- **Deleting a worktree warns about work in its submodules in three more cases.** It was
  deleted without a word when the submodule had been taken out with `git rm --cached`
  and its folder was still there, and when the worktree's repository pointed to a commit
  that the submodule had since left with `git reset`. On an SSH host this also happened
  when a submodule's folder had a name that is not UTF-8: Tempest now says that it could
  not tell what is in it.

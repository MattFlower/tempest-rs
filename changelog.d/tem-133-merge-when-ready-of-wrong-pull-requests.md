### Fixed

- **Merge when ready** is now turned off for a pull request that Tempest lets go
  of because it is another repository's. Before, it could still be merged after it
  had left the worktree's sidebar entry.
- Turning **Merge when ready** off now also stops a merge that Tempest is still
  preparing, instead of only later ones.
- When you work with both Git and Jujutsu, a branch's own `pushRemote` in Git's
  settings now decides which repository's pull request is the worktree's, also
  when the bookmark is tracked on another remote.
- A pull request is now matched to its worktree also when Jujutsu shows the
  bookmark with a mark, such as `topic*` after it has moved.

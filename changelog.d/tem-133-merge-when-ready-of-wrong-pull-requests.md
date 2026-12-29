### Fixed

- **Merge when ready** is now turned off for a pull request that Tempest lets go
  of because it is another repository's. Before, it could still be merged after it
  had left the worktree's sidebar entry.
- In a folder that both Git and Jujutsu work in, a branch's own `pushRemote` in
  Git's settings now decides which repository's pull request is the worktree's,
  also when the bookmark is tracked on another remote.

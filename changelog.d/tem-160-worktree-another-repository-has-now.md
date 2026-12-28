### Fixed

- **A worktree on an SSH host no longer jumps between two repositories.** If you
  deleted a worktree's folder on a host by hand and then made a worktree of
  another repository at the same path, Git went on listing it for the first
  repository too, always when it was locked. Tempest could then show it under the
  wrong repository, with the branch the old worktree had, and move it back and
  forth. It now asks the host whose worktree is at that path, and shows it only
  under that repository.

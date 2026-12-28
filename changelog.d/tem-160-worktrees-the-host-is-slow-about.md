### Fixed

- **A slow SSH host no longer has a worktree shown under the wrong repository.**
  When the host did not say in time whose worktree is at a path, Tempest could
  list it for a repository that no longer has it, and Move Worktree to Host could
  update another repository's branch there. Such a worktree now stays as it was
  until the host answers, and one on a disk that hangs no longer hides what is
  known of the others.
- **Move Worktree to Host** works again when a folder or branch on the host has a
  name that is not valid UTF-8.
- A worktree on an SSH host that is deleted while Tempest is checking on it no
  longer stays in the sidebar as a plain folder.

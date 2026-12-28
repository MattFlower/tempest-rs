### Fixed

- **A clone on an SSH host that was moved, with a symlink left at its old path,
  is treated as the repository again.** Its main folder showed **Delete this
  worktree** instead of **Remove this repository from the sidebar**: choosing it
  closed the folder's tabs before Git refused to delete it. Tabs open under the
  old path could also be closed, and the folder's ticket forgotten, the next time
  Tempest listed the host's worktrees, although the folder was still there.

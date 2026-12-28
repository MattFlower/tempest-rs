### Fixed

- **A worktree on an SSH host is listed only for the repository it belongs to.**
  If you deleted a worktree's folder on a host by hand and then made a worktree
  of another repository at the same path, Git went on listing it for the first
  repository too. Tempest could show it there, with the branch the old worktree
  had, and offer that repository's Delete and Move to Host for it. It now asks
  the host whose worktree is at that path, and leaves it out of the other
  repository's list.

### Fixed

- **Tabs stay open when the folder above a worktree is moved on an SSH host and a
  symlink is left in its place.** Git then lists the worktree by another path, so
  Tempest took it for gone, closed its tabs and added it to the sidebar a second
  time. It now stays the same worktree in the sidebar, with its tabs, and can be
  deleted from there. If it was made again from another repository, it is shown
  with that one.

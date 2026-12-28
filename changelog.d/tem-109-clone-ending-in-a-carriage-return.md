### Fixed

- **A clone on an SSH host is recognised when its folder's name ends in a
  carriage return.** If `~/tempest/repos/<name>` was a symlink to such a folder,
  making a worktree there stopped with "… is already there, and is not a clone
  of …". Tempest now uses the clone, and lists it by its real name.

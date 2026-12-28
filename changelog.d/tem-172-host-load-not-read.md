### Fixed

- When this Mac is busy and the load of an SSH host cannot be read, New Worktree
  no longer says that no host has room. The worktree is still made on this Mac,
  but it now says which host's load could not be read. `tempest worktree create`
  and agents' `create_worktree` say the same.

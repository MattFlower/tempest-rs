### Fixed

- When two worktrees are made at the same moment and this Mac has room for only one
  of them, the other now goes to an SSH host with room. Before, `tempest worktree create`
  and agents' `create_worktree` could make both on this Mac, and say that no host has room
  without having asked any.

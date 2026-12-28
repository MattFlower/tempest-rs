### Fixed

- **Two worktrees on this Mac no longer show up under the same path when one
  has a name that is not valid UTF-8.** Such names are possible on some network
  and Linux disks. The sidebar could list the other worktree twice, and choosing
  the first led to the other's folder. A worktree whose path is not valid UTF-8
  is now left out of the sidebar.

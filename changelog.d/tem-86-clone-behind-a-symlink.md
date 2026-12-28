### Fixed

- **A clone on an SSH host works when its path goes through a symlink.** If you
  moved a clone Tempest knew on a host and left a symlink in its place, Tempest
  said it was "not a Git repository's main checkout": automatic pickup passed
  over the host, and new worktrees and **Move Worktree to Host** failed there.
  Tempest now follows the symlink and uses the clone.

### Fixed

- Deleting a worktree with its branch on an SSH host now waits briefly when another worktree in the repository is in the middle of a checkout or index update, and keeps the branch (telling you which worktree is busy) if that work is still in progress. Before, an in-flight checkout in another worktree could finish attaching to the branch right after Tempest deleted it, leaving that worktree on a missing branch.

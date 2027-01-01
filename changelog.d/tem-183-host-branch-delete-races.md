### Fixed

- Deleting a worktree with its branch on an SSH host no longer loses a branch that another worktree just checked out or started rebasing, or erases the tracking settings of a branch recreated under the same name. Before, those checks and config cleanup ran as separate steps on the host, so a concurrent checkout, rebase, or branch recreation could be undone.

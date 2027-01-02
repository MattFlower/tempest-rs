### Fixed

- Deletion notices when removing a worktree or its branch now hide standalone tokens (such as `ghp_…` GitHub tokens) and other credentials appearing in a checkout, worktree, or repository path, as well as in host or Git errors returned during deletion. Before, a standalone token in a worktree or checkout path could be shown verbatim in the notice when a branch could not be deleted because it was checked out elsewhere or when worktree removal failed.

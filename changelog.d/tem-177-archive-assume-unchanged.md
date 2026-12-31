### Fixed

- Archiving or deleting a Git worktree (including from the Archive and Delete dialogs, "Keep this one", automatic PR archiving, agent archiving, and on SSH hosts) could treat a worktree as clean and delete local edits to tracked files marked with `git update-index --assume-unchanged` or `--skip-worktree`, because `git status` leaves them out. Tempest now compares marked files that exist on disk against the index (including inside submodules and nested repositories) and warns or keeps the worktree when any differ, while still ignoring files omitted from disk by a sparse checkout.

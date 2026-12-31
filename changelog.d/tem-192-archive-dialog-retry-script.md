### Fixed

- Retrying from the Archive or Delete worktree dialog after the worktree could not be removed (for example, when it was locked) no longer runs the repository's archive script a second time once the script has already succeeded. If the archive script itself failed, retrying still runs it again.

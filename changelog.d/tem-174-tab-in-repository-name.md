### Fixed

- `tempest worktree create` shows a tab in a repository's name as a space, in its first line and in the note about where the worktree was made. Before, the tab was printed as it is, so the name was pulled apart and output split on tabs got an extra field. Names and titles in Tempest's other messages are shown the same way.

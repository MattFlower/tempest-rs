### Fixed

- A ticket's worktree on an SSH host, made in a second clone of the repository there whose saved path goes through a symbolic link, is found again under that clone after Tempest restarts. Before, only the first saved clone was checked, and the second appeared again in the sidebar as another repository.

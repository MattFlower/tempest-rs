### Fixed

- Keeping one contestant of a fan-out run now checks each losing worktree on an SSH host again for a running agent or unsaved editor changes right before closing its tabs. Before, a host worktree whose agent started or whose editor gained unsaved text while the confirmation prompt was open or while earlier worktrees were being deleted was deleted anyway; it is now skipped with its tabs left open, and the notice says why.

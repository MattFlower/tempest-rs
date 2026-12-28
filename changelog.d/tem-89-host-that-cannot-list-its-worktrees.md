### Fixed

- **`tempest worktree create` and the `create_worktree` tool agents use now keep a
  worktree made on an SSH host that is lost right afterwards.** They used to
  report only an error, although the worktree was there. They now give you the
  worktree, with a warning that the host could not list its worktrees.
- If an SSH host cannot list its worktrees right after one is made, the sidebar
  shows that worktree without its branch until the host can. The repository's
  prepare script may have switched to another branch, and deleting the worktree
  would have offered to delete the wrong one.

### Fixed

- **An SSH host's worktrees no longer go back to how they were a moment ago.**
  Tempest regularly asks a host's Git which worktrees it has. When two answers
  were used in the wrong order, the older one won until the next, up to about
  30 seconds later. A worktree you had deleted and made again could show its old
  branch, and deleting it then offered **Delete with Branch** for that branch
  instead of its own. It could also be listed under the repository it belonged
  to before, and a worktree you had just deleted could come back to the sidebar.
  Tempest now goes by the answer it asked for last.

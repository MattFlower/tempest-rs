### Fixed

- **Losing an SSH host just after a worktree is made there no longer leaves the
  worktree behind.** Tempest ends by asking the host's Git which worktrees it
  has. If the connection was lost at that moment, the whole thing counted as
  failed, although the worktree was there. Automatic pickup then gave the ticket
  back, and later made a second worktree for it with `-2` at the end of its name.
  Tempest now goes on with the worktree that was made and tells you that the
  host could not list its worktrees. The same goes for the New Worktree dialog.

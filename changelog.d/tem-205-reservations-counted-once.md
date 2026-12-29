### Fixed

- New Worktree on **Automatic** no longer passes over a machine that has room for one
  more agent. A worktree made in the last ten minutes that no agent had opened in yet
  was counted as two agents starting on its machine, so an SSH host with a free slot
  could look full, and the worktree was made on a busy Mac. This Mac could look busy
  in the same way.

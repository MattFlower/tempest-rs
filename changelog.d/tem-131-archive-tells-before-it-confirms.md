### Fixed

- **An agent can no longer archive its worktree without being told what that
  ends or deletes.** An agent that passed `confirm_busy` and `discard_changes` to
  `archive_worktree` on its first call had the worktree archived at once: busy tabs
  were ended and uncommitted changes deleted, though neither it nor you had been
  told of them. A confirmation now counts only for what Tempest told that agent in
  the last 5 minutes. Before that nothing is archived, and the agent gets the list
  of busy tabs and is told of uncommitted changes. If another tab gets busy in the
  meantime, the agent is told of that one too before anything is archived.

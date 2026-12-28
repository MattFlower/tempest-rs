### Fixed

- **An agent that lost its connection can no longer archive its worktree over
  something it was never told.** If the connection to Tempest's terminals dropped
  while `archive_worktree` waited, the agent only saw an error, but Tempest took it
  as told about the busy tabs and uncommitted changes. Trying again with
  `confirm_busy` and `discard_changes` then ended and deleted them. Tempest now
  tells the agent again unless it got the answer. What it was told can be confirmed
  until 5 minutes after Tempest's last answer.

### Added

- **Agents can archive the worktree they are working in.** Ask an agent to archive
  its worktree when it is done, and it does what **Archive** in the sidebar does,
  with the new `archive_worktree` tool. The worktree's branch is kept.
  - If other tabs in the worktree are busy, nothing is archived. The agent is told
    which tabs they are and has to ask again with a separate confirmation
    (`confirm_busy`). A tab is busy when its agent is working or waiting for your
    answer, or when it has a command or script running or a file with unsaved
    changes.
  - Uncommitted changes need a confirmation of their own (`discard_changes`).
  - Tempest has to be open. The tool comes with the other agent control tools, and
    is not available on SSH hosts.

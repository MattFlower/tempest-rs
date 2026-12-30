### Added

- **Inform the session when a pull request is auto-merged.** Once **Merge when ready** merges a pull request and GitHub confirms it is merged (including through a merge queue), Tempest sends a `[Tempest auto-merge]` message to the worktree's running agent session so it knows the pull request has landed. When **Auto-archive on merge or close** is also enabled, Tempest informs the session first and waits until the next check to archive so the agent has a chance to finish any post-merge wrap-up.

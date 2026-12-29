### Fixed

- **An answer of herdr-core's without a list of its terminals is no longer taken for
  there being none.** A tab opened at that moment started its program or agent a second
  time, and now says that herdr-core did not say which terminals there are.
  `tempest worktree create` and the `create_worktree` tool took a Mac that was busy with
  agents for a free one, and now go by the agents that were listed just before.

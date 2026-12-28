### Fixed

- **Tabs stay open when a worktree on an SSH host is deleted and made again.**
  Tempest closes a worktree's tabs once the host's Git no longer lists it. If you
  had just made another at the same path, an answer from before it could still
  close the tabs left open there: while New Worktree was running its prepare
  script, or when the worktree was made on the host by hand or with the `tempest`
  command, which could also end an agent already started in it. Tempest now asks
  the host again before it closes a worktree, and leaves it open if there is one
  at that path by then. A worktree that is really gone still closes by itself.

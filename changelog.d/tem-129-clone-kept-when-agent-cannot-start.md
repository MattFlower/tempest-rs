### Fixed

- **A repository that automatic pickup cloned to an SSH host is remembered even
  if the ticket could not be started there.** When the worktree could not be
  made, or the agent could not be started, Tempest forgot that it had made the
  clone, and later saved it in `hosts.json` as one that was already there. It is
  now saved as Tempest's own (`managed`) as soon as it is made.

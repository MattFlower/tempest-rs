### Fixed

- **Automatic pickup takes no further tickets while Tempest cannot note that an
  agent is to be started.** When that note could not be saved, because the disk
  was full for example, the same check went on to the next ticket, whose note
  could not be saved either. It now stops after the first one, also when that
  ticket's worktree cannot be removed and its agent is started at once.

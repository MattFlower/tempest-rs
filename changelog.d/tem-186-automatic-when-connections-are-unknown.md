### Fixed

- **Automatic** in New Worktree no longer chooses an SSH host by an old answer
  when herdr-core has stopped saying which hosts are connected. It went on
  naming and choosing a host that could be long gone. After about 10 seconds
  without an answer the worktree is made on this Mac, and the dialog says why.
  You can still choose a host yourself.

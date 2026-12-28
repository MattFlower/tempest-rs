### Fixed

- **Automatic** in New Worktree no longer chooses an SSH host in the seconds
  after Tempest lost its connection to herdr-core, which ended in an error. The
  worktree is made on this Mac until herdr-core says again which hosts are
  connected.
- While herdr-core is not answering, New Worktree no longer says "It is made
  here unless this Mac is busy" before it has measured this Mac. It says that it
  cannot tell which hosts are connected, and that the worktree is made here.

### Fixed

- **Automatic** in New Worktree no longer chooses an SSH host in the seconds
  after Tempest lost its connection to herdr-core, which ended in an error. The
  worktree is made on this Mac until herdr-core says again which hosts are
  connected.
- Before it has measured this Mac, New Worktree no longer says "It is made here
  unless this Mac is busy" when **Automatic** could not choose a host anyway:
  because herdr-core is not answering, or because none that it may choose is
  connected. It says so, and that the worktree is made here.

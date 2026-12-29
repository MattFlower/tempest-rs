### Fixed

- **`tempest worktree create` says so when the SSH hosts could not be listed.** When
  this Mac was busy and Tempest could not find out which hosts are connected, or could
  not read what it was told about one, the note on where the worktree was made said that
  no SSH host had room, though one may have had. The worktree is still made on this Mac,
  but the note now says that the hosts, or some of them, could not be listed. The same
  goes for the `create_worktree` tool that agents use.

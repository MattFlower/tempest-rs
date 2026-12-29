### Fixed

- **A ticket that waits for an SSH host no longer blames your settings when herdr-core
  lists a host with an empty name.** **Settings → Linear** and **Settings → ptrack** said
  that no connected host takes new worktrees. They now say that herdr-core did not say
  which hosts are connected, as they already did when the rest of such a host could not be
  read either. In the same case, an agent that waited to be started on a host was given up,
  as if the host had been removed; it now goes on waiting. The note that
  `tempest worktree create` and the `create_worktree` tool give on a busy Mac no longer says
  that no SSH host has room, but that not every host could be listed.

### Fixed

- **A ticket that waits for an SSH host no longer blames your settings when herdr-core
  does not say whether the host is connected.** When herdr-core listed a host without
  saying so, or in a way this version of Tempest does not know, **Settings → Linear** and
  **Settings → ptrack** said that no connected host takes new worktrees. They now say that
  herdr-core did not say which hosts are connected. In the same case, the note that
  `tempest worktree create` and the `create_worktree` tool give on a busy Mac no longer
  says that no SSH host has room, but that not every host could be listed.

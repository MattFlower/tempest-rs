### Fixed

- **A token in a host's Git settings is no longer saved on this Mac.** For each
  repository found on an SSH host, Tempest wrote the address of its remote to
  `hosts.json`, a plain text file. An address such as
  `https://build:token@forge.example/team/app.git` put the host's token there
  too. The file no longer has any address in it, and those already saved are
  taken out when Tempest starts.
- When cloning a repository on an SSH host, fetching it for a new worktree or
  listing its worktrees fails, the message no longer shows the sign-in (user
  name, password or token before the `@`) of an address in that host's Git
  settings.

### Changed

- **Tempest asks before it sends an SSH host what may be a token.** Some remote
  addresses have one in their path, such as
  `https://forge.example/a1b2c3d4e5f6a7b8c9d0/team/app.git`, and a host cannot
  clone the repository without it. **New Worktree** now asks before it sends such
  an address to a host that has no clone yet. Tickets picked up automatically do
  not go to that host until you have made a worktree there, and Settings says
  so.

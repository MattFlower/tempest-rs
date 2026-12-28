### Fixed

- **A ticket that waits for an SSH host no longer blames your settings when herdr-core's
  list of hosts cannot be read.** When herdr-core answered without a list, or with a host
  in it that this version of Tempest cannot read, **Settings → Linear** and
  **Settings → ptrack** said that no connected host takes new worktrees. They now say that
  herdr-core did not say which hosts are connected. An agent that waited to be started on
  such a host was given up, as if the host had been removed; it now goes on waiting.
- When herdr-core answers without a list of your SSH hosts, Tempest no longer takes them
  all for removed, which stopped their port forwards and had the sidebar call them
  "No longer one of the hosts". They now stay as herdr-core last listed them.

### Fixed

- When herdr-core lists an SSH host whose name is only spaces, Tempest treats it as it does
  one with an empty name: a ticket that waits for a host says that herdr-core did not say
  which hosts are connected, rather than blaming your settings, and an agent that waits to be
  started on a host goes on waiting rather than being given up as if the host had been removed.

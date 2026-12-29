### Fixed

- **A ticket that waits for an SSH host no longer says that the host did not name its
  operating system when it is not known whether the host is connected.** Tempest asks
  herdr-core about a host again just before it asks the host what it runs. When herdr-core
  no longer said then whether the host is connected, **Settings → Linear** and
  **Settings → ptrack** said that the host did not say which operating system it runs. They
  now say that herdr-core did not say which hosts are connected. A host that has lost its
  connection by then is no longer blamed for this either.

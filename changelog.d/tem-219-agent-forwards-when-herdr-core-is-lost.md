### Fixed

- **Forward SSH agent** now stops as soon as Tempest finds that its connection
  to herdr-core has ended, also when it was only just starting. Before, your
  ssh-agent could stay forwarded to a host, or still start to be, for a few
  seconds. It is forwarded again once herdr-core says that the host is connected.

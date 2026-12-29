### Fixed

- With **Forward SSH agent** on for a host, Tempest no longer starts forwarding your
  SSH agent there on the word of a herdr-core whose connection has just closed. Until
  now it could, for a few seconds.

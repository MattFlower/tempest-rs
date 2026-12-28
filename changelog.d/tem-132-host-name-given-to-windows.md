### Fixed

- **An SSH host's name is no longer taken for the machine that had it before.**
  When a host was removed and a Windows machine added under the same name
  outside Settings, as `hc machine add` does, Tempest could for a few seconds
  still take it for the Mac or Linux machine it knew, and run Git and change
  files there, which it does not do on Windows yet. It now checks which machine
  a name leads to each time.

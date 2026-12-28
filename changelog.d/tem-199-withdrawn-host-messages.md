### Fixed

- **A message from your phone to an agent on an SSH host can no longer run in a
  shell after it was withdrawn.** A message that waited there for something half
  typed was still typed after Tempest had given it up, even if the agent had
  become a shell by then and "Allow typing into shells" was off. It is now
  withdrawn on the host too, also when you remove the phone, or when the host
  hears nothing from the Mac for ten seconds.

### Changed

- Messages from a phone to an agent on an SSH host are refused while a
  herdr-core older than 0.1.20 is running on that host, because it would type
  them even after they were withdrawn. Nothing is typed, and the phone shows the
  command that updates it, to run in a terminal on the Mac
  (`HC_SESSION=tempest hc machine update <machine>`). Keys, stopping an agent and
  typing in the live terminal still work.

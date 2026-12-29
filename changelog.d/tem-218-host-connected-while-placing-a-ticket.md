### Fixed

- **A ticket that waits for an SSH host now also goes to a host that connects while Tempest
  is choosing one.** Tempest only looked at the hosts that were connected when it began. If
  one of them was lost and another connected before it was done, the ticket waited, and
  **Settings → Linear** or **Settings → ptrack** said that no connected host takes new
  worktrees although one did. A host that is lost while Tempest is still asking the hosts
  which operating system they run is no longer chosen.

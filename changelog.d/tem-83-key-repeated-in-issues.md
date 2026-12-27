### Fixed

- **Your Linear or ptrack key stays hidden when the tracker repeats it.** If the
  text of a ticket contained the key Tempest is connected with, Tempest's own
  errors and warnings about that ticket could show it. Tempest now puts
  `[REDACTED]` in its place wherever it reads a ticket, so the key is not in what
  agents are given either.

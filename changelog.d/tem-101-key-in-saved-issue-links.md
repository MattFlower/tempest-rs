### Fixed

- Archiving a worktree linked to a Linear or ptrack ticket with an earlier
  version no longer shows your key in the warning that the ticket could not be
  moved to Done, if the tracker had repeated the key in the ticket's identifier
  back then. Tempest puts `[REDACTED]` in its place.

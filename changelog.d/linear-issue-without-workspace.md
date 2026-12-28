### Fixed

- **A link to a Linear issue no longer opens one from another workspace.** When
  you use Linear through Claude, an issue can come back without its address.
  Tempest then took it for the one you linked to, even if you had connected
  another workspace with an issue of the same number since. It now says that it
  cannot tell. The same goes for a ticket whose images are fetched again after a
  restart: its agent starts with what Tempest already had.

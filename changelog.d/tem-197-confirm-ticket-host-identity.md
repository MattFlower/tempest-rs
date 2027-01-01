### Fixed

- **Automatic pickup no longer checks out a ticket on an SSH host when Tempest cannot
  confirm which machine that host's name leads to.** If herdr-core could not be asked for
  its list of hosts, returned a list that could not be read, or no longer listed a host by
  that name, checkout went ahead on whatever machine that name reached. Tempest now stops
  before sending anything to the host, tries another eligible host (or this Mac if the
  ticket can run here), and reports why if none can take it.

### Fixed

- During fan-out runs on an SSH host, secrets extracted from a prepare-script
  transport or RPC error are now kept so bare copies of those secrets in a
  subsequent agent launch error are also redacted before saving the run record.

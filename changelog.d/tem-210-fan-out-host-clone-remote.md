### Fixed

- **Automatic fan-out placement no longer uses a clone on an SSH host whose remote has changed.**
  Before checking for or fetching the run's base commit, automatic fan-out placement now confirms
  that the remembered clone on a host is still the same repository (rather than a fork or another
  project put at the same path) and re-checks it before creating each contestant's worktree. When
  the clone no longer matches, that host is passed over and contestants go to another eligible host
  or stay on this Mac. Explicitly naming a host with `--place <host>` continues to use that host's
  clone, matching `tempest worktree create --place <host>`.

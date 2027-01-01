### Fixed

- Tightened secret redaction for Scheduled Work runs, saved fan-out runs, and script traces: bare copies of a secret labeled in a sibling error or warning field are now masked too, unrecognized Scheduled Work history entries are scrubbed on disk when history is loaded, skipped and failed `tempest schedule run` results redact credentials in returned errors, late history-write warnings, and stored worktree paths, and attached `curl -u<user:password>` arguments are redacted in script traces and commands.

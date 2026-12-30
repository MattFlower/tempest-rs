### Fixed

- Automatic ticket pickup now gives up cleanly on waiting launches saved by an
  older version of Tempest rather than starting an agent with `[REDACTED]` or
  re-fetching their images, and no longer treats an 8+ character alphanumeric
  prefix as a safe bare ticket ID in failure notices.
- Prepare-script warnings, host worktree relist and creation notices, and
  rebuilt image prompts or warnings no longer keep or repeat your Linear or
  ptrack key—or a worktree folder named after it—before saving to disk or
  showing notices, even after rotating keys.
- Tracker responses and saved issue links now redact case-normalized keys and
  shorter self-hosted ptrack keys, and looking up a saved link through Linear's
  Claude connector refuses non-identifier saved IDs without sending or echoing
  them.

### Fixed

- Automatic ticket pickup no longer shows your Linear or ptrack key in notices,
  **Settings → Linear**, **Settings → ptrack**, the title bar's tooltip, or
  resumed agent prompts when resuming, failing to start, or listing a ticket
  launch saved by an earlier version whose ticket ID, title, prompt, worktree
  name, or saved warnings repeated the key—including after rotating keys,
  signing out, or switching Linear to its Claude connector. Tempest puts
  `[REDACTED]` in its place.
- Looking up a saved Linear or ptrack issue link no longer repeats the tracker's
  key in not-found or server-mismatch errors, even when normalized to uppercase
  or after signing out of ptrack.

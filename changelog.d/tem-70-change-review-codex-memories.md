### Changed

- **Change Review runs Codex without your saved memories or session history.**
  With memories turned on in `~/.codex/config.toml`, Codex used to search them
  while it reviewed, so a review could depend on your earlier sessions. It no
  longer does, and Codex's review runs are no longer saved among your Codex
  sessions, where they could become input to later memories.

### Fixed

- **Stale PR Auto-fix notices after a pull request closes or merges.** Previously, if an Auto-fix message was already being sent when a pull request closed or merged and that send later failed (for example because the agent had stopped), Tempest could restore an actionable Auto-fix error notice even after clearing it and removing the pull request from **Settings → Agents → Watched pull requests**. In-flight Auto-fix sends are now invalidated as soon as a pull request closes, merges, or finishes, so late delivery results no longer post notices or update watch state.

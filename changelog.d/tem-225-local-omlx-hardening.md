### Fixed

- **Hardened local oMLX Change Review credentials, config merging, locking, and snapshot guards.**
  - Legacy `changeReviewLocalOmlx.apiKey` values in `config.json` are now migrated into Keychain (`OMLX_API_KEY`) on startup, during `tempest review backend` updates, and during local Change Reviews before removing them from disk, and first-launch config copies and backups scrub any legacy plaintext `apiKey`.
  - Rejected invalid `changeReviewLocalOmlx.endpoint` values are now preserved on disk across unrelated Settings or `tempest review backend` model updates until explicitly corrected or cleared, so Tempest never silently falls back to the default port `8989`.
  - Saving an endpoint edit in Settings now merges `changeReviewLocalOmlx.endpoint` and `changeReviewLocalOmlx.model` independently so concurrent `tempest review backend --model` updates are preserved.
  - Local oMLX API keys are now redacted before truncating server status errors and across saved Change Review verdict text.
  - Local oMLX request serialization locks are now shared across Tempest profiles under `~/.cache/tempest/omlx-locks/` and collapse equivalent loopback addresses (`localhost`, `127.0.0.1`, `[::1]`, and omitted vs `:80` ports).
  - Local Change Review file inspection now omits Git clean-filtered files from working-tree file listings, rejects deleted directories when reading diffs, and rejects array-wrapped JSON replies.

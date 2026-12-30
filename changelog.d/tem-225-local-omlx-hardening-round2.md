### Fixed

- **Completed local oMLX Change Review credential, locking, and parsing edge-case hardening.**
  - Unmigrated legacy `changeReviewLocalOmlx.apiKey` values are now preserved across unrelated Settings saves until Keychain migration succeeds, captured even when `changeReviewLocalOmlx.endpoint` is invalid so fixing the endpoint keeps the key, migrated before first-launch development seeding, and migrated during read-only `tempest review backend` queries and paid Change Reviews.
  - Credentials embedded in a rejected `changeReviewLocalOmlx.endpoint` URL are now redacted before saving `config.json` or writing config backups while preserving the invalid-endpoint rejection.
  - Local oMLX concurrency locks now collapse all loopback IPv4 (`127.0.0.0/8`) and IPv6 addresses onto one lock and remain compatible with pre-upgrade Tempest processes during upgrades.
  - Redacting local oMLX API keys in review findings now preserves unrelated escape sequences in quoted code, and prose before an unfenced JSON array no longer unwraps array-wrapped replies.

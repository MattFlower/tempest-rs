### Fixed

- **Finished local oMLX Change Review credential, permission, redaction, and locking hardening.**
  - Saving `config.json` now preserves existing file permissions and enforces owner-only (`0600`) permissions whenever an unmigrated legacy `changeReviewLocalOmlx.apiKey` remains on disk.
  - Rejected invalid `changeReviewLocalOmlx.endpoint` values now redact passwords containing `/`, `?`, or `#`, mistyped schemes, query/fragment values, and non-string array or object values before saving or copying `config.json`.
  - Legacy `changeReviewLocalOmlx.apiKey` migration now performs Keychain calls outside the `config.json` file lock so a Keychain unlock prompt never blocks unrelated Settings or CLI saves, retries migrating an installed profile's key on later development launches if Keychain was locked on first launch, and still migrates when a Change Review is cancelled at entry.
  - Local oMLX API key redaction now catches JSON-escaped quotes, backslashes, and supplementary Unicode surrogate pairs without altering unrelated escapes in review evidence, and loopback concurrency locks stay compatible with prior `127.0.0.2` shared lock files during upgrades.

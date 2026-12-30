### Fixed

- **Tightened local oMLX Change Review redaction, migration, and permission edge cases.**
  - Change Reviews that migrate a legacy `changeReviewLocalOmlx.apiKey` at review entry now retain the matching endpoint and model snapshot for local preflight instead of falling back to an earlier in-memory endpoint.
  - Local oMLX API key redaction now decodes multi-level JSON-escaped error diagnostics (such as upstream JSON nested inside a JSON error string) while keeping unrelated escape sequences intact.
  - Development builds now retry migrating an installed profile's legacy `changeReviewLocalOmlx.apiKey` only when an initial first-launch seed failed to reach Keychain and the development profile still targets the seeded endpoint, preventing re-imports after deliberate Keychain deletion or into independent development profiles.
  - Compare-and-swap migration rollbacks now verify the Keychain entry still matches the stale key before deleting it, and atomic config writes preserve special Unix mode bits (`setuid`/`setgid`/`sticky`) on existing files when permitted.

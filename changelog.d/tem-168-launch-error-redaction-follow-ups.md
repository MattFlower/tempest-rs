### Fixed

- **Hardened secret redaction across failed agent launch and terminal startup paths.**
  - Structured error codes returned from `herdr-core` refusals no longer pass through token-like or malformed values verbatim, and uncertain-launch guidance hides token-shaped SSH host names.
  - Failed agent launch errors now also redact configured Keychain secret values forwarded to that launch (even when quoted alone without a header or assignment) and URL passwords split across a line break before `@host`.
  - Desktop agent tab launch/attach errors, `tempest` CLI connection errors when starting `herdr-core`, and the Agent Runs panel's contestant error display now redact credentials and strip terminal escape sequences before showing text.

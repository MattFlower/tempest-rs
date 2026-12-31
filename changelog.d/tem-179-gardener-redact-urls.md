### Fixed

- Architecture Gardener run reports and app messages now redact signed URLs, passwords in URLs, token-like URL paths, cookies, private keys, and other secrets from failed prepare scripts, verification commands, and run errors using the same secret filter as worktree prepare scripts. Previously, signed addresses like `https://example.com/file?X-Amz-Signature=...` and `https://user:password@host/` were saved and shown in full.

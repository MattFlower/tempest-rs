### Fixed

- Failed-fetch warnings when creating a worktree on an SSH host no longer show a password or other secret from an address rewritten by Git's `url.*.insteadOf` settings when the host's clone has no remote named `origin`. Before, when `origin` was not a configured remote, Tempest only hid words that looked like tokens, so a password repeated by the server could appear in the warning.

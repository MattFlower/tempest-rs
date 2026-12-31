### Fixed

- Saved Scheduled Work history and Agent Runs records created before sign-in and token redaction was added no longer show passwords, query tokens, or other secrets from failed prepare scripts or launch errors in the app or in `tempest schedule history`, `tempest schedule list --json`, `tempest run list`, and `tempest run show`, and older records containing them are rewritten cleanly on disk when loaded.

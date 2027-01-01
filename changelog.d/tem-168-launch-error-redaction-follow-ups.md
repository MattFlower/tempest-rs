### Fixed

- **Failed agent launches and terminal startup errors now hide credentials in more cases.** Previously, an error when starting an agent could still show a password or token if a URL wrapped across lines, if an error quoted a saved Keychain value on its own, if the error came from opening an agent tab or starting up through the `tempest` command line, if an older failure was shown in Agent Runs, or if an SSH host name or error code itself looked like a token. Tempest now hides those credentials before showing or returning the error.

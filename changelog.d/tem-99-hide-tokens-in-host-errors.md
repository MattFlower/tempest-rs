### Fixed

- When fetching, cloning or looking at a repository on an SSH host failed, the message could show a token in the path or query of the remote's address, for example after the host's own Git settings sent it to a mirror. Tokens and queries are now hidden in those messages, in New Worktree's notices, ticket warnings and when moving a session to a host.

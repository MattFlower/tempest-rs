### Fixed

- `tempest worktree create`, `tempest run fan-out` and `tempest run show` printed what an SSH host or a prepare script said with its control characters, so a message could write over its own warning, garbling or hiding it. They are now shown escaped, such as `\r` or `\u{1b}`.
- When a program could not be run at all on an SSH host, the error from `tempest`, its MCP tools and fan-out runs could show a sign-in or token from an address in the folder's path. It is now hidden, as it already was in the app.

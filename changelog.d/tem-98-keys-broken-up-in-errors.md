### Fixed

- **Keys and tokens stay hidden in errors when they come back broken up.** If
  Linear, ptrack or Claude repeated your key with a color code in it or over two
  lines, the error could show it, and `tempest worktree create --from-issue`
  even put the key back together. Tempest now puts `[REDACTED]` in its place
  then too, also when the key is in a ticket that an agent is given.
- A Keychain variable of several lines, such as a private key, stays hidden in
  Claude's errors when its line endings have changed. So does the token of a
  `Bearer` header that continues on the next line.
- An error from Linear about connecting, or about renewing the connection, no
  longer shows the code or token that Tempest sent.

### Fixed

- **A ticket that waits for an SSH host says so when the host did not tell
  Tempest which operating system it runs.** With a ticket labelled `linux`,
  `windows` or `macos`, **Settings → Linear** and **Settings → ptrack** said
  that no such host was connected and took new worktrees, even when one was and
  did but could not be checked. The hosts that did not say are now named.

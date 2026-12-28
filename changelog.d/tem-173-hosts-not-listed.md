### Fixed

- **A ticket that waits for an SSH host says so when Tempest could not get the
  list of hosts.** **Settings → Linear** and **Settings → ptrack** said that no
  such host was connected and took new worktrees, which sent you to
  **Settings → SSH Hosts** with nothing to put right there.
- **A password in an address with escaped slashes is left out of messages about
  tickets on SSH hosts.** In the name of a host or of a folder on one, an
  address written as `https:\/\/user:password@…` was shown whole.

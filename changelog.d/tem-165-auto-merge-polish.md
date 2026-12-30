### Fixed

- **Auto-archive on merge or close** could archive a worktree while an agent running without the background host (`TEMPEST_NO_DAEMON=1`) was still working or waiting at a prompt; it now waits until that agent is idle.
- **Merge when ready** could drop its post-merge notification if Tempest closed before sending it, or retry sending after **Merge when ready** had been turned off; it now keeps the notification pending until sent, avoids re-sending one already delivered to that agent on restart, and stops retrying once **Merge when ready** is turned off.

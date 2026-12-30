### Fixed

- **Merge when ready** could drop a pending post-merge notification after restarting Tempest if the agent list or an SSH host had not finished reconnecting yet; it now waits until those connections are ready before deciding no agent is running.

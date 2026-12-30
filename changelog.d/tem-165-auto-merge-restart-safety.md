### Fixed

- **Merge when ready** could drop a pending post-merge notification after restarting Tempest if the agent list or an SSH host had not finished reconnecting yet, or if Tempest closed right after merging before the updated watch finished saving; it now waits for those connections to be ready and finishes writing the watch state to disk before continuing after a merge.

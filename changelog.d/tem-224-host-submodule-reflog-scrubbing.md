### Fixed

- Tightened host submodule checks before deleting or archiving a worktree: raw Git errors during SSH host submodule scans are suppressed on the host instead of being sent back over the connection, malformed reflog entries with corrupted commit IDs or truncated author fields still count as damaged after scrubbing, and initial commits whose subjects resemble a reflog entry are no longer misread as damaged logs.

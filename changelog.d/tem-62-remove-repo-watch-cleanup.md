### Fixed

- Removing a repository from Tempest now turns off pull request Auto-fix and Auto-archive for its local and cloud worktrees (keeping **Merge when ready** intact) and clears any active Auto-fix trouble notices for them, instead of leaving persisted watches targeting the removed worktrees.

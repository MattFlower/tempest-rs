### Fixed

- **Waiting launches in `linear-pending-launches.json` no longer lose fields written by newer
  versions or get overwritten by duplicate or mismatched keys.** Updating
  `linear-pending-launches.json` now rejects files with duplicate entry keys, preserves
  unknown fields on waiting entries across rewrites, and refuses to let a new launch overwrite
  an entry whose key disagrees with its `worktreePath`.

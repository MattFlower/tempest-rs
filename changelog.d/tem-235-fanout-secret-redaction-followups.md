### Fixed

- Improved cross-field secret redaction during fan-out runs and agent launches:
  uncertain launch errors now keep trailing periods intact so passwords ending
  in `..` still match collected secrets and also redact collected secrets from
  the machine-name suffix; secrets discovered in one fan-out contestant's
  prepare, worktree-creation, or launch error are shared across sibling
  contestants and uncertain-launch warnings (with intermediate checkpoints
  withholding contestant errors until all contestants finish); passwords in
  line-wrapped URL sign-ins (including indented continuations and single-label
  hosts) are collected before collapsing across both output and plain launch
  error paths; and collecting more than 64 distinct credentials no longer drops
  later credentials from repeat redaction.

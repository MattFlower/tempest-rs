### Fixed

- Improved cross-field secret redaction during fan-out runs and agent launches:
  uncertain launch errors now keep trailing periods intact so passwords ending
  in `..` still match collected secrets, secrets discovered in one fan-out
  contestant's prepare or launch error are shared across sibling contestants in
  the same run, passwords in line-wrapped URL sign-ins are collected before
  collapsing, and collecting more than 64 distinct credentials no longer drops
  later credentials from repeat redaction.

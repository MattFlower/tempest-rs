### Fixed

- **Waiting automatic-pickup launches are no longer lost when `linear-pending-launches.json`
  cannot be read.** Before, if `linear-pending-launches.json` could not be read or held
  invalid JSON, recording the next ticket treated it as empty and replaced the file with only
  the new launch; if one entry was not understood, the next write dropped that entry. Tempest
  now refuses to overwrite the file when it cannot be read or is not valid JSON—handling the
  new ticket as when saving the record fails (removing its worktree, moving the ticket back
  and showing why, or starting its agent at once if the worktree cannot be removed)—and
  preserves individual entries it does not understand across writes instead of dropping them.

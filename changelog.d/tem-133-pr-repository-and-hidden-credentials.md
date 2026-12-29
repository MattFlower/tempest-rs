### Fixed

- Auto-fix no longer sends a pull request's feedback to an agent in another
  repository that happens to have a branch of the same name.
- Auto-fix, Merge when ready and the other pull request defaults no longer turn on
  for a pull request a session only mentioned because a worktree is on its branch.
- The Session panel no longer shows passwords and tokens in the addresses under
  Sources: sign-ins, everything after a `?`, and parts of the path that look like
  a token are hidden. Clicking one still opens the full address. Errors about SSH
  hosts hide them too.

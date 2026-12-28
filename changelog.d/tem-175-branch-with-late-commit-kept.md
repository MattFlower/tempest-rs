### Fixed

- **Archiving a worktree no longer deletes a branch that got a new commit in the
  meantime.** When a pull request was done, automatic archiving checked that its
  commits were all in the pull request and then deleted the branch by name. A
  commit made in between, for example by another Git client, was deleted with it.
  Tempest now deletes the branch only if it is still where it was when it was
  checked. Otherwise the branch is kept, and a notice says so. The Archive and
  Delete dialogs do the same for commits made after the dialog opened, also by the
  repository's archive script.

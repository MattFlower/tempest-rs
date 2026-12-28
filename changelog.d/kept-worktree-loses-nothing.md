### Fixed

- **Archiving a worktree no longer loses work that Git does not tell of.** While a
  file has unsaved changes in the built-in editor, the Archive and Delete dialogs ask
  you to save or close it first, and automatic archiving waits. Before, the changes
  were lost even if the worktree was kept in the end. When a submodule has commits or
  stashes that are on no remote branch, the dialogs now say so before anything is
  ended, an agent that asks for the archive is told, and automatic archiving waits.
- A worktree whose folder could only be deleted in part is archived, with a notice
  that says where the rest is. Its tabs were started again in what was left.
- Quitting Tempest while a worktree is being archived, or while the dialog asks about
  changes that turned up, no longer loses the tabs in its other windows.
- A reply to a review comment that could not be posted while its worktree was being
  archived says so and can be sent again, if the worktree is kept. It stayed at
  "Approved".

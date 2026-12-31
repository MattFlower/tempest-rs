### Fixed

- **Deleting a worktree on an SSH host no longer deletes a branch that got a new commit in the meantime.** Before, choosing **Delete with Branch** on a host worktree, **Delete with Branches** when keeping a fan-out contestant on an SSH host, or cleaning up an unused ticket worktree on a host deleted the branch by name, so a commit made on the host after the confirmation appeared was lost. Tempest now deletes the branch only if it still points to the commit it had when Tempest checked it, keeping the branch and telling you if it changed.

### Fixed

- When another Tempest process is slow to finish with the list of worktrees being
  placed, a worktree that was not made after all, or was deleted, no longer goes on
  counting as an agent starting on its machine for up to ten minutes. Tempest used to
  give up after two seconds, which could send the next worktree elsewhere.

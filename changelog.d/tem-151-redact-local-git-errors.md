### Fixed

- Errors from Git and Jujutsu about repositories on this Mac now hide sign-ins, queries,
  and tokens in any addresses they name, matching what Tempest already did for SSH hosts.
  Before, failing commands such as listing worktrees, archiving or deleting a worktree,
  fetching or pushing in the Git view, or starting a fan-out run could show or return
  credentials from an address that Git or Jujutsu printed in its error.

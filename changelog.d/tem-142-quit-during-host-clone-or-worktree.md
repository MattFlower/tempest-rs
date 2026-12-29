### Fixed

- **Quitting while automatic ticket pickup is cloning a repository on an SSH
  host, creating its worktree, or running a local prepare script no longer
  strands the ticket In Progress without an agent.** Previously, Tempest only
  recorded a pending launch after a host finished cloning, creating, and listing
  the worktree—and on this Mac only after the repository's prepare script had
  finished—so quitting in between left the ticket In Progress with no agent and
  any newly cloned host repository missing from the sidebar. Tempest now records
  the claim before cloning or creating a worktree; on the next run it returns an
  interrupted ticket to its previous status (unless it was already moved or
  claimed elsewhere), adds any finished host clone to the sidebar, and cleans up
  any half-created worktree once its machine is reachable. On this Mac, the
  launch is now recorded before the prepare script runs, so quitting during a
  long prepare script re-runs the script and starts the agent on the next launch
  just as it does on SSH hosts.

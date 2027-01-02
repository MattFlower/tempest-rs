### Fixed

- Passwords given to a command by a short option, as in `mysql -psecret`,
  `sshpass -p secret` or `redis-cli -a secret`, are now hidden wherever Tempest hides
  passwords in text it shows or gives to agents.
- When an agent asks for its worktree to be archived, the list of busy tabs it gets also
  hides tokens that follow a `_` or `-` in a tab's name, names of unsaved files that
  their folder shows to be a password, and secrets in the names of running programs.
  This works with an older Tempest app on the other end too.
- Messages about a repository on an SSH host no longer repeat a password that is in the
  repository's path.
- An agent that asks for its worktree to be archived is told of every busy tab when two
  terminals on one machine have the same ID, and cannot confirm a warning that another
  terminal was given.
- Keeping one contestant of a run no longer closes the tabs of another on an SSH host
  that cannot be deleted, because it has other worktrees inside it or got changes while
  Tempest was asking. It is skipped, and Tempest says why.

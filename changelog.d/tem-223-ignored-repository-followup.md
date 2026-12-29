### Fixed

- Deleting or archiving a worktree also warns about local commits in an ignored bare
  repository whose `HEAD` file is tracked by the outer repository.
- On SSH hosts, an ordinary ignored `HEAD` file inside a folder whose name contains
  characters Git quotes (such as a tab) no longer causes the pre-delete check to treat a
  clean worktree as unknown.
- Redacted credentials from nested `git status` failure messages during archive checks, and
  scrubbed commit subjects, URLs, branch names, and author names from reflog entries before
  sending them from SSH hosts.

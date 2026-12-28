### Fixed

- The counts of what a worktree changed no longer include a generated or vendored file that
  was deleted together with its `linguist-generated` or `linguist-vendored` rule in
  `.gitattributes` when Git is older than 2.40. This was so for worktrees on SSH hosts, as
  compared in Agent Runs (Ubuntu 20.04 and Debian 11 have such a Git), and on this Mac.

### Fixed

- What Agent Runs counts as changed in a worktree on an SSH host is now right for files with
  the character `�` (U+FFFD) in their name. Files like that marked `linguist-generated` or
  `linguist-vendored` in `.gitattributes` were counted although they are to be left out, new
  ones were not counted at all, and none of them was in the list of changed files.
  They are still counted as before when another changed file has a name that is not valid
  UTF-8, as Tempest cannot tell the two kinds of name apart then.

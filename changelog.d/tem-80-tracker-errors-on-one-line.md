### Fixed

- **What Linear or ptrack says went wrong no longer splits a pickup notice.** An
  error of several lines is shown as one, with a `·` between them, so none of it
  looks like a message of its own. A line break in a team's key is shown as a space.
- `tempest worktree create --from-issue` prints the issue's title on one line,
  without terminal escape sequences. A line break in it could look like another of
  the worktree's details.
- Terminal codes that choose a character set no longer leave stray characters such
  as `$B` in a ticket's title.
- **New Worktree** no longer highlights an issue of this repository when you enter
  the same number in another one, such as `owner/other#42`.

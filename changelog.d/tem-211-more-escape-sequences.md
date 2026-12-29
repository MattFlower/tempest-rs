### Fixed

- Titles and descriptions of issues, review comments, CI logs and custom instructions no
  longer lose the text after a terminal escape sequence that was cancelled partway.
- The errors and page text the `tempest` command shows no longer have the text of 8-bit
  terminal escape sequences in them, such as a window title.
- An access token that Claude Code repeats in an error is now also hidden when there is a
  malformed color code before or inside it.
- The name of the sender's worktree is now cleaned of terminal escape sequences and line
  breaks in the header of a message to an agent, as the message itself is.

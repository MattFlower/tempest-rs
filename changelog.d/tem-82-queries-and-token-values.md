### Fixed

- An address with a query, such as
  `https://forge.example/team/app.git?token=…&next=/app`, is no longer sent to
  an SSH host to clone when the query has a slash in it. Tempest already refused
  the others, as a query can hold a token.
- When cloning a repository on an SSH host fails, a line of the message in which
  the server names a token from the address in another way than the address does
  is now left out. Only the token as the address has it was hidden.

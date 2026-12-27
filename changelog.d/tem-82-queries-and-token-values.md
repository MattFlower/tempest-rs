### Fixed

- An address with a query, such as
  `https://forge.example/team/app.git?token=…&next=/app`, is no longer sent to
  an SSH host to clone when the query has a slash in it. Tempest already refused
  the others, as a query can hold a token.
- When cloning a repository on an SSH host fails, a token in the path of its
  address is now also hidden where the server names only the token, not the
  whole part of the address it is in.

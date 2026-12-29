### Fixed

- Errors from a failed fetch or clone on an SSH host now hide tokens that start or end with
  `+` in a remote address's query — or with whitespace in its query, fragment, or sign-in —
  even when the server trims those spaces before repeating the token (as long as at least
  eight characters remain). Before, a token such as `?token=swordfish+` could appear in the
  error message if the server trimmed the trailing space before reporting it.

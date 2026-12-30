### Fixed

- Errors from a failed fetch or clone on an SSH host now also hide tokens when a server
  repeats them with JSON string escapes (such as `\"`), across multiple lines prefixed with
  `remote: ` by Git, with interior spaces re-encoded as `+` after trimming, or with
  percent-encoded edge spaces around non-UTF-8 bytes.

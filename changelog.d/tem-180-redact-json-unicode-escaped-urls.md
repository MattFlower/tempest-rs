### Fixed

- Failed prepare and archive script output, Git errors, and SSH host messages now also hide sign-ins, queries, fragments, and tokens in addresses whose punctuation JSON wrote as Unicode escapes (such as `\u002f` for `/`, `\u003a` for `:`, `\u0040` for `@`, `\u003f` for `?`, or `\u0023` for `#`). Previously only backslash-escaped slashes (`\/`) were recognized, so a password or token in an address using `\u002f` or `\u0040` could remain visible.

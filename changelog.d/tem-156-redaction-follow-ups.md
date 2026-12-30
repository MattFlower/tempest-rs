### Fixed

- Failed-fetch and Git error messages on SSH hosts now hide credentials inside JSON-escaped addresses (`https:\/\/…`), match non-UTF-8 percent-escaped password bytes regardless of hex case (such as `%ff` for `%FF`), and keep unrelated Git error lines visible when one line of a multiline password matches.

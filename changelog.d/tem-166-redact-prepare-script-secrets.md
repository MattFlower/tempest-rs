### Fixed

- Failed prepare scripts (on this Mac and on SSH hosts) and archive scripts (on this Mac) now redact secrets printed outside URLs—such as `Authorization` and `Cookie` headers, `Bearer` tokens, secret environment variable assignments like `NPM_TOKEN=...`, well-known provider tokens, JWTs, and PEM private keys—before showing output or returning it to agents. Previously only credentials inside URLs were hidden.

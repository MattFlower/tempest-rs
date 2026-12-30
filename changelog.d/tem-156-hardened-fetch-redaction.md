### Fixed

- Failed-fetch warnings on SSH hosts now also hide short passwords fused into identifiers, URL-shaped passwords echoed by the server, multiline passwords split across Git's `remote: ` prefixes, passwords in rewritten addresses whose path contains non-UTF-8 bytes, and fail closed when the fallback address lookup cannot answer.

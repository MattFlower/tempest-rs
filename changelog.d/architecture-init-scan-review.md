### Added

- `tempest arch init` proposes an architecture policy from source imports and Git history. Preview it with `--deterministic --dry-run` or export a dependency diagram with `--mermaid`.
- `tempest arch scan` lists potential dead code, frequently changed files with legacy dependency violations, and files in different modules that repeatedly change together.
- Change Review reports new architecture violations under **Fix**. A verified quotation showing the requested wiring moves the finding to **Ask first**.

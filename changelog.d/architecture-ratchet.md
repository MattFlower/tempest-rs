### Added

- `tempest arch check` reports new dependency violations and cycles in Rust, TypeScript, and JavaScript projects. Record existing exceptions with `tempest arch ratchet --freeze` and remove resolved ones with `--tighten`.
- `tempest arch move` moves a source file and updates its imports. Use `--dry-run` to preview the affected files.

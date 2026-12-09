### Fixed

- `tempest arch move` preserves incoming Rust includes and disambiguates TypeScript imports when a sibling file has the same name. It also checks package entrypoints before moving a file.
- Interrupted Gardener runs release their worktree slots. Verification failure reports redact common credentials before sending the output to the builder.

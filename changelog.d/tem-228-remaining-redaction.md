### Fixed

- Closed additional secret-redaction edge cases in Sources and SSH host errors: Secrets in fetched Sources URLs are now shared with sibling search rows, double-percent-encoded search assignments are redacted, quoted YAML keys (`'X-Api-Key'`), multiline indented YAML quoted scalars, YAML `\xHH` hex escapes, column-zero uppercase folded `AUTHORIZATION=Basic` lines, and `/`-prefixed `Authorization=` paths are handled, and remote Git repository-root, command timeout/truncation, build-file probe, restore-refusal, and remote image/prompt upload path errors are now redacted.

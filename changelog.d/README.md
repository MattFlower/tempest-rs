# Unreleased Changelog Fragments

Unreleased changelog entries live in this directory — one Markdown file per
pull request — instead of editing `CHANGELOG.md` directly. Because each pull
request adds its own file, parallel pull requests do not conflict on
`CHANGELOG.md`.

## Adding an entry

Create a new `.md` file in this directory with a descriptive name (for example
`tem-42-fix-terminal-resize.md` or `worktree-order.md`) containing one or more
Keep a Changelog headings (`### Added`, `### Fixed`, `### Changed`,
`### Removed`) and `- ` bullet items:

```markdown
### Added

- **Short bold summary.** Plain-sentence details written for the person using
  Tempest, matching the style in `CHANGELOG.md`.
```

A single fragment may include multiple headings if one pull request both adds
and changes behavior. Leave out empty headings.

Always add a new fragment file per pull request rather than editing an existing
fragment in `changelog.d/` (cutting a release deletes consumed fragments, so
editing an existing one can conflict with a release). If two fragments describe
the same unreleased feature, `/release` combines them when folding entries into
`CHANGELOG.md`.

## Checking and releasing

- Validate fragments and `CHANGELOG.md`: `scripts/changelog.py check`
- Preview the next release's notes: `scripts/changelog.py preview`
- Fold fragments into `CHANGELOG.md` when cutting a release (used by `/release`):
  `scripts/changelog.py release <VERSION> --date YYYY-MM-DD`

### Fixed

- Opening an older saved Change Review report (in the app, Markdown pages, `tempest review show`, or `--json` / MCP output) now also filters stale finding-number references from "Serious if left" explanations without modifying the saved file on disk. Previously, that safeguard only ran on new reviews and re-reviews, so opening an older report directly could still display stale finding IDs.

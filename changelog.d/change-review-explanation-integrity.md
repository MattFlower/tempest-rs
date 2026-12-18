### Added

- **Informational provenance for Change Review citations.** Under **Ask first** in Change Review reports (in the app, Markdown pages, `tempest review` output, and `--json` reports), quoted statements of intent and alternative-reading passages now note whether the text came from the request, was already present at base (including text removed in the reviewed version), was found only in the reviewed version at the cited path, matched only across combined diff lines, could not be compared with base, came from an unavailable source outside the worktree, or was not found inside the inspected source. Placement and verification rules stay unchanged, and older saved reports continue to load and display cleanly.

### Fixed

- **Prevented stale finding-number references in Change Review harm explanations.** Previously, a "Serious if left" explanation could cite another finding's number (such as `F10`) that shifted to a different finding after sorting or when carried into a re-review. Change Review now asks for self-contained explanations grounded in a realistic, reachable trigger and omits any explanation containing a finding ID token (including on carried findings) while keeping the finding, its seriousness ranking, claim, and evidence intact and rendering `Serious if left` without a dangling colon.

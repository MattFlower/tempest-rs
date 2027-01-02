### Fixed

- **Update PR** (both locally and on SSH hosts) now pushes to the configured remote branch name when a branch is pushed under another name (such as through `remote.<name>.push` or tracking a renamed upstream), verifies that the resolved destination matches the linked pull request before pushing, and refuses when push configuration is unreadable, ambiguous, or targets a non-branch ref such as `refs/for/main`.
- Creating a local branch at an already-pushed commit after pushing under that remote name no longer hides the pushed pull request, and under `push.default = current` or `matching` a same-second push tie now resolves to the local branch name.
- **View PR in Browser** for numeric or otherwise ambiguous branch names (such as `123`, `#123`, or `+123`) now inspects matching candidates instead of stopping at a newer unrelated fork pull request, and background pull request lookups now drop stale results if a branch's push mapping changes while GitHub is being queried.

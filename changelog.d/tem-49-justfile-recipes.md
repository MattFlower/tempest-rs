### Added

- The Run menu now offers the recipes of a worktree's justfile, run with `just`, alongside `package.json` scripts and Maven and Gradle tasks. This works for local worktrees and folders on SSH hosts. Private recipes, recipes that need arguments and recipes for another system (such as `[linux]` ones on a Mac) are left out. Manage Scripts has a Justfile recipes switch to turn them all off, and you can hide single recipes there like other scripts.

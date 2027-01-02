### Fixed

- **PR Review now checks each worktree's live branch and restarts an in-flight pull request load when local checkout info arrives.** Previously, PR Review could keep matching a worktree after you switched it to another branch before the sidebar refreshed, could miss a newly loaded pull request checkout link that arrived during the initial pull request fetch, could let an unlinked review branch resolved to another repository's pull request fall through to a same-named head branch, and could match a Jujutsu workspace after its checked-out commit was no longer in its history.

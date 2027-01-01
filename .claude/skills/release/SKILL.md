---
name: release
description: Cut a release of Tempest. Folds changelog.d/ fragments into CHANGELOG.md, suggests a version, updates Cargo.toml, tags, pushes, and verifies the GitHub release. Use when the user says "cut a release", "make a release", "release", or "tag a release".
allowed-tools: Bash, Read, Edit, AskUserQuestion
---

# Release Skill

Cut a new release of Tempest. Follow these steps exactly. Nothing is
pushed until the user has confirmed the version in Step 1.

## Step 1: Determine the version

1. Check that you are in the main checkout, not a git worktree: if `git rev-parse --git-dir` and `git rev-parse --git-common-dir` print different paths, stop and tell the user to run the release from the main checkout.
2. Check that the checkout has a remote to release from: `gh repo view --json nameWithOwner -q .nameWithOwner`. Call what it prints REPO. If there is none, stop and say so.
3. Check that the checkout is on main, matches `origin/main` and has no changes: `git fetch origin`, then `git status --short` prints nothing and `git rev-parse HEAD` equals `git rev-parse origin/main` (with jj: `jj st` shows an empty working copy on top of `main`, and `main` equals `main@origin`). If not, stop and tell the user what differs. Call that commit SHA.
4. Check that CI passed on that commit: `gh run list --repo REPO --workflow CI --commit SHA --json databaseId,status,conclusion`. The CI workflow runs on every push to main (tests, `cargo fmt --check`, clippy), so this stands in for building and testing here. (It skips lint and test on the `Release X.Y.Z` commits this skill pushes, so the commit before the last release has a full run; the release commit's run shows them as skipped.)
   - **completed, success**: go on.
   - **in progress or queued**: tell the user, watch it with `gh run watch RUN_ID --repo REPO --exit-status`, and go on only if it succeeds.
   - **failure or cancelled**: stop and report it (`gh run view RUN_ID --repo REPO --log-failed`). Do not release a commit whose CI is red.
   - **no run for the commit**: tell the user, and ask whether to run `cargo test --workspace` here instead. Go on only if they agree and it passes.
5. Run `scripts/changelog.py check` and `scripts/changelog.py preview --require-entries` to review the unreleased fragments in `changelog.d/`.
6. If `changelog.d/` has no fragment files (`preview --require-entries` exits non-zero), stop and tell the user there is nothing to release.
7. Based on the scope of changes, suggest a version number following semver. Show the user the summary and your suggested version.
8. Ask the user to confirm or provide a different version number. Do not proceed until confirmed.

## Step 2: Determine today's date

Run `date +%Y-%m-%d`. Do not guess or hardcode the date.

## Step 3: Update CHANGELOG.md

1. Fold the fragments in `changelog.d/` into `CHANGELOG.md` and remove the consumed fragment files:

```
scripts/changelog.py release VERSION --date YYYY-MM-DD
```

2. Read the new `## [VERSION]` section at the top of `CHANGELOG.md`. If multiple fragments covered the same feature (for example an initial PR and a follow-up PR), combine them into one cohesive entry in `CHANGELOG.md`.
3. Run `scripts/changelog.py check` and verify the top of `CHANGELOG.md`. The release workflow takes its notes from the `## [VERSION]` section, so the heading must have exactly that form (`## [VERSION] - YYYY-MM-DD`), empty subsections are omitted, and `## Unreleased` stays at the top pointing to `changelog.d/`.

## Step 4: Update the version

The version is in one place: `version` under `[workspace.package]` in the root `Cargo.toml`. Every crate, the bundle's `Info.plist` (`scripts/bundle.sh` reads it from there) and `TERM_PROGRAM_VERSION` follow it.

1. Change it with the Edit tool.
2. Run `cargo update --workspace` so that `Cargo.lock` takes the new version (it rewrites only the workspace crates' entries and compiles nothing). Check with `git status --short` and `git diff --stat` that only `CHANGELOG.md`, `Cargo.toml`, `Cargo.lock`, and the removed fragments in `changelog.d/` changed, and that the `Cargo.lock` diff is only the workspace crates' version lines.

No local build or test run: Step 1 checked that CI passed on this commit, and the release workflow runs `cargo test --workspace` again and publishes nothing unless it passes. For the same reason CI skips lint and test on the release commit itself: it recognises a push to main whose first line is exactly `Release VERSION`, so keep that message. Do not add `[skip ci]` to it: the tag push's head commit is the release commit, and GitHub could skip Release Build as well.

## Step 5: Commit

```
git add CHANGELOG.md Cargo.toml Cargo.lock changelog.d
git commit -m "Release VERSION"
git push
```

(If the checkout has a `.jj` directory, use jj instead: `jj describe -m "Release VERSION"`, `jj new`, `jj bookmark set main -r @-`, `jj git push`. Never use git to commit in a jj repository.)

## Step 6: Tag the release

```
git tag -a vVERSION -m "Release VERSION"
git push origin vVERSION
```

(With jj: `jj tag set vVERSION -r main`, then `git push origin vVERSION`.)

## Step 7: Verify the release workflow

1. Wait a few seconds, then `gh run list --repo REPO --limit 3`.
2. Find the Release Build run the tag started and watch it in the background, with a 20-minute timeout (a cold Rust build, two notarisations): `gh run watch RUN_ID --repo REPO --exit-status`.
3. When it completes:
   - **success**: check the release with `gh release view vVERSION --repo REPO` and give the user its URL. Its assets must include `latest.json`: installed copies of Tempest look for updates there, at `https://github.com/REPO/releases/latest/download/latest.json`.
   - **failure**: fetch the logs with `gh run view RUN_ID --repo REPO --log-failed` and report the error. Do not delete the tag or retry without asking.

## Notes

- The workflow (`.github/workflows/release.yml`) signs with a Developer ID and notarises; it needs the `APPLE_*` secrets on the repository. Its first run has not happened yet: expect to fix something.
- The workflow builds the stable channel (`CHANNEL=stable scripts/bundle.sh`): `Tempest.app`, `com.tempest.app`, data in `~/.config/tempest`. Versions continue tempest2's (0.26.0 was its last), so the first release from this repository is 0.27.0.
- Its last step writes the Homebrew cask (`packaging/homebrew/tempest.rb.template`) to `Casks/tempest.rb` in the owner's `homebrew-recipes` repository, which needs the `HOMEBREW_TAP_TOKEN` secret.
- To try signing and notarising on this machine without publishing anything: `CHANNEL=stable SIGN_IDENTITY="Developer ID Application: …" NOTARIZE_PROFILE=<notarytool keychain profile> DMG=1 scripts/bundle.sh`.

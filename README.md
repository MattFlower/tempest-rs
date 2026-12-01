# Tempest 3

A native macOS workspace for developers working alongside AI coding agents:
terminals, an editor, a browser, language servers and Git/Jujutsu tools in one
window, with Claude, Codex, Pi and Antigravity as tabs.

This is the Rust + [GPUI](https://gpui-kit.com/) rewrite of Tempest. It is one
native process: the terminal is painted straight to Metal and there is no web
view between a keystroke and the screen. The Tempest it replaces
(`~/code/tempest2`, Bun and TypeScript) is still the released app; this one is
not released yet.

## Status

Usable day to day, not yet at parity. `PORTING.md` is the honest account: one
row for each area of tempest2 with what is done and what is not, and a table of
the places where Tempest 3 deliberately differs. `PLAN.md` is the plan the work
follows.

What is there:

- **Workspaces** for each repository (git worktrees, jj workspaces), with
  prepare and archive scripts, and a sidebar that shows each one's branch,
  changes and how its agents are doing.
- **Terminals** that outlive the app (hosted by `herdr-core`, which Tempest
  offers to install if it is missing), with search,
  clickable links, and files dropped in as paths.
- **SSH hosts**: terminals and agents on another machine reached with ssh,
  in folders that sit in the sidebar beside the local workspaces.
- **Agents**: Claude, Codex, Pi and Antigravity, resumed where they left off,
  with activity dots, an Attention list, notifications, and the `tempest`
  command line and MCP tools they use to show pages and talk to each other.
- **Editor**: Neovim in a tab, or a built-in editor with Vim keys, language
  servers (hover, completion, go to definition, code actions), formatters
  and change marks.
- **Version control**: a Git view and a jj view (stage, commit, push, rebase,
  bookmarks) with syntax-coloured diffs, and an AI Context panel that shows
  which agent sessions touched a file.
- **Pull requests**: open and update them, see their state, and review them in
  Code Review.
- **Browser** tabs with bookmarks, a markdown viewer and an image viewer.
- **Scripts** from the repository's settings, `package.json`, Maven and Gradle,
  run in a Run pane.
- **Usage**: today's tokens and cost, and how much of each subscription plan
  is used, in the status bar.
- **Settings** in one place (⌘,): dark or light, the editor, notifications,
  agents and their keys (kept in the Keychain), shortcuts, programs.

## Build and run

Rust is pinned in `rust-toolchain.toml`. From the repository's root:

```sh
cargo build --release
./target/release/tempest-app
```

Build the whole workspace, not just the app: it looks for the `tempest` command
line and the hook helper beside its own executable.

A development build keeps its data in `~/.config/tempest3-dev` (seeded once
from an installed Tempest's settings, which are never changed) and its
terminals in the `tempest3-dev` session of `herdr-core`. Set
`TEMPEST_CONFIG_DIR` to use another directory, and `TEMPEST_NO_DAEMON=1` to run
without `herdr-core`, in which case terminals end with the app.

To make an app bundle:

```sh
scripts/bundle.sh        # target/bundle/Tempest Dev.app, signed ad hoc
CHANNEL=stable scripts/bundle.sh   # target/bundle/Tempest.app: the released app (data in ~/.config/tempest)
```

The bundle is named and identified apart from tempest2's, so both can be
installed.

## Working on it

```sh
cargo test --workspace
cargo fmt --all && cargo clippy --workspace --all-targets -- -D warnings
```

`AI_DOCS/` explains the parts that are easy to get wrong (terminals and
herdr-core; testing and smoke runs). `CLAUDE.md` has the layout of the crates, the rules the code keeps to (the main
thread only paints; logic crates know nothing of the UI; contracts with other
programs match tempest2), and the environment variables that script a run of
the app for a screenshot.

Tests can drive the whole app on a scratch repository: see
`crates/tempest-app/src/app_view/test_support.rs`.

## Programs it uses

Found on your `PATH`, or where Settings → Programs says: `git`, `jj`, `gh`,
`rg`, the agents themselves (`claude`, `codex`, `pi`, `agy`), `hc`
(herdr-core), and `bun` or `npx` to run `ccusage` for the usage figures.

## Licence

MIT. No GPL code: Zed's `editor`, `terminal` and `vim` crates are not used.

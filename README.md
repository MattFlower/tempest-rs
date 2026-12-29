# Tempest

**Code with agents. Without the tab sprawl.**

Tempest is a native macOS workspace for developers working alongside AI coding
agents. Claude, Codex, Pi and Antigravity run as tabs next to your terminals,
an editor with language servers, a browser, and Git and Jujutsu, in one fast
window. That works on your own machine or on any machine you can ssh to.

![Tempest: three worktrees in the sidebar, a Rust file in the editor, tests passing in a terminal beside it](website/static/hero-worktree.webp)

[Website](https://gotempest.net) · [Download](https://github.com/MattFlower/tempest-rs/releases/latest) · [Keyboard shortcuts](https://gotempest.net/docs/keyboard-shortcuts.html) · [Release notes](CHANGELOG.md)

## Install

```sh
curl -fsSL https://gotempest.net/install.sh | sh
```

The [install script](packaging/install.sh) downloads `Tempest.zip` from the
latest release and checks it before installing anything: its SHA-256 against
the release's `SHA256SUMS`, its code signature (it must be signed by Tempest's
Developer ID team, `24P9P34MKT`), and Gatekeeper's assessment, which requires
Apple's notarisation. It puts `Tempest.app` in `/Applications`, or in
`~/Applications` if `/Applications` isn't writable, and never uses sudo. It
links the `tempest` command line into `~/.local/bin`, leaving alone anything
there that isn't Tempest's. Run it again to reinstall or update; it asks before
quitting a running Tempest. `TEMPEST_VERSION`, `TEMPEST_INSTALL_DIR`,
`TEMPEST_BIN_DIR` and `TEMPEST_NO_CLI=1` change what it does; the script's
header lists them all.

Or with Homebrew:

```sh
brew tap MattFlower/recipes
brew install --cask tempest
```

Or download `Tempest.dmg` from the [latest release](https://github.com/MattFlower/tempest-rs/releases/latest).
It runs on macOS 13 or later on Apple silicon, and it is signed and notarised.

### Updates

Tempest looks for a new release in the background a minute after it opens and
every six hours after that. When there is one, the status bar says so. Click it,
or run **Check for Updates…** from the command palette or the Tempest menu, to
install it. The update is downloaded and checked in the same three ways as the
install script, and it replaces the app after Tempest quits. Tempest asks
first, every time, unless you turn on **Install updates when Tempest quits** in
Settings → General. **Check for updates automatically**, on the same page,
turns the background checks off. A copy installed with Homebrew isn't replaced:
Tempest tells you to run `brew upgrade --cask tempest`. Development builds
never update themselves, and neither does a Mac with Gatekeeper's assessments
turned off, where notarisation can't be checked. If an update could not be put
in place, Tempest says why the next time it opens.

Tempest keeps your terminals in [herdr-core](https://herdr.dev). If herdr-core
isn't installed, Tempest offers to install it the first time it opens.

## Why Tempest

**Your agents, side by side.** Claude Code, Codex, Pi and Antigravity are tabs,
not separate windows. Each one resumes its conversation when you come back. A
dot on every worktree tells you whether its agent is working, waiting for you,
or finished. ⌘⇧A jumps to the next agent that needs you.

**Terminals that outlive the app.** Quit Tempest, update it, or let it crash:
your shells and agents keep running in herdr-core, and they're back when
Tempest opens. Terminal output is painted straight to Metal, with no web view
between a keystroke and the screen.

**A worktree per task.** Each piece of work gets its own git worktree or jj
workspace, with its own tabs, terminals and agents. The sidebar shows each
one's branch, its changes and how its agents are doing.

**Other machines, too.** Add an ssh host, then a folder on it. Its shells and
agents sit in the sidebar beside your local work. They keep running when the
connection drops and pick up where they were when it comes back. A repository
there has its worktrees listed with your local ones, and when this Mac is
busy a new worktree can start on a host instead.

## What's inside

- **Editor**: a built-in editor with Vim keys, or Neovim in a tab. Language
  servers for over a dozen languages install themselves, with hover,
  completion, go to definition, find references, rename, signature help,
  symbols and code actions. It also has formatters and format on save.
- **Git and Jujutsu**: stage, commit, push, merge and rebase from one view,
  with syntax-coloured diffs. AI Context shows which agent session touched
  each file.
- **PR Review**: pull requests waiting on you or your team, and your own, in
  one list. You can read them, check them out into a worktree, or open them
  on GitHub.
- **Browser and viewers**: WebKit tabs with bookmarks, a markdown viewer that
  draws Mermaid diagrams, and an image viewer.
- **Tools for agents**: the `tempest` command line and MCP tools let agents
  show you pages, markdown and diagrams, and launch and talk to each other.
- **Computer use**: turn it on in Settings → Computer Use, and agents can
  read, click and type in the Mac apps you choose, behind the windows you are
  working in. You see who is using what, and can stop it at once.
- **Find anything**: ⌘P for files, ⌘⇧P for commands, ⌘⇧F to search the
  worktree. Every shortcut can be changed, chords included.
- **Scripts**: scripts from your repository's settings, `package.json`, Maven
  and Gradle run in the Run pane, each in its own tab.
- **History**: search past agent sessions and resume any of them.
- **Usage**: the status bar shows today's tokens and cost, and how much of
  each subscription plan you've used.

## Coming from Tempest 0.26

Tempest 0.27 is a rewrite in Rust on [GPUI](https://www.gpui.rs/). It reads the
same `~/.config/tempest` files, so your repositories, worktrees, settings,
shortcuts and bookmarks carry over. A few things from 0.26 aren't here yet, and
a few were left out on purpose. The [release notes](CHANGELOG.md) list both.

## Building from source

Rust is pinned in `rust-toolchain.toml`. From the repository's root:

```sh
cargo build --release
./target/release/tempest-app
```

Build the whole workspace, not just the app: the app looks for the `tempest`
command line and the hook helper beside its own executable.

A development build is kept apart from an installed Tempest. It keeps its data
in `~/.config/tempest3-dev` and its terminals in the `tempest3-dev` session of
herdr-core. Set `TEMPEST_CONFIG_DIR` to use another directory. Set
`TEMPEST_NO_DAEMON=1` to run without herdr-core, in which case terminals end
with the app.

```sh
scripts/bundle.sh                 # target/bundle/Tempest Dev.app, signed ad hoc
CHANNEL=stable scripts/bundle.sh  # target/bundle/Tempest.app, the released app
cargo test --workspace
cargo fmt --all && cargo clippy --workspace --all-targets -- -D warnings
```

`CLAUDE.md` describes the layout of the crates and the rules the code keeps to.
`AI_DOCS/` explains the parts that are easy to get wrong. `PLAN.md` and
`PORTING.md` record how the rewrite was planned and what it carried over.

Tempest finds these programs on your `PATH`, or where Settings → Programs says:
`git`, `jj`, `gh`, `rg`, the agents themselves (`claude`, `codex`, `pi`,
`agy`), `hc` (herdr-core), and `bun` or `npx` to run `ccusage` for the usage
figures.

## Licence

MIT. Tempest uses no GPL code: Zed's `editor`, `terminal` and `vim` crates are
not used.

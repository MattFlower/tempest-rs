### Added

- **Add repository can clone from GitHub, or create a repository there.** The
  button at the foot of the sidebar now opens a menu with three choices:
  - **Existing Folder…** adds a repository that is already on this Mac, as the
    button did before.
  - **Clone from GitHub or URL…** lists your repositories on GitHub (yours,
    your organizations' and those you collaborate on, the last 100 pushed to)
    to pick from, with a click or with ↑, ↓ and Return. You can also type any
    `owner/repository` or Git address. A
    private repository is cloned with your GitHub CLI sign-in if Git has none
    of its own.
  - **Create on GitHub…** makes a new repository, private or public, under your
    account or an organization (`organization/name`). It starts with a README,
    and is cloned and opened when it is ready.

  All three are in the command palette too: type "add repository". Listing and
  creating use the GitHub CLI (`gh`), signed in with `gh auth login`.

### Changed

- "Add Remote Repository…" moved from the **…** menu at the foot of the sidebar
  to **Add repository** → **Clone from GitHub or URL…**.
- Other worktree work no longer waits for a repository to finish cloning.

### Fixed

- Cloning a repository a second time with "Where to put it" left empty says that
  the folder is already there, rather than putting the clone inside it.
- A repository that Tempest could not save to its list (a full disk, say) is
  saved when you add it again. Before, it looked added and was gone at the next
  start.
- Closing the dialog while a repository is being cloned no longer closes
  whatever dialog you opened next, and a clone that then fails says so.

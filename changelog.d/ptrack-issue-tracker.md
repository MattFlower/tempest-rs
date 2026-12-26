### Added

- **Tempest now works with ptrack, a self-hosted issue tracker, as well as Linear.** Under **Settings → ptrack**, enter your server's address and an API key with the permissions "Read" and "Create and update issues" to connect. Tempest then does with ptrack what it does with Linear: **New Worktree → From ptrack** lists and searches your open issues and takes an ID or an address, the issue's description and comments go into the agent's prompt, issues move to In Progress and Done with their worktrees, the sidebar and Session panel link to them, and available tickets can be picked up automatically, with their own **Additional instructions**. You can have both trackers connected at once. `PTRACK_API_KEY` together with `PTRACK_URL` works too when nothing is connected in Settings.
- **Choose which issue tracker a repository uses.** **Repository Settings…** has a new **Issue tracker** choice between Linear and ptrack. Automatic pickup takes tickets from that one only, and each keeps its own team, status names and label, so switching never applies one tracker's settings to the other. Tickets already picked up stay in the tracker they came from. Repositories that use Linear today keep doing so without any change.
- `tempest worktree create --from-issue` and the `create_worktree` tool take ptrack issues: an address, or `ptrack:TEM-9`. An ID alone, such as `TEM-9`, is in the repository's chosen tracker; `linear:TEM-9` always means Linear.

### Changed

- The lightning button beside a repository in the sidebar now says which tracker it picks tickets up from.
- Follow-ups from Change Review are filed in ptrack when that is the repository's issue tracker and it has a team key.

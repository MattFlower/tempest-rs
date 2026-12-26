# Issue trackers: Linear and ptrack

ptrack is a self-hosted issue tracker whose `/graphql` speaks the part of
Linear's API that Tempest uses. Both are served by `tempest-linear`; the names
of its types (`LinearClient`, `LinearRepoConfig`, `linear_auto.rs`) are from
when Linear was the only one. `IssueTracker` says which is meant, and
`PerTracker<T>` holds one of something for each.

## Which tracker is meant

An identifier says nothing about where it is from: both can have a `TEM-9`,
and ptrack can hold issues imported from Linear with the same UUIDs.

- **An issue Tempest already knows** carries its `IssueSource` in
  `issue-links.json`, `linear-pending-launches.json` and every claim
  (`Ticket` in `linear_auto.rs`, which in ptrack also has the server: one used
  before can have had the same identifiers). Everything done to it later (Done on
  archive, a rollback) uses that tracker and *that tracker's* settings,
  whatever the repository has chosen since. A record without a source is from
  Linear.
- **Typed text** goes through `parse_any_issue_target`. A `linear:` or
  `ptrack:` prefix or an address decides. An identifier alone is in the
  repository's chosen tracker; without a choice, in the one that is
  connected, and in Linear if both or neither are (`provider::tracker_of`,
  which reads the Keychain: not on the main thread). In New Worktree it is in
  the tab's tracker.
- **Automatic pickup** follows `RepoSettings::auto_pickup()`, the only place
  that combines the choice with a tracker's settings. There is one choice
  (`issueTracker`), not two switches, so that both cannot be on.
  `choose_tracker` also turns the other's off, so switching back starts
  nothing by itself. A repository with `linear` settings and no `issueTracker`
  is on Linear, and nothing is written until something is chosen.
- A repository does not take a ticket whose identifier it is already working
  on, from either tracker: after a move from one to the other it is most
  likely a copy.

## What differs in ptrack

- **The address is part of the sign-in** (`Credentials::Ptrack`), http or
  https on any port. The key is only ever sent to that address: an issue
  address on another server is refused before anything is sent. In Settings a
  typed key stays beside the address it was typed for
  (`show_ptrack_address`), never beside the one a reload fills in.
- **Work on an issue stays on one server.** The sign-in is read again for each
  request and can be another server's by then, with an issue of the same
  identifier or UUID. `LinearClient`'s operations of several requests hold on
  to the server they began on (`on_connected_server`); what follows from an
  issue read before uses `on_server_of(url)`. A request for another server than
  the connected one is refused before it is sent.
- **Issue addresses are rewritten** to the connected address
  (`ptrack::set_issue_urls`). ptrack makes them from the request, and an
  archived worktree's ticket is only moved if its server
  (`LinkedIssue::workspace`) is still the one connected.
- **API keys only**: no OAuth, no Claude connector. Permissions are checked
  before anything else, so `connect_ptrack` finds out whether a key may write
  with an update to an issue that does not exist. A refusal for want of a
  permission comes with HTTP 200 (`Answer::Forbidden`) and does not mean the
  sign-in ran out.
- Emails are empty and the organization is always "ptrack", so the server's
  address is shown where Linear's workspace is.
- **No GitHub integration**: a merged pull request closes nothing. Prompts and
  pull request descriptions say `ptrack: TEM-9`, never `Closes TEM-9`, which
  Linear's own integration could act on. Tempest moves the ticket when the
  worktree is archived.
- Agents can use ptrack's MCP server (`<address>/mcp`) with a key the user
  gives them. Tempest never hands over its own.

## Testing

`FakeLinear::start()` and `FakeLinear::start_ptrack()` are in-process servers
that share issues, claims and statuses; the second checks permissions and
serves ptrack's addresses. `app_view/ptrack.rs` has both connected with the
same `TEM-9` in each. App tests never touch the Keychain: give
`core.trackers` a client over a `MemoryStore`. In a smoke run set
`TEMPEST_KEYCHAIN_SERVICE` (ptrack's item is that name with `-ptrack`).

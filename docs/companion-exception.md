# The companion daemon: an exception to "no server, no socket"

Status: **approved 2026-12-02.** Recorded in PLAN.md (decision 6 and
Phase 4) and in AI_DOCS/terminals-and-agents.md.

The phone app (`~/code/tempest-mobile`, its PLAN.md) proposes a companion
daemon, `tempest-companion`, that listens on the network for paired
phones. This document argues against it first and proposes it only if
that argument fails.

## 1. The rule

tempest3 states it in three places:

- PLAN.md, Phase 4: "**Decided while building it (2026-11-30): there is no
  control service or socket in the app.**" The `tempest` command line
  talks to herdr-core directly and "works while the app is closed".
- AI_DOCS/terminals-and-agents.md: "There is no server inside the app and
  no socket of the app's own. Everything the three [the app, `tempest`,
  `tempest-hook`] need to share is in herdr-core."
- PLAN.md, decision 6: tempest2's Remote Control server, web dashboard and
  remote terminal hub are not ported, and "an iOS app will replace them".
  The control service is kept transport-neutral so that app can get an
  API later, but "nothing is designed for it now".

Why it is there, from those texts and the herdr-core spike
(`docs/herdr-core-spike.md`):

- **One source of truth.** herdr-core already hosts the terminals, keeps
  their status and labels, and knows how to type into a terminal without
  trampling a person's draft. A second server would be a second place for
  state to live and drift.
- **Nothing dies with the app.** A server inside the app is gone when the
  app is closed or crashed. The command line, which goes straight to
  herdr-core, is not.
- **No port or token to keep stable**, so no long-lived process is needed
  (the spike's words, about the MCP bridge).
- **Less to defend and less to keep up.** tempest2's server, dashboard and
  hub were a large surface, reachable from the network, for a feature few
  used.

There is already one exception: `browser.sock`, a `0600` socket in the
app that carries browser requests only and "must never grow into a
general control channel" (PLAN.md, Phase 4). It is local to the machine.
The daemon would be the second exception, and the first that can be
reached from another machine.

## 2. The case for doing without the daemon

### What herdr-core already offers a phone

These come from `hc --help`, `hc connect --help` and `hc schema` (hc
0.1.22):

- `hc connect [--session S]` speaks the whole API over stdin and stdout.
  `ssh mac hc connect --session tempest` is a documented use.
- `hc schema` is an OpenRPC document (74 KB, 37 methods) with JSON Schema
  for every parameter, result and error. A phone can vendor it.
- `hello` returns the protocol `generation`, the `methods` and the
  `features`. Errors carry a stable `data.kind`. The API is growth-only,
  enforced by a test against the last released schema.
- `events.subscribe` gives a snapshot, then every change in order, a
  `heartbeat` every 15 s, and `missed` plus a fresh snapshot for a
  subscriber that fell behind.
- `terminal.attach` has `observe` ("Watch only: never type or resize"),
  which is what the phone's live terminal needs.
- `terminal.send` (protects a person's draft), `terminal.keys`,
  `terminal.interrupt` and `terminal.read` cover answering an agent.

That is most of section 3 of the mobile plan, already built and already
held to the same rules. The companion API would largely restate
herdr-core's discipline one layer up.

### The design at its strongest

Appendix A of the mobile plan puts `hc connect` behind a forced command.
As written, that has a hole, and closing it makes the design stronger.

1. **The forced command cannot be bare `hc connect`.** `hc connect`
   exposes `machine.exec` (run any program), `terminal.run` (start any
   program in a terminal), `file.write` and `file.edit`, `machine.add`
   and `server.stop`. A key tied to `hc connect` is a key to a shell. So
   the forced command has to be a filter that Tempest owns. Call it
   `tempest phone-link`. sshd starts it for each connection. It reads
   requests on stdin and passes on only an allowlist, and it ends with
   the connection:

   ```
   restrict,command="/Applications/Tempest.app/Contents/MacOS/tempest phone-link" ecdsa-sha2-nistp256 AAAA… iPhone
   ```

   `restrict` turns off port, agent and X11 forwarding and the pty.
2. **Do not make the phone read labels.** If `phone-link` answers in
   phone-shaped terms (worktrees, agents, a status worked out by the same
   code the app uses) and passes through only the attach byte stream,
   the phone depends on a contract Tempest owns, not on labels. This is
   the companion API carried over ssh's stdin and stdout instead of TLS.
3. **Notifications from what already runs.** `tempest-hook` runs on every
   status change, with Tempest closed. It can send to the relay or write
   a CloudKit record. Failing that, a notifier can run as a kept
   herdr-core terminal: a resident process, but with no socket.

What this buys:

- **No listener of Tempest's own.** The pre-authentication surface is
  OpenSSH, which has had decades of scrutiny. The daemon's would be new
  Rust code.
- Each phone is one readable line in `authorized_keys`. Removing the line
  revokes the phone.
- macOS already advertises `_ssh._tcp` over Bonjour when Remote Login is
  on.
- The Secure Enclave keys the plan wants are P-256, which SwiftNIO SSH
  supports (`ecdsa-sha2-nistp256`).
- Tailscale and VPNs reach port 22 the same way they would reach the
  daemon.
- **On this Mac, Remote Login is already on:** port 22 answers. For a user
  like that, the ssh design adds no new listener at all.

### Testing the claim: what breaks on a phone that hasn't updated

The main argument for the daemon is that the phone updates slowly while
herdr-core's API and Tempest's label rules change often. Here is how
often, measured.

**herdr-core's protocol.** Its first commit was 2026-10-16 and it is now
at 0.1.22, about one release every two days. In that time:

- It has stayed at generation 1.
- It is growth-only, by test.
- `tempest-hc` carries no workaround for any particular hc version.

Known breaks for an old client: none. The risk is a generation bump. An
old phone would then be refused at `hello` (`unsupported_generation`)
and lose everything at once, on herdr-core's schedule, not Tempest's.
That is rare but total.

**Tempest's rules for reading labels.** tempest3 is three days old
(359 commits). A phone that reads labels itself, as appendix A has it,
must copy all of these:

| Rule | Where it lives |
|---|---|
| `tempest=1` marks ours. The id is `tempest.terminal`. Where an id appears twice, the live terminal wins. | `service.rs`, `all_agents` |
| The kind comes from `tempest.kind`. Shells have no status. | `Agent::of`, `Hosted::activity` |
| The worktree comes from `tempest.workspace` (the old name, kept for running terminals). Its name and repository come from Tempest's config and VCS, not from herdr-core. | `labels.rs`, `WorktreeManager` |
| Status is the core's 7501 state, or the hook's `tempest.status` label when that is later. | `HcTerminal::reported_state` |
| A status that arrived as a label also counts a turn, which only a watcher that saw it leave `working` can know. | `agents.rs`, the `labels` event |
| Finished and unseen means `turn > tempest.seen`. | `Hosted::activity` |
| A terminal on an SSH host belongs only to a folder on that same host. Its session and page labels are not trusted here. | `Hosted::from_terminal` |
| `blocked` means needs input, `working` means working, anything else means idle. The words are the agent's own (the hc schema's `Status`: "nothing is translated"). | `Hosted::activity` |

Changes in three days that an old phone would get **silently wrong**:

- 7eba04d (2026-11-30): status left in labels by sandboxed hooks, and
  the turn the app counts for them. On an old phone those agents stay
  "working" or "idle" and never show as finished.
- 18223ef (2026-12-01): the SSH-host rule. An old phone groups a remote
  terminal under the wrong worktree and trusts labels it should not.

774398f (2026-12-01) renamed workspaces to worktrees and kept the label
key on purpose, which shows labels are already handled with care. It
broke nothing.

So appendix A as written gets two silent breaks in three days of the
most intense porting. Changes will slow down, but a phone release takes
weeks to reach people, and some never update. The failure is the worst
kind for this app: not a crash but a wrong dot, with an agent that needs
you shown as idle.

**What that measurement settles.** The claim is true against appendix A
as written. It does not argue for a *network daemon*, though: refinement 2
above (the phone talks to `phone-link`, not to labels) removes all of it.
After that, the phone depends only on VT bytes from `attach`, which are
stable, and on a contract Tempest owns. The cadence argument decides
*who reads the labels* (Tempest, on the Mac). It does not decide *how the
phone connects*.

### What the ssh design still costs

1. **Remote Login is a switch for the whole system, and only an admin
   can turn it on.** With macOS's default `sshd_config`, it lets anyone
   with the account's password get a full shell from any network the Mac
   is on. Tempest cannot narrow that: editing `/etc/ssh/sshd_config` is
   out of bounds. For a user who already runs it, ssh adds nothing. For
   one who doesn't, enabling it so a phone app can work opens a wider
   door than the one we are trying to keep shut.
2. **Tempest has to write `~/.ssh/authorized_keys`.** That file is
   security-critical and is often managed by other tools (dotfiles,
   1Password's SSH agent, chezmoi). A bad write either locks people out
   or lets the wrong key in.
3. **macOS privacy rules.** Programs started by sshd get sshd's privacy
   grants ("Allow full disk access for remote users"), not the app's.
   Creating a worktree in a protected folder may fail from the phone and
   work from the app. Not tested here.
4. **A cold start on every connection.** A phone reconnects constantly:
   on coming to the foreground, on network changes, after the Mac
   sleeps. Each time means an ssh handshake, then `phone-link` finding
   the worktrees (git for each repository), then a snapshot. A resident
   process keeps a warm list.
5. **Notifications need a resident process anyway.**
   - `attention.rs` debounces: a prompt waits before it is announced,
     and so does a finished turn. It also collapses bursts and needs
     timers (`next_due`).
   - Quiet hours and "you are looking at it on the desktop" need state
     that outlives one event.
   - No hook runs when an agent crashes, and Pi has no hooks.

   One short-lived `tempest-hook` per event cannot do these, and the
   per-connection `phone-link` is gone while the phone sleeps, which is
   exactly when a push matters. So the ssh design still needs a
   long-lived Tempest process on the Mac. It just has no port.
6. **A second network stack on each phone:** an SSH library (SwiftNIO
   SSH on iOS, another on Android) beside `URLSession`. The live terminal
   becomes an ssh channel.

### Verdict

The case against the daemon **survives the cadence argument** and fails
narrowly, on costs 1 and 5:

- It needs a resident process anyway, for notifications.
- It makes a system-wide, password-capable shell door a prerequisite for
  a phone app, where a paired, API-only listener would not.

For a user who already runs Remote Login, cost 1 goes away, and ssh is
the narrower design.

The decision is close, so the exception below is drawn to keep the ssh
route open. The companion's handlers do not know their transport. If
this exception is ever withdrawn, the same API can be served as
`ssh mac tempest companion --stdio` behind a forced command, with the
same schema and fixtures, and the phone changes only its transport.

## 3. The exception, as narrow as it can be

### What it covers

- **`tempest-companion`**, one separate process.
  - Its binary sits in the bundle as a small app of its own,
    `Tempest.app/Contents/Helpers/TempestCompanion.app`, which is what
    lets it carry the iCloud entitlement and its provisioning profile.
  - It is **off by default.** Settings → Phone turns it on, which
    registers it with launchd (`SMAppService`). Turning it off
    unregisters it, and nothing of it then runs.
  - It is a fourth client of herdr-core, beside the app, `tempest` and
    `tempest-hook`. herdr-core stays the source of truth.
  - The only state of its own is its certificate, the paired phones, their
    notification preferences, the key their notifications are sealed with,
    and a record of which were sent (ids and times, no text). Restarting it
    loses nothing else.
- **No relay.** A `tempest-push-relay`, run off the Mac to hold the APNs
  key, was named here as the other way to send notifications. CloudKit was
  chosen instead (mobile plan, session 11, 2027-01-01) and works, so it is
  not built: the daemon writes sealed notifications to the user's own
  private iCloud database (`docs/companion-api.md`, "Notifications").

### What it offers

**Only the companion API** (`docs/companion-api.md`, schema in
`crates/tempest-companion/schema/`):

- Phone-shaped reads: hello, worktrees, agents, events, an agent's
  screen.
- Answering an agent: send, reply, keys, interrupt, mark seen.
- Starting Tempest's own agent kinds in a worktree Tempest knows, through
  `tempest-control`. A prompt is text given to the agent. It is never
  a command line.
- Creating a worktree, but only in a repository Tempest already has: a
  phone may not add repositories. **Decided by the user 2026-12-30.**
- Watching a live terminal, and typing into it (see the open question
  below).

Every endpoint is in the checked-in schema. A new endpoint is a change to
that schema, reviewed against this document.

### What it never covers

- A shell, a command line, or a program the phone names.
- `machine.exec`, `machine.add`, `server.*`, `file.*`, `doc.set`.
- Passing herdr-core methods through.
- Port forwarding.
- Reading or writing files.
- The MCP tools, or browser control.
- Any channel into the app. The app and the daemon learn about each
  other only through herdr-core and the config directory. The app also
  reads launchd's word on the daemon (its registration, `launchctl print`)
  and the `hello` the daemon serves to any client on loopback.
- Being a precedent. A later feature that seems to need a port, a socket
  or a resident process gets its own argued document and is refused by
  default. It is never folded into this one. Examples that would be
  refused under this exception:
  - a web dashboard;
  - an HTTP API for scripts;
  - a remote MCP endpoint;
  - Mac-to-Mac sync;
  - letting a desktop Tempest drive another Mac's agents.

### Its limits

- **Network.** Pairing and TLS exist since session 4
  (`docs/companion-api.md`, "Security"); the development token and plain
  HTTP are gone. So:
  - it listens only on the interfaces chosen in Settings, and on
    `127.0.0.1` alone until one is chosen;
  - it speaks only TLS with a pinned certificate;
  - only paired keys are let in, and pairing attempts are rate-limited;
  - it never asks for a router port to be opened.
- **Versions.** It serves `/v1`, and `/v2` beside it for twelve months
  once that ships. Nothing else.
- **Footprint.** Calls to herdr-core run on blocking threads, and one
  subscription is fanned out to every phone. With no phone connected it
  does little more than follow that subscription.
- **Review.** This exception is revisited whenever the companion API
  gains a feature class it does not list above, and at the first release
  that ships it.

### Typing into terminals (decided 2026-12-02)

Typing into a terminal is in scope (mobile plan, session 8). Typing into
a shell tab *is* running commands, so "never offers a shell" holds only
if shells are watch-only. Decided: **input goes only to agent
terminals.** Shell terminals can be watched but not typed into, unless
the user turns on "Allow typing into shells" in Settings → Phone. The
daemon refuses input to a shell with `kind: "shell_input_off"` while
that setting is off. That switch now exists, off by default
(`docs/companion-api.md`, "Live terminals").

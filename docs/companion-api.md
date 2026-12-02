# The companion API

The contract between `tempest-companion` and the phone apps. Why the
daemon exists, and what it must never do, is in
`docs/companion-exception.md`. The schema is
`crates/tempest-companion/schema/v1.json`, and recorded replies and events
are in `crates/tempest-companion/schema/fixtures/`.

## Stability rules

The phone app is updated rarely and the Mac every week, so these rules
come first.

1. **Versioned paths.** Everything is under `/v1`. Within a version the
   API only grows: new endpoints, new optional fields, new event types,
   new enum values. Nothing is removed, renamed or made to mean
   something else.
2. **Clients are tolerant.** Apps ignore unknown fields and unknown event
   types. Every enum has an `unknown` case on the client that is drawn
   sensibly: an unknown status is a grey dot, an unknown agent kind a
   generic agent, an unknown error `kind` is treated as `internal`.
3. **Features, not versions.** `GET /v1/hello` lists features. An app
   shows or hides what it can do from those, never by comparing version
   numbers.
4. **Breaking means `/v2`.** The daemon keeps serving `/v1` beside it for
   at least twelve months after `/v2` ships. A phone too old for every
   version the daemon serves is told to update, and Settings → Phone says
   so too.
5. **The schema is checked in and enforced.**
   - The reply and event types (`tempest-companion/src/api.rs`) generate
     `schema/v1.json` with schemars.
   - `tests/schema.rs` fails if that file is out of date. Regenerate it
     with `UPDATE_SCHEMA=1 cargo test -p tempest-companion --test schema`.
   - It also fails on any change that is not growth from
     `schema/v1.baseline.json`, the schema of the last released Tempest:
     - a definition, property, endpoint or enum value removed;
     - a type changed, widened or narrowed;
     - a required field made optional;
     - a tagged variant dropped.
   - The baseline is replaced only when a release ships.
6. **Recorded fixtures.**
   - `tests/daemon.rs` runs the real daemon against a scratch herdr-core.
     With `RECORD_FIXTURES=1` it writes what it heard to
     `schema/fixtures/`, with paths, ids and times made fixed.
   - Every fixture must decode into its type and encode back unchanged.
   - The phone app vendors the schema and fixtures at a pinned Tempest
     version, and its tests decode every one.
7. **Phone-shaped, not herdr-shaped.**
   - The API speaks of worktrees, agents and their status.
   - The status is worked out on the Mac (`tempest-companion/src/model.rs`,
     using `tempest-core::attention::Activity::from_report`, the rule the
     sidebar's dots use). No phone ever reads a herdr-core label.
   - Live terminals (later) are the one place raw bytes cross, as VT
     output.

## Transport and authentication

Until pairing exists (mobile plan, session 4):

- **Plain HTTP on `127.0.0.1` only.** The daemon refuses any other
  address.
- **The development token** goes in `Authorization: Bearer <token>` on
  every request but `hello`, the WebSocket included. It comes from
  `--token`, or `TEMPEST_COMPANION_TOKEN`, or else is made on first run
  and kept in `<data dir>/companion/dev-token` (mode `0600`).

Session 4 replaces both with TLS, a pinned certificate and paired keys,
which is a change of transport, not of the API.

## Endpoints

All replies are JSON. Times are milliseconds since 1970.

| Request | Token | Reply | Schema |
|---|---|---|---|
| `GET /v1/hello` | no | The daemon and what it can do | `Hello` |
| `GET /v1/worktrees` | yes | `{ "worktrees": [Worktree] }` | `WorktreeList` |
| `GET /v1/agents` | yes | `{ "agents": [Agent] }` | `AgentList` |
| `GET /v1/events` | yes | WebSocket of `Event` messages | `Event` |

`hello`:

```json
{ "name": "tempest-companion", "version": "0.29.0",
  "apiVersions": ["v1"], "features": ["worktrees", "agents", "events"] }
```

An **agent** is a coding-agent terminal of Tempest's (Claude, Codex, Pi,
Antigravity). Plain shell terminals are not listed yet. Its fields:

- `id`: the agent id that `tempest agent list` shows.
- `kind` and `label`.
- `status`, and `needs` (what a `needsInput` agent waits on, such as
  `permission`).
- `statusSince`.
- `worktreePath`, plus `worktreeId` and `worktreeName` when Tempest knows
  the worktree.
- `host`: the SSH host it runs on, or null on this Mac.
- `parentId` and `createdAt`.

See `fixtures/agents.json` for a full example.

**Statuses:**

| Status | Meaning |
|---|---|
| `working` | Running a turn |
| `needsInput` | Waiting for the person: a permission prompt or a question |
| `finishedUnseen` | Finished a turn nobody has looked at (its turn count is past `tempest.seen`) |
| `idle` | Waiting for a prompt, nothing unseen; also an agent that has reported nothing yet |
| `exited` | Its program ended; listed until the terminal is removed |
| *(client only)* `unknown` | Any value the client does not know |

A **worktree** carries `status`: the most urgent status among its agents,
in the order `needsInput`, `finishedUnseen`, `working`, `idle`, `exited`.
It is null when the worktree has no agents.

The lists are answered from the daemon's own up-to-date view, not by
asking herdr-core for each request. While herdr-core is not running,
they answer `503` with `herdr_core_unavailable`.

## The event stream

`GET /v1/events[?epoch=E&since=N]` upgrades to a WebSocket. The daemon
sends text messages, one JSON `Event` each, tagged by `type`:

| `type` | Fields | Meaning |
|---|---|---|
| `snapshot` | `seq`, `epoch`, `worktrees`, `agents` | Everything as it is now; replaces all the client knew |
| `agent` | `seq`, `agent` | An agent appeared or changed; replace the one with that `id` |
| `agentRemoved` | `seq`, `id` | Its terminal was removed |
| `worktrees` | `seq`, `worktrees` | The worktree list or a worktree's summary changed |
| `heartbeat` | `seq` | Sent every 15 s; `seq` is the last change sent on this connection |

Rules:

- **The first message is a `snapshot`**, unless the connection resumes.
- **`seq` counts up by one per change within an `epoch`.** An epoch is
  one run of the daemon. Changes arrive in order with no gaps, and
  heartbeats repeat the last `seq` rather than taking a new one.
- **Resuming.** Reconnect with the `epoch` and the last `seq` the client
  applied. If the daemon still holds every change since then (the last
  1,024), it sends those, and then live changes. Otherwise, and always
  for another epoch, it sends a fresh `snapshot`.
- **A slow client** that falls more than 256 changes behind is sent a
  fresh `snapshot` and carries on from there.
- **A rebuilt view.** When herdr-core restarts or the daemon falls behind
  it, the daemon lists everything again and sends every client a
  `snapshot`.
- **Messages from the client** are ignored on this stream for now, apart
  from closing it.

## Errors

Every error reply has the same shape, with an HTTP status to match:

```json
{ "error": { "kind": "unauthorized", "message": "Send the development token as …" } }
```

Clients act on `kind`, which is stable. `message` is for people and may
change. Kinds so far:

| Kind | Status | When |
|---|---|---|
| `unauthorized` | 401 | Missing or wrong token |
| `not_found` | 404 | No such endpoint |
| `bad_request` | 400 | A malformed request |
| `herdr_core_unavailable` | 503 | herdr-core is not running |
| `internal` | 500 | Anything else |
| `shell_input_off` | 403 | (with input, later) typing into a shell while that is turned off |

More kinds may be added. Treat an unknown kind as `internal`.

## Running it

```sh
cargo build --release
./target/release/tempest-companion --token dev       # 127.0.0.1:7419, the hc session Tempest uses
curl -s localhost:7419/v1/hello
curl -s -H 'Authorization: Bearer dev' localhost:7419/v1/agents
websocat --header='Authorization: Bearer dev' ws://127.0.0.1:7419/v1/events   # the event stream, one JSON per line
```

websocat's `-H` takes several values and would read the address as a
second header, so give the header as `--header=…`. Piped into another
program, keep its input open (`sleep 600 | websocat …`): at the end of its
input it closes the connection.

`--port`, `--session` (the hc session, normally worked out as Tempest
does) and `--print-schema` are the other options. It follows the same
data directory and hc session as the build it comes from
(`TEMPEST_CONFIG_DIR`, `TEMPEST_HC_SESSION`). It never starts herdr-core
itself.

## Not yet

These come in later sessions of the mobile plan, as growth:

- `read`, `send`, `keys`, `interrupt`, marking seen;
- `launch` and `worktree create`;
- the terminal stream;
- pairing and TLS;
- plain terminals in the lists;
- the daemon's own connection state on the event stream.

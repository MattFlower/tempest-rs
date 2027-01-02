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
   - The API speaks of worktrees, agents, terminals and their status.
   - The status is worked out on the Mac (`tempest-companion/src/model.rs`,
     using `tempest-core::attention::Activity::from_report`, the rule the
     sidebar's dots use). No phone ever reads a herdr-core label.
   - Live terminals ("Live terminals" below) are the one place raw
     bytes cross: VT output to the phone, typed bytes from it.

## Security: TLS, pairing and sessions

Designed in session 4 of the mobile plan, before the code. This is what
lets the daemon leave loopback, so every choice here puts refusing ahead
of convenience. The building blocks are rustls and ring on the Mac, and
CryptoKit, the Secure Enclave and `URLSession` on the phone. No
cryptography is invented here: TLS 1.3, ECDSA P-256 with SHA-256, SHA-256
and the system's random numbers.

### Encodings

| Thing | Form |
|---|---|
| Certificate fingerprint | SHA-256 of the certificate's DER, 64 lowercase hex characters |
| Phone's public key | The P-256 point, uncompressed (X9.63: `04‖X‖Y`, 65 bytes), in standard base64 with padding. CryptoKit's `x963Representation` |
| Signature | ECDSA P-256 over SHA-256 of the message, ASN.1 DER (X9.62), in standard base64. CryptoKit's `derRepresentation`; `SecKeyCreateSignature` with `ecdsaSignatureMessageX962SHA256` |
| Pairing code | 16 random bytes as 32 lowercase hex characters (128 bits) |
| Phone id | The first 16 bytes of SHA-256 of the public key's 65 bytes, as 32 lowercase hex characters. Both sides can work it out |
| Challenge | 32 random bytes in standard base64 |
| Session token | An opaque string of URL-safe characters |
| Signed messages | UTF-8 text, lines joined by one `\n`, no final newline, built from the strings exactly as they travel |

### TLS

- **Only TLS, only 1.3, only HTTP/1.1.** There is no plain-HTTP port, on
  loopback or anywhere else.
- **A self-signed certificate made on first run**: ECDSA P-256, with the
  fixed name `tempest-companion` and nothing about the Mac or its user in
  it. It is never renewed, because renewing it would unpair every phone.
  Deleting `tls-key.der` and `tls-cert.der` makes a new one, and every
  phone must then pair again.
- **The phone pins the certificate.** It accepts a connection only if
  the SHA-256 of the server's leaf certificate equals the fingerprint it
  took from the QR code. It does not evaluate the chain, the name or the
  dates (a system trust evaluation would refuse the certificate, and must
  not be what decides).
- **Where the private key is kept: a `0600` file**,
  `<data dir>/companion/tls-key.der` (PKCS#8), in the `0700` companion
  folder, kept out of Time Machine. Not the login Keychain. Tried on
  macOS 27.2.1 (2026-12-03):
  - A launchd agent in the user's session *can* read a login-Keychain
    item with no prompt, as long as it is the very binary that made it.
  - The item's access list names the binary by its code signature. An ad
    hoc signed build has no stable identity, so a rebuilt daemon was
    refused (`errSecAuthFailed`, −25293, with prompting turned off; with
    it on, macOS would have put a password dialog in front of the user
    from a background program).
  - A Developer ID build keeps its identity across updates and would
    probably be allowed, but that could not be tried here, and the way
    it fails is the worst one: the daemon either prompts from the
    background or loses its key, and losing the key silently unpairs
    every phone.
  - The Keychain would add little. Its access list keeps *other
    programs of the same user* from the key, and such a program can
    already drive herdr-core directly, which is more than the key gives
    (see the threat model).
  - The daemon refuses to start if the key file is readable or writable
    by anyone but its owner.

### What is kept where

Everything is in `<data dir>/companion/` (mode `0700`); every file is
`0600`. The app and the daemon have no channel to each other
(`docs/companion-exception.md`), so they meet only in these files. Each
file has one writer, except `phones.json`, whose two writers take a lock.

| File | Written by | Holds |
|---|---|---|
| `tls-key.der`, `tls-cert.der` | daemon | The TLS private key (PKCS#8) and certificate |
| `settings.json` | app | `port`, `localNetwork`, `tailscale`, `shellInput`. Missing or unreadable means loopback only, on the channel's port, and no typing into shells |
| `pairing.json` | app makes it; the daemon deletes it | The open pairing code: its `id`, the SHA-256 of the code, `createdAt`, `expiresAt`. Never the code itself |
| `pairing-decision.json` | app; the daemon deletes it | Allow or deny for one waiting phone, by code id and phone id |
| `phones.json` | daemon adds, app removes, both holding `flock` on `phones.lock` | Paired phones: `id`, `name`, `publicKey`, `pairedAt` |
| `notifications.json` | daemon | What phones chose about notifications: on or off, which kinds, quiet hours |
| `notify-key.json` | daemon | The key notifications are sealed with, and which phones were given it |
| `notices.json` | daemon | Which waits were already announced, by agent and turn; the notifications that stand, by id; and when the last 200 were decided, written and withdrawn. No text |
| `register-again` | app | Empty. There only while Tempest registers the daemon again after an update ("As Tempest runs it") |
| `state.json` | daemon | pid, version, port, what it listens on and what it could not, the fingerprint, the pairing in progress (wrong codes so far, who waits for approval), when each phone was last seen |
| `companion.log` | daemon | |

Only in the daemon's memory, and gone when it restarts: outstanding
challenges and sessions. Only in the app's memory: the pairing code
itself, while its QR code is on screen. Only on the phone: its private
key, which never leaves the Secure Enclave.

### Pairing, step by step

1. **Settings → Phone → Pair a phone.** The app makes a 128-bit random
   code, writes its hash to `pairing.json` with an expiry five minutes on,
   and shows a QR code holding this JSON (`PairingCode` in the schema):

   ```json
   { "tempest": 1, "name": "Studio Mac", "addresses": ["192.168.1.20", "100.101.102.103"],
     "port": 7419, "fingerprint": "9f2c…", "code": "3b1e…" }
   ```

   It is JSON, not a link, so that only Tempest's own scanner acts on
   it: a `tempest://` link could be claimed by another app on the phone,
   which would then hold the code.
2. **The phone scans it**, makes a P-256 key in its Secure Enclave, and
   connects to the first address that answers, pinning `fingerprint`.
3. **`POST /v1/pair`** with `PairRequest`:

   ```json
   { "code": "3b1e…", "publicKey": "BK3t…", "name": "Sam's iPhone", "signature": "MEUC…" }
   ```

   `signature` is the phone's key over

   ```
   tempest-companion pair v1
   <fingerprint>
   <code>
   <publicKey>
   ```

   It proves the phone holds the key it is registering, and that it
   means this Mac.
4. **The daemon checks, in this order:** a code is open and not expired;
   the code matches (in constant time, against the stored hash); the key
   is a valid P-256 point and the signature verifies. A wrong code or a
   bad signature counts against the code. No open code and a wrong code
   get the same answer, `pairing_closed`: a stranger must not learn from
   the reply that a code is open just now, which would tell them when
   guessing can cancel it. The phone does the same thing for both anyway
   (ask for a new QR code), so nothing is lost by not telling them apart.
5. **The Mac asks its user.** The request waits. Settings → Phone shows
   the phone's name, where it connects from, and six **check digits**
   worked out from its public key. The phone shows the same digits. The
   user presses Allow only if they match. The digits are

   ```
   SHA-256("tempest-companion check v1\n" + publicKey)   →  first 4 bytes, big-endian, mod 1 000 000, six digits
   ```

6. **Allow** adds the phone to `phones.json` and answers `PairReply`
   (`{ "phoneId": "…", "pairedAt": … }`). **Deny**, or no answer in two
   minutes, answers `approval_denied` or `approval_timeout`. Either way
   the code is spent and `pairing.json` is deleted.

Rules:

- **One code at a time, one use, five minutes.** The daemon caps the
  lifetime itself (`createdAt` + 5 min), whatever the file says.
- **Five wrong tries cancel the code**, and Settings → Phone shows the
  count ("2 of 5 wrong codes") and where the last came from. A right
  code with a key or signature that does not hold counts too. With
  128-bit codes that leaves a guesser a chance of 5 in 2¹²⁸ per code a
  person chooses to show.
- **While a phone waits for approval, the code is taken.** The same key
  asking again joins the wait (a retry after a dropped connection).
  Any other key is refused with `pairing_closed`, and the Allow prompt
  then says that a second device has the code.
- **A code does not outlive the daemon.** Wrong tries are counted in
  memory, so a daemon that starts deletes any `pairing.json` it finds.
- **A phone that pairs again with the same key** replaces its own entry.
- **The phone should allow 130 seconds** for this one request.
- **The notification key is not part of pairing.** A phone fetches it
  afterwards, in a session ("Notifications" below), so phones paired
  before there was one need not pair again.

### Sessions: proving the key on every connection

`URLSession` shares and reopens TLS connections as it sees fit, and gives
an app no handle on the connection (nor an exported key to bind to). So
the proof is bound to a short-lived nonce, not to the TLS connection:

1. **`POST /v1/auth/challenge`** (no body) → `{ "challenge": "…", "expiresIn": 60 }`.
   32 random bytes, good for 60 seconds and for one use.
2. The phone signs

   ```
   tempest-companion auth v1
   <fingerprint>
   <phoneId>
   <challenge>
   ```

3. **`POST /v1/auth/session`** with `{ "phoneId", "challenge", "signature" }`
   → `{ "token": "…", "expiresIn": 900 }`. The challenge is spent whether
   or not the signature was good.
4. **Every other request**, the WebSockets included, carries
   `Authorization: Bearer <token>`.

Rules:

- **A signature can never be replayed**: its challenge is the daemon's,
  random, and deleted on first use. The first line of the message keeps
  a pairing signature from being used as a session signature, or the
  other way round. The fingerprint keeps it from meaning another Mac.
- **A session lasts 15 minutes** and is not extended. The phone signs a
  new challenge for the next one. A WebSocket opened under a session is
  closed (code 4401) when the session ends, and the phone resumes the
  event stream under a new one.
- **Sessions live in memory only.** Restarting the daemon ends them all.
- **Removing a phone** in Settings deletes it from `phones.json`. The
  daemon notices within half a second, and at once on that phone's next
  request: its sessions are dropped, its WebSockets are closed, and
  `auth/session` then answers `not_paired`.
- **Loopback gets nothing extra.** A program on the Mac itself is asked
  for a session like any phone.
- **Without a session, only these answer:** `hello`, `pair`,
  `auth/challenge` and `auth/session`. Anything else, unknown paths
  included, is `401 unauthorized` before it is even routed.

### Where it listens

- **`127.0.0.1` always**, for the app's own `hello`.
- **Local network**, when chosen: each IPv4 address on a private range
  (`10/8`, `172.16/12`, `192.168/16`, `169.254/16`) of an Ethernet or
  Wi-Fi interface (`en0`, `en1`, …) that is up. Not tunnels, and not the
  bridges macOS makes for virtual machines and Internet Sharing.
  - **This is a kind of interface, not a particular network.** Chosen
    once, it applies to every network the Mac joins afterwards: a café's,
    a hotel's, a conference's. Settings → Phone says so in those words,
    and recommends Tailscale instead for a Mac that travels.
  - Limiting it to named networks is possible later. It needs the Wi-Fi
    network's name, which macOS gives only to an app with Location
    permission, so it is not built now.
- **Tailscale**, when chosen: each address in `100.64.0.0/10` on a
  `utun` interface. Another tunnel that hands out addresses in that
  range (some VPNs do) is taken for Tailscale; Settings says so.
- **Nothing else, ever.** It binds each address by itself and never
  `0.0.0.0`, so an address that is not chosen has no listener on it.
  That is about addresses, not wires: macOS accepts a packet for one of
  its addresses whichever interface it arrives on, so a virtual machine
  on this Mac, or a VPN peer that can route to the Mac's Wi-Fi address,
  can reach the listener bound there. They are strangers like any other.
  A public address is never bound, nor is IPv6, whatever is chosen. It
  looks again every few seconds and follows addresses that come and go.
  Turning a network off closes its listeners and every connection that
  came in through them.
- **Nothing but loopback is chosen at first.** The port is the
  channel's, and can be changed in Settings.
- **Limits before authentication:** 64 connections at once, 10 seconds
  to finish the TLS handshake and to send request headers, 16 KiB of
  request body, 256 outstanding challenges.
- **Bonjour.** While it listens on the local network it registers
  `_tempest._tcp` on those interfaces, through macOS's own DNS-SD
  (`DNSServiceRegister`, so mDNSResponder does the answering and the
  daemon opens no socket for it). The service's name is left to macOS,
  which uses the computer's name. Its TXT record holds `v=1` and nothing
  else. In particular it holds nothing stable such as the fingerprint:
  broadcast on every network the Mac joins, that would let the Mac be
  followed from one to the next. A phone learns which of its Macs it
  found by connecting: the pinned certificate matches or it does not. It
  is not advertised on Tailscale, which carries no multicast. What
  Bonjour says is a hint for finding an address; the pin still decides
  whom the phone talks to.
- **`hello` keeps the exact version from strangers.** Asked without a
  session from another machine, `version` is an empty string;
  `apiVersions` and `features` are as usual. With a session, or from
  this Mac itself (Tempest's own check after an update reads it over
  loopback), it is the real version. That is the one thing loopback is
  given that others are not, and it is no access.

### Threat model

What a phone can do once in is the companion API and nothing more
(`docs/companion-exception.md`).

| Threat | What happens |
|---|---|
| **An untrusted network the Mac joins later** (a café, a hotel, a conference), with "Local network" on | The daemon listens there too and announces `_tempest._tcp` under the computer's name, so everyone there can see that this Mac runs Tempest and can connect to it. They get what "someone on the same Wi-Fi" gets below, and no more: no session, no pairing, no version number, and no stable id to follow the Mac by beyond the computer name macOS already announces. The exposure is the daemon's own code before authentication (TLS, the HTTP parser, the four open endpoints), on a hostile network. Settings says plainly that the switch covers every network; Tailscale avoids it altogether |
| **Someone on the same Wi-Fi** | They can connect, and get `hello` and refusals. They cannot read or change a phone's traffic (TLS 1.3 to a pinned certificate), cannot open a session (no paired key), and cannot pair (no code; five tries at a 128-bit one). They can use up the 64 connections or cancel a code by guessing at it, which stops a phone connecting or pairing until they stop. That is all, and Settings shows the wrong codes |
| **A stolen QR code or screenshot** | Useless after five minutes or after one use. Used in time, the thief's phone still has to be allowed on the Mac, where the real owner's phone shows other check digits, or an error because the code was taken. A stolen code never lets anyone impersonate the Mac or read another phone's traffic. An old QR code holds only addresses and the fingerprint, which anyone on the network can learn anyway |
| **A stolen phone** | The key cannot be copied off it (Secure Enclave), and the app can require Face ID to use it. Remove the phone in Settings → Phone: its sessions and sockets end within half a second and it can never open another. Until then the thief can do what the app can, for an unlocked phone |
| **Replay** | A recorded request is inside TLS, so there is nothing to record. Beyond that, each signature covers a challenge that works once, for 60 seconds, for one named phone and one named Mac; pairing signatures cover a code that works once |
| **A removed phone** | Its key is gone from `phones.json`. Open sessions and sockets are cut, and new sessions are refused with `not_paired` |
| **Someone guessing codes** | 128 bits; five wrong tries cancel the code; a new one needs a person at the Mac. Shown in Settings |
| **A malicious process on the Mac, as another user** | The companion folder is `0700`, so it cannot read the TLS key or add itself to `phones.json`. Over loopback it is a stranger like any other |
| **A malicious process on the Mac, as the same user** | Not defended against, and not made worse. Such a process can already run anything as the user and drive herdr-core directly (`machine.exec`), which is more than the companion API offers. It could also read the TLS key or add a phone. The daemon gives it nothing it lacked: loopback has no bypass, and no fixed token exists |
| **Someone who gets the TLS key file** (a backup, a disk image) | They could pose as the Mac to its phones, on a network they control, and so ride a phone's session. They still could not pair or open a session of their own. The file is `0600`, in a `0700` folder, and kept out of Time Machine. If it may have leaked, delete it and pair again |
| **A router port opened to the internet** | The daemon never asks for one and never binds a public address. If someone forwards a port by hand, a stranger gets what "someone on the same Wi-Fi" gets. Settings says not to; use Tailscale |

Left out on purpose: binding the session to the TLS connection itself
(the phone's `URLSession` cannot), and hiding that a Mac runs Tempest
from the network it is on (`hello` answers anyone, though without the
version, and Bonjour says so when the local network is chosen).

## Endpoints

All replies are JSON. Times are milliseconds since 1970.

| Request | Session | Reply | Schema |
|---|---|---|---|
| `GET /v1/hello` | no | The daemon and what it can do | `Hello` |
| `POST /v1/pair` | no (a pairing code) | Takes `PairRequest`; the phone's id once the Mac's user allows it | `PairReply` |
| `POST /v1/auth/challenge` | no | A nonce to sign | `ChallengeReply` |
| `POST /v1/auth/session` | no (a signature) | Takes `SessionRequest`; a session token | `SessionReply` |
| `GET /v1/worktrees` | yes | `{ "worktrees": [Worktree] }` | `WorktreeList` |
| `POST /v1/worktrees` | yes | Takes `CreateWorktreeRequest`; makes a worktree, with an agent in it if asked (feature `create-worktree`) | `StartReply` |
| `GET /v1/agents` | yes | `{ "agents": [Agent] }` | `AgentList` |
| `POST /v1/agents` | yes | Takes `LaunchRequest`; starts an agent in a worktree (feature `launch`) | `StartReply` |
| `GET /v1/launch-options` | yes | The repositories and agents there are to start with (`launch`) | `LaunchOptions` |
| `GET /v1/terminals` | yes | `{ "terminals": [Terminal] }` (feature `terminals`) | `TerminalList` |
| `GET /v1/events` | yes | WebSocket of `Event` messages | `Event` |
| `GET /v1/terminals/{id}/stream` | yes | WebSocket of one live terminal, an agent's or a shell's (feature `terminal-stream`; typing into it, `terminal-input`) | `StreamMessage` |
| `GET /v1/agents/{id}/screen` | yes | An agent's screen (feature `read`) | `AgentScreen` |
| `GET /v1/agents/{id}/history` | yes | Its screen and what is above it (`read`) | `AgentHistory` |
| `POST /v1/agents/{id}/send` | yes | Takes `SendRequest`; a message to it (feature `input`) | `InputReply` |
| `POST /v1/agents/{id}/keys` | yes | Takes `KeyRequest`; one key (`input`) | `InputReply` |
| `POST /v1/agents/{id}/interrupt` | yes | Takes `InterruptRequest`; stops it (`input`) | `InputReply` |
| `POST /v1/agents/{id}/seen` | yes | Takes `SeenRequest`; a turn was looked at (feature `seen`) | `SeenReply` |
| `GET /v1/notifications` | yes | The notification settings, and whether they can work here (feature `notifications`) | `Notifications` |
| `POST /v1/notifications` | yes | Takes `NotificationsRequest`; changes them (`notifications`) | `Notifications` |
| `GET /v1/notifications/key` | yes | The key that opens them (`notifications`) | `NotificationKey` |
| `GET /v1/notifications/log` | yes | When each was decided, written and withdrawn (`notifications`) | `NotificationLog` |

Request bodies are JSON (`Content-Type: application/json`), at most
16 KiB. The daemon ignores request fields it does not know.

`hello`:

```json
{ "name": "tempest-companion", "version": "0.29.0",
  "apiVersions": ["v1"],
  "features": ["worktrees", "agents", "events", "pairing", "terminals",
               "read", "input", "seen", "terminal-stream", "terminal-input",
               "launch", "create-worktree", "notifications"],
  "shellInput": false }
```

`shellInput` (from 0.53) is whether the Mac's user has turned on "Allow
typing into shells" ("Typing" under "Live terminals"). It is there only
for a caller with a session; a phone that does not find it treats it as
false. It is read when `hello` is asked, so ask again when the app comes
to the front.

An **agent** is a coding-agent terminal of Tempest's (Claude, Codex, Pi,
Antigravity). Its fields:

- `id`: the agent id that `tempest agent list` shows.
- `kind` and `label`. The label is the tab's title as Tempest last saved
  it, else the one given at launch, else the kind's name.
- `status`, and `needs` (what a `needsInput` agent waits on, such as
  `permission`).
- `statusSince`.
- `reportsStatus` (from 0.37): whether it has reported a status since it
  started. Once true it stays true while the daemon runs, after the agent
  exits too. The sidebar draws no dot for one that has not. A daemon that
  starts after an agent has ended knows only what herdr-core kept of it,
  so for an ended agent that reported only through herdr-core and never
  finished a turn it may be false.
- `exitCode` (from 0.37): how its program ended, once `exited`, if known.
- `worktreePath`, plus `worktreeId` and `worktreeName` when Tempest knows
  the worktree.
- `host`: the SSH host it runs on, or null on this Mac.
- `parentId` and `createdAt`.
- `placement` (from 0.37): whether a tab shows it (below).
- `turn` (from 0.45): how many turns it has finished.
- `requestId`: the `requestId` a phone started it with ("Starting work"),
  or null.

See `fixtures/agents.json` for a full example.

A **terminal** (from 0.37, feature `terminals`) is any other terminal of
Tempest's in herdr-core: a shell, or a kind the daemon does not know as an
agent. It has the agent's fields where they apply (`id`, `label`,
`status`, `reportsStatus`, `statusSince`, `exitCode`, the worktree fields,
`host`, `createdAt`, `placement`) and a `kind` string: `shell`, or another
word to show as a terminal. Its `label` falls back to `Shell`. A shell
that reports nothing is `idle` with `reportsStatus` false. The Run pane's
terminals are not in herdr-core and are not listed. An id names an agent
or a terminal, never both at once: where herdr-core holds two terminals
with one id, the running one wins, then the newer, whichever kinds they
are. See `fixtures/terminals.json`.

**Statuses:**

| Status | Meaning | The sidebar's dot |
|---|---|---|
| `working` | Running a turn | green |
| `needsInput` | Waiting for the person: a permission prompt or a question | red |
| `finishedUnseen` | Finished a turn nobody has looked at (its turn count is past `tempest.seen`) | blue |
| `idle` | Waiting for a prompt, nothing unseen; also one that has reported nothing yet (`reportsStatus` false) | grey, none if `reportsStatus` is false |
| `exited` | Its program ended; listed until the terminal is removed | none |
| *(client only)* `unknown` | Any value the client does not know | grey |

The desktop's Attention list (⌘⇧A) is every agent that is not `idle`
(nor `exited`): those `needsInput`, then those `finishedUnseen`, then
those `working`, each oldest `statusSince` first. Its "waiting" part, the
one to put under "Needs you", is the first two.

**Placement** says whether Tempest's window has a tab for an agent or
terminal, as its Session Manager says:

| `placement` | Meaning | Session Manager |
|---|---|---|
| `inTab` | A tab shows it | "In a tab" |
| `noTab` | Running in the background: in a worktree or host folder Tempest has, but no tab shows it. Tempest gives it a tab when that worktree is next opened | "No tab open" |
| `orphaned` | Nothing in Tempest can show it: its worktree is not one Tempest has, or it has ended on this Mac (a saved tab gets a new terminal when Tempest opens) | "Orphaned" ("In a tab" while a tab still shows it ended) |
| null | The daemon could not read Tempest's saved tabs | |
| *(client only)* unknown | Treat as `noTab` | |

The daemon reads it from the tabs the app saves, `session-state.json` in
the data folder (main and detached windows alike), looking every quarter
second. The app saves within half a second of a change, so a tab it opens
reaches the phone within a second. An agent started from outside the
window is `noTab` from its first event until the app has given it a tab
and saved, which is under a second while Tempest is open. While Tempest
is closed the file holds the tabs it had when it quit, which it shows
again when it opens, so `inTab` then means a tab will show it, and an
agent started meanwhile (`tempest agent launch`, Scheduled Work) stays
`noTab`. The daemon only reads this file; it never writes or moves it.
It counts only the tabs Tempest would restore from it, as Tempest reads
it: none of a local worktree whose folder is gone, nor any from a file a
later Tempest wrote (placement is then null). A terminal on an SSH host
is `inTab` only for a tab of its own host folder, never for a local tab
that happens to hold the same id, as in the app.

A **worktree** carries two summaries:

- `status`, one status for all its agents: the first of `needsInput`,
  `working`, `finishedUnseen`, `idle`, `exited` that any of them has;
  null with no agents. This is what it has meant since 0.33.
- `dot` (from 0.37), the dot the sidebar shows beside it
  (`Activity::summary`): over its *running* agents and terminals *that
  report a status now*, the first of `needsInput`, `working`,
  `finishedUnseen`, `idle` that any of them has. It is null when none
  counts, and never `exited`. Shells that report count; agents that
  have ended or not yet reported do not. Use it to draw what the sidebar
  draws: a red, green or blue dot for the first three, and for `idle`
  the same as for null, since the sidebar shows an idle worktree just as
  one with nothing reporting (an empty dot). `idle` still tells the
  phone that something there is running and waiting for a prompt.

In both, it is `working` while anything still is, and `finishedUnseen`
only once nothing is, with one exception: only Claude and Codex report
`needsInput`. Anything else may be stopped at a prompt while `working`
(Antigravity, Pi, and in `dot` a shell or other terminal), so its
`working` comes after `finishedUnseen`.
`hidden` says whether the user hid it from the sidebar.
`title` (from 0.45) is what the sidebar calls it when the user or an agent
has given it a title; show it in place of `name`. Null when it has none.

**SSH host folders** are worktrees too (from 0.37): `host` names the
machine and `id` is the folder's path (`ssh://host/path`). Their
`repoId` and `repoName` put each where the sidebar lists it:

| The folder is | `repoId` | `repoName` | In the sidebar |
|---|---|---|---|
| A working copy of a repository there that is the same project as one of this Mac's | That repository's here | Its name | With that repository's own worktrees |
| A working copy of any other repository there | `ssh://host/repo-path` | The repository's name | Under that repository, in its machine's section |
| A plain folder | `ssh://host` | The machine's name | Straight under its machine |

So a phone that groups by repository and puts groups with a `host` under
that machine shows the sidebar's tree. Agents and terminals there carry
the folder's path as `worktreePath` and `worktreeId`.
The folders come from `hosts.json` in the data folder.

The lists are answered from the daemon's own up-to-date view, not by
asking herdr-core for each request. While herdr-core is not running,
they answer `503` with `herdr_core_unavailable`.

## Reading and answering an agent

Designed in session 7 of the mobile plan, before the code (from 0.45;
features `read`, `input` and `seen`). What was tried on real agents to
get here is marked "tried".

### Reading

| Request | Gives |
|---|---|
| `GET /v1/agents/{id}/screen[?since=VERSION]` | `AgentScreen`: what is on its screen now, as text |
| `GET /v1/agents/{id}/history[?lines=N]` | `AgentHistory`: the screen and up to N lines (300 unless said, at most 1,000) above it |

- **Text, and its colours beside it** ("Colours" below). At most 64 KiB
  of screen and 256 KiB of history; what is over is cut from the top, and
  `truncated` says so.
- **The phone polls `screen`** about once a second while it has the agent
  open, and at once after its own input or an `agent` event for it.
  `since` is the `version` of the last answer: if nothing has changed the
  answer is `unchanged` with no text and no colours, a few hundred bytes.
  There is no "screen changed" event, because:
  - herdr-core announces no output, so to send one the daemon would have
    to hold the terminal's byte stream open. That is session 8's.
  - A working agent's screen changes several times a second (a spinner, a
    blinking dot), so an event for each would be a stream of screens by
    another name, sent to every phone whether it looks or not.
  - What cannot wait a second, an agent stopping at a prompt, is already
    an event.
- **`history` is asked for, never polled.** Some agents draw on a full
  screen of their own (Claude with `"tui": "fullscreen"`), which keeps no
  history: herdr-core reads one by scrolling the program while it waits
  for a prompt, which takes a few seconds (tried: 2.5 s) and is seen on
  the Mac if its tab is in front. It is how `tempest agent read` works
  too. While such an agent works or asks, the answer is its screen alone
  and `complete` is false.
- An agent that has ended can be read until its terminal is removed.
  Terminals that are not agents cannot be read this way (`not_an_agent`);
  watch them on the stream ("Live terminals").
- `inputRefused` says beforehand whether input would be refused, with the
  error kind it would get (`shell_input_off`, `agent_not_running`); null
  when it would be taken.

### Colours

From 0.63, `AgentScreen` and `AgentHistory` have `colors` beside `text`.
Every answer has them when they are known. There is no setting, no feature
in `hello` and nothing to ask for. `text` is what it always was, so an app
that does not know the field loses nothing.

```json
"text": "⏺ Done\nplain\n日本 📁 x",
"colors": {
  "styles": [
    { "foreground": { "palette": 2 } },
    { "foreground": { "rgb": "#d77757" }, "bold": true }
  ],
  "lines": [ [[0, 1, 1]], [], [[0, 2, 0], [3, 2, 1]] ],
  "truncated": false
}
```

- **`lines`** has one list for each line of `text`, parted at `\n`: always
  as many as there are lines, and an empty one for a plain line.
- **A run is `[start, length, style]`.** `start` and `length` count UTF-16
  code units of that line, as `NSString`, Java and JavaScript do: `日` is
  one, `📁` two. A run never parts a character. Runs go from left to right
  and do not overlap; what none covers is plain.
- **`style`** is a place in `styles`. The order there means nothing.
- **A style** has `foreground` and `background`, and `bold`, `dim`,
  `italic`, `underline`, `strikethrough` and `inverse`. What is absent is
  the terminal's own colour, or false. `inverse` is for the phone to carry
  out, since it takes in the terminal's own colours.
- **A colour** is `{"palette": 0…255}` or `{"rgb": "#rrggbb"}`, as the
  program chose it. 0 to 15 are for the phone's own theme to fill in.
- **`colors.truncated`** says that the top lines have no runs only because
  theirs were left out. It is not the `truncated` beside `text`.

**When there are none.** `colors` is null, and the phone draws the text
plainly, never with the colours of another answer:

- when the answer is `unchanged`;
- when the agent has ended;
- in the `history` of a program with a screen of its own, when herdr-core
  read it by scrolling (Claude with `"tui": "fullscreen"`). Its `screen`
  has them;
- when the terminal changed between text and colours three times running,
  as one that prints without a pause does. A working agent's does not;
- when they did not come within 250 ms, or came with more than 4 MiB.

**How they are read.** herdr-core reads a terminal out as text only, and
has the colours in what it paints for a viewer. So the daemon asks for the
text and for a paint in one go, as a watcher that neither types nor sizes
the terminal ("How it watches" below), and stops watching once the paint is
in. It gives the colours only if the paint has exactly that text; if not, it
reads both again. No connection is kept for it and nothing new listens.

**What they do not touch.** `screen`, the check for a prompt and the check
for shell mode go by the text alone, so another colour never refuses a key.
`version` covers the colours, so a phone that polls hears of them.

**Limits.** The colours are at most 64 KiB of JSON for a screen and 256 KiB
for a history. What is over is left out from the top, whole lines at a
time. When `text` itself is cut, the two are cut at the same line.

**Not carried:** blinking and hidden text, the kind and colour of an
underline, and a background that goes on past the end of a line's text.

What a poll costs, on loopback, for a page like Claude's on 120 by 40.
Measured by `tests/coloring.rs` (`cargo test --release -p tempest-companion
--test coloring -- --ignored --nocapture`), 300 polls each, herdr-core
0.1.22, three runs (one of the terminal that never stops):

| | Before | With colours |
|---|---|---|
| `screen`, idle, median | 0.96–1.39 ms | 1.58–1.66 ms |
| `screen`, drawing about 12 times a second, median | 1.32–1.41 ms | 1.59–1.70 ms |
| `history?lines=300` of those two, median | 0.92–1.33 ms | 1.47–1.64 ms |
| 95th, all of the above | 1.27–1.84 ms | 1.66–2.16 ms |
| `screen`, printing without a pause, median (nearly all without colours) | 1.30 ms | 1.68 ms |
| Size of a `screen` answer | 1.5 KB | 2.2 KB |
| Size of an `unchanged` one | 310 bytes | 324 bytes |

### Answering

| Request | Body | Does |
|---|---|---|
| `POST /v1/agents/{id}/send` | `SendRequest`: `requestId`, `epoch`, `text` | Types a message and presses Enter |
| `POST /v1/agents/{id}/keys` | `KeyRequest`: `requestId`, `epoch`, `screen`, `key` | Presses one named key |
| `POST /v1/agents/{id}/interrupt` | `InterruptRequest`: `requestId`, `epoch` | Presses Esc until it stops working |
| `POST /v1/agents/{id}/seen` | `SeenRequest`: `turn` | Marks that turn, and those before it, as looked at |

**A message comes from the user.** It goes through
`tempest_control::Control::send` with no sender, so the agent gets exactly
the text, as if it had been typed on the Mac: no `[Tempest message from …]`
header, and no changing whom its `reply_to_agent` answers. (There is no
separate "reply": answering an agent is sending to it.) Control characters
and escape sequences are taken out. herdr-core's rules hold:

- It waits for text being typed on the Mac to be sent or cleared, up to a
  minute, so the phone should allow 100 seconds and say it is waiting.
- It refuses an agent at a prompt, with `agent_needs_input`. The daemon
  also refuses when the screen looks like a prompt that the agent does
  not report (Codex asking whether to trust a folder, anything
  Antigravity asks), since a message's Enter would pick the option that
  happens to be highlighted.

**Keys**: `enter`, `esc`, `tab`, `shiftTab`, `up`, `down`, `left`, `right`,
`space`, `backspace`, `pageUp`, `pageDown`, `ctrlC`, `0` to `9`, `y` and
`n`. That answers every prompt of Claude's and Codex's that does not ask
for words. One key a request, because each is checked against what the
user saw. Never bytes.

**Interrupt** needs no `screen`: Esc can refuse a prompt but never accept
one. Every agent kind stops on Esc. Claude in vim mode needs two (tried),
so if the agent still says it is working after 1.5 s it is pressed once
more. One that already says it is idle is not pressed at all. `stopped`
says what came of it: null if the agent does not report its status.
Claude stopped before it has said anything puts the message back in its
input box (tried), where the next message is added to it: the phone should
read the screen after an interrupt.

**Seen** takes the `turn` from the `AgentScreen` (or `Agent`) the user
looked at. The daemon reads the turn before the screen, so a turn that
ends in between is newer than `turn` and stays unseen. It never goes
back. It sets the same label the desktop does, and the desktop's dot
clears when the label changes.

### Never a shell

Input reaches only a running agent, unless the Mac's user has turned on
"Allow typing into shells" in Settings → Phone (below, and "Typing" under
"Live terminals"). Every input request looks at herdr-core afresh, just
before typing; nothing comes from the lists. While that switch is off, it
is refused with `shell_input_off` unless all of these hold:

1. **The terminal is one of Tempest's agent terminals** (by its labels),
   the only running one with that id. A shell is refused whatever runs in
   it, a `claude` typed into a shell tab included.
2. **The agent is what runs in it now.** An agent that has ended has no
   terminal to type into (`agent_not_running`), because Tempest starts it
   with `exec`. But a terminal can outlive its agent: one kept with
   `hc keep` becomes a shell when it is lost, and a wrapper script set as
   the agent's path may end in one. So the program in the terminal's
   foreground must be the one the terminal started (the same process),
   and must be the agent by name: its own program's, or the one Tempest's
   launch line named. Anything else is refused, not only known shells,
   and so is the login shell while it is still starting the agent.
3. **The agent is not itself taking a shell command.** Claude, Codex, Pi
   and Antigravity all run a line that starts with `!` in the user's
   shell, with no permission prompt (tried, with Claude). So a message with any
   line that starts with `!` (after anything invisible) is refused, and so is every message and key while the
   prompt on screen is in that mode (a `!` somebody left there would turn
   an ordinary message into a command: tried). Esc, Ctrl-C, Backspace and
   interrupt, which can only leave the mode, still go through. (Claude in
   vim mode may need a Backspace typed on the Mac.)

While a message waits for text being typed on the Mac, the daemon looks
again ten times a second, and withdraws it if 2 or 3 stops holding or
the phone is removed. The answer is then `delivery_unknown`, and says that
the message may or may not have been typed: herdr-core can have typed it just
before it was withdrawn, on the Mac or on an SSH host, and may not say so.

herdr-core only acts on that from 0.1.20: an older one types the message
all the same. So with an older core running, `send` to an agent on the Mac
is always refused with `herdr_core_too_old`, and nothing is typed. (Whether
there is text to wait for cannot be asked.) Keys, `interrupt` and live
streams still work. The answer's `message` has the command to run on the
Mac, `HC_SESSION=tempest hc update`: without the session, `hc update`
restarts only the core of `hc`'s own default session, and Tempest's stays
old (tried, 0.1.18 to 0.1.23).

**On an SSH host** the waiting is done by that machine's herdr-core, for a
helper that `Control::send` runs there, and hanging up here reaches neither.
So the daemon tells the helper to withdraw the message (`Withdrawal`), which
hangs up on its own core and says so. The helper also withdraws it when it has
heard nothing from the Mac for about ten seconds (not a hard limit: word that
comes late, but before it has given up, still counts): the connection may be
lost, or the daemon gone, and then nobody looks whether the agent is still one.
The helper says which herdr-core is running there, and when that is older than
0.1.20, or does not say, `send` is refused with `herdr_core_too_old` before the
message leaves the Mac. The `message` then has the command that updates it, also
to be run on the Mac: `HC_SESSION=tempest hc machine update <machine>`.

**With "Allow typing into shells" on** (from 0.53), rules 2 and 3 are not
applied: the user has said a phone may run commands, so `send`, `keys` and
`interrupt` reach an agent's terminal whatever runs in it, a `!` line
included, and `inputRefused` says so. The switch is read from
`settings.json` at each request, and while a message waits for text being
typed on the Mac, so turning it off takes effect on the next thing typed.
Rule 1 stays, because these endpoints are for agents: a terminal that is
not an agent's has no `screen` to press a key on, and is typed into on its
stream. With the switch on they answer such a terminal `not_an_agent`
instead of `shell_input_off`.

What this does not catch:

- A wrapper that reads and runs commands itself, without becoming another
  program.
- A message that waits for text being typed on the Mac, when what that
  text does, once sent, is end the agent and leave a shell (`/exit`, with
  a wrapper or `hc keep`). herdr-core lets the message go the moment the
  text is sent, and does not say it is about to. An agent started the
  usual way leaves no shell behind.
- An editor the agent has opened over itself (Claude's Ctrl-G, which no
  named key can press). What is sent goes into the editor.
- A change in the few milliseconds between looking and typing. For an agent
  on an SSH host that is as long as the connection takes, and about ten
  seconds when it is lost while a message waits there. If the host does not
  confirm that it withdrew a message, the `delivery_unknown` says that it may
  still be typed.
- What the agent does. Asked to run a command, and allowed to, it will.

### Never twice

A phone that loses its connection does not know whether its request was
carried out. So `send`, `keys` and `interrupt` carry a `requestId` the phone
makes (a UUID; 8 to 64 of `A-Z a-z 0-9 - _`), and the `epoch` from the
`AgentScreen` or the event stream.

- **One id, one outcome, for ever.** The first request with an id is
  carried out, even if its connection drops meanwhile. The same request
  again waits for that outcome if need be and gets the same answer, a
  refusal included, with `repeated` true on success. Nothing is typed
  again.
- The same id with anything else in it is `request_id_reused`.
- **The phone makes a new id for each thing the user does**, and reuses
  one only to retry when no answer came.
- Ids are kept, per phone, for at least an hour, in memory (never the
  text: only a hash of the request). So a phone gives up retrying long
  before that: after ten minutes at most.
- **A restarted daemon has forgotten them**, so the `epoch`, which names
  its run, must be the current one. Otherwise: `epoch_changed`, nothing
  typed. Told that about a first try, the phone can take the new epoch
  from `screen` and send again; about a *retry*, it must say that the
  message may have arrived and let the user look.
- `delivery_unknown` means the same: it may have been typed.

### Never the wrong prompt

The prompt can change between the user reading it and pressing Enter. So
`keys` must carry the `screen` from the `AgentScreen` the user was looking
at, and the daemon refuses with `screen_changed` if it is not that any
more. Then the phone reads the screen again, shows it, and lets the user
decide; it never retries by itself.

`screen` is a hash, opaque to the phone. It is the same screen while:

1. It is the same terminal, and **nothing has been typed from a phone
   since** it was read. So a double tap on Enter presses it once.
2. The agent is still at a prompt, or still is not; and if it is, **it is
   the same one**: the time it stopped and its turn count are the same.
   Claude's next prompt, even one that reads exactly alike, has another
   time (tried: three questions in a row, one a repeat). The time is
   herdr-core's; the hook helper's own label is renewed six seconds into
   the same prompt (tried), so it counts only when there is nothing else.
3. **The text is the same**, apart from what moves by itself. At a
   prompt, or when the agent cannot be trusted to say it is at one
   (Antigravity, Pi, one that has reported nothing, or a screen that looks
   like a prompt), that is the whole screen. Otherwise (Claude or Codex
   working or idle) it is only the input box and what is below it, so
   that output scrolling by does not refuse Shift-Tab. Colours do not
   count.

"What moves by itself", which is left out of the comparison:

- the blinking dot or bullet at the start of a line (tried: a Claude
  permission prompt redraws one twice a second, so an exact comparison
  fails every other key);
- spinner lines (`✻ Cogitating… (12s)`): all of one away from a prompt,
  and at a prompt only the digits after its dots;
- away from a prompt, digits on a line that says how to interrupt;
- a clock (`12:34`) in the last three lines, and any digits there when
  nothing looks like a prompt (a status line's percentages).

Before looking, the daemon waits for three seconds without typing on the
Mac, so that it does not look while somebody there is answering the same
prompt. Then it looks, and presses the key, all in one go.

What this does not catch:

- A difference only in what is left out: two prompts that differ in a
  leading bullet, the seconds of a spinner, or a time of day in the last
  three lines.
- A change in the moment between looking and pressing (about 20 ms), or
  that the program has not drawn yet: after its own key the daemon waits
  0.3 s for that.
- Somebody starting to type on the Mac in that same moment. herdr-core
  then holds the key until they pause, and it lands on whatever is there.
- What is not on the screen: a command too long for it, or scrolled out of
  it. The phone shows the user what the Mac would.

### Agents on SSH hosts

They work, the same way: herdr-core relays reading, keys and what runs in
the foreground, and `Control::send` delivers through a helper on the host
(`python3` and `hc` must be there, as for `tempest agent send`). Tried with a
second herdr-core reached through a stand-in for ssh, as the tests do, not
over a real network. When the machine cannot be reached, everything above
answers `host_unreachable`. A host's herdr-core too old to say what runs
in the foreground gets `shell_input_off`: it cannot be told from a shell.

### What is kept, and what is logged

Nothing of a screen, its colours, a message or a key is logged or written
down by the daemon. (`Control::send` records a message in the agent's inbox file on the
Mac, as it does for one from the command line.)

## Live terminals

Designed in session 8 of the mobile plan, before the code (from 0.53;
features `terminal-stream` and `terminal-input`). What was tried on
herdr-core 0.1.22 to get here is marked "tried".

`GET /v1/terminals/{id}/stream[?history=N]` upgrades to a WebSocket that
carries one running terminal: an agent's or a shell's, on this Mac or on
an SSH host herdr-core reaches. `{id}` is an agent's or a terminal's id
from the lists. `history` is how many lines above the screen to send first
(0 unless said, at most 1,000).

### How it watches: the attach mode

The daemon opens herdr-core's `terminal.attach` with `observe: true` and
`resize_notifications: true`, and a viewer size of 0×0. What those do
(tried, with a second viewer standing in for the desktop and a `WINCH`
trap in the shell):

- **`observe`** is "watch only: never type or resize". An observer's
  size is ignored, and so are the bytes and the resize and focus frames
  it sends. The terminal keeps its size, its program gets no `SIGWINCH`,
  and the desktop's viewer is sent nothing because an observer came or
  went. The observer first gets a repaint of the screen at the terminal's
  own size (it begins by resetting every mode and clearing the screen),
  then the same bytes every viewer gets. **This is the mode that never
  disturbs the desktop.**
- **`resize_notifications`** asks herdr-core to tell an observer the
  terminal's size: a size frame before the first repaint, and whenever
  the size changes, a size frame followed by a whole new repaint at that
  size. Without it an observer is told nothing and repainted never: it
  goes on getting bytes meant for a screen of another size. The reply
  says whether the whole path honours it. Where it does not (an SSH host
  with an older herdr-core) the daemon asks the terminal's size once a
  second and attaches again when it has changed.
- **`display`** is the viewer's own colours and cell size, which
  herdr-core uses to answer a program that asks its terminal for them
  (OSC 10 and 11, the cell size in pixels). The answer comes from the
  viewer that types, the desktop's, and an observer's `display` changes
  nothing (tried: with both attached, the program was told the desktop's
  background). The daemon sends none.
- **A viewer that is not an observer** owns the size while it is the one
  typing: herdr-core sizes the terminal to the viewer that last typed or
  resized. So a phone must never be one at a size of its own (tried: its
  first key resized the desktop's terminal). A viewer of **0×0** has no
  size: it can type, and the terminal stays as it was (tried). That is
  how the daemon types ("Typing" below).
- **Flow control.** herdr-core sends a viewer 256 KiB and then waits for
  it to say it has taken them, holding the rest for that viewer alone:
  the program and the other viewers are not slowed (tried: 3 MB of output
  reached the desktop's viewer in 0.2 s beside one that took nothing).
  The daemon takes everything at once and does its own dropping (below).

### Frames

| From | Frame | Is |
|---|---|---|
| daemon | text | One JSON `StreamMessage`, tagged by `type` |
| daemon | binary | The terminal's output, exactly as its program wrote it (VT), in order. A frame may end anywhere, part-way through a character or an escape sequence |
| phone | binary | Bytes to type, exactly as a terminal would send them. At most 16 KiB a frame |
| phone | text | Nothing yet; ignored |

| `type` | Fields | Meaning |
|---|---|---|
| `screen` | `columns`, `rows`, `reason` | The terminal is this size, and the binary frames that follow begin with a whole repaint of it: every mode reset, the screen cleared and drawn. Set the emulator to that size; anything it showed can be replaced. `reason` is `open` (the first message), `resized`, `lagged` (output was skipped, see "A slow phone") or `reattached` (the daemon lost the terminal and found it again) |
| `input` | `refused` | Whether typing would be refused now, and with which error kind (`shell_input_off`, `agent_not_running`); null when it would be taken. Sent after the first `screen`, and again when the answer is seen to change: within half a second of the switch, within about two of an agent becoming a shell, and after anything is refused. A hint only: every frame typed is checked whatever was last said |
| `refused` | `kind`, `message` | Something the phone sent was not typed, or not all of it. `kind` is an error kind from "Errors" |
| `ended` | `reason`, `exitCode` | The stream is over, and the daemon closes it (code 1000). `exited`: the program ended, with `exitCode` if known. `unavailable`: the terminal could not be reached for a minute |
| `heartbeat` | | Sent after 15 s with nothing else. The daemon also sends a WebSocket ping every 5 s, which a client library answers by itself: that is how it knows the terminal is still in front of somebody ("Notifications") |

Rules:

- **The phone draws at the terminal's size**, never its own, and scales
  or scrolls to fit. Nothing it sends can change the size.
- **The first frames are the current screen**: `screen` with reason
  `open`, then `input`, then the repaint (after `history` lines, if asked
  for).
- **How it grows.** Binary frames are output one way and typed bytes the
  other, for ever. Everything else is a text message with a `type`; a
  phone ignores a `type` or a `reason` it does not know, and the daemon
  ignores text messages and query parameters it does not know.
- **Before the upgrade** the answer is an ordinary error: `agent_not_found`,
  `agent_not_running` (the program has ended; read an agent's last screen
  with `screen`), `agent_changed`, `host_unreachable`,
  `herdr_core_unavailable`, or `too_busy` (a phone may hold 4 streams,
  all phones 16).
- **The daemon closes the stream with code 4401** when the session it was
  opened under ends: it ran out, the phone was removed, or the network it
  came in through was turned off. Open a new session and a new stream;
  it starts with the screen.
- **Loss and `restarted`.** When herdr-core ends the attachment without
  the program having exited (the program was lost and its terminal is
  kept, herdr-core itself restarts, the link to an SSH host drops), the
  daemon looks the terminal up again and attaches again, trying five
  times a second for up to a minute (tried: herdr-core refuses the attach
  as `unavailable` until its `restarted` event, about 1.5 s after a kept
  program is killed). The phone sees only heartbeats, then `screen` with
  reason `reattached` and a repaint. If another running terminal has
  taken the id meanwhile (a tab started again), that is the one it
  finds. Until that `screen` has been sent, what the phone types is
  refused (`herdr_core_unavailable`): nothing is typed into a terminal
  the phone has not been shown, and a frame is typed only into the
  terminal that was on the stream when it arrived (`agent_changed`
  otherwise).

### A slow phone

A phone on a bad network must never make herdr-core, the desktop or
another phone wait. So:

- **The daemon takes herdr-core's bytes as they come**, whatever the
  phone does, and holds at most 1 MiB for each stream that is waiting to
  be sent, besides the batch (of at most as much again) being sent.
- **Over that, it drops and resyncs.** Everything held is thrown away
  and nothing more is kept until the phone has caught up. Then the
  daemon attaches again and the phone gets `screen` with reason `lagged`
  and a repaint of the screen as it is now. At most once a second: under
  a flood of output a phone gets about one picture of the screen a
  second instead of every byte.
- **A phone that takes nothing for 30 seconds is cut off**: the
  connection is dropped, with no close frame, since none could be
  delivered.
- **Typed bytes wait their turn.** The daemon reads the next thing a
  phone typed only once it has dealt with the last, so a phone cannot
  queue more than the connection holds.

Dropping and resyncing was chosen over closing. A terminal is a screen,
not a log: what a late phone needs is the screen as it is, which a
repaint gives in one step and a few kilobytes. Closing would have the
phone reconnect, sign for a session perhaps, and ask for the same
repaint, and on a network that is slow all the time it would do that for
ever. What is lost is scrollback: lines that went by during the gap are
not in the repaint. `GET /v1/agents/{id}/history` reads them for an
agent.

### Typing

Typed bytes go to herdr-core through a second attachment, of 0×0, which
never sets the size (above). It is opened when a phone first types. Each
binary frame is judged when it arrives, against herdr-core as it is at
that moment; nothing is remembered from the frame before, the lists or
`input`. A refusal comes back as a `refused` message, and what is left
of that frame is not typed.

**Shells.** A terminal that is not one of Tempest's agent terminals
takes input only while **"Allow typing into shells"** is on in
Settings → Phone. Otherwise: `shell_input_off`.

- It is off by default, and only the Mac can turn it on: it is
  `shellInput` in `settings.json`, which the app writes and the daemon
  only reads. No endpoint changes it.
- The daemon reads the file for every frame typed, so turning it off
  stops shell input at once, on open streams too: the next frame is
  refused. (`input` and `hello` follow within half a second.)
- Turning it on means that a paired phone can run any command as the
  Mac's user. Settings says so in those words.
- `hello` carries `shellInput`, and each stream says `input`, so that a
  phone never offers typing that would be refused.

**Agents**, with the switch off, are typed into under the rules of
"Never a shell", made for bytes. They are checked for every frame:

1. The terminal is one of Tempest's agent terminals, and the agent is
   what runs in it now (rules 1 and 2 there). An agent that has dropped
   to a shell is refused from the next frame on.
2. Its prompt is not in `!` mode. While it is, only Esc, Ctrl-C and
   Backspace are typed, which can only leave it.
3. **Enter waits for the screen.** Text and plain movement (the arrows,
   Home, End, Page Up and Down, Insert, Delete, Tab, Shift-Tab,
   Backspace, Esc by itself, Ctrl-C, the mouse wheel and focus reports)
   are typed at once. (A mouse click is held: it may press what is on
   screen.) Enter and every other control character or escape sequence
   is typed only once the agent has had 0.3 s to draw what phones typed
   before it, and the screen has then been looked at again. So `!ls` and
   Enter sent together type `!ls`, find the prompt in `!` mode, and
   refuse the Enter. A sequence that names a key (`CSI … u`,
   `CSI 27;…~`) is held the same way, since it can spell a `!` or an
   Enter; so is a frame that follows one ending part-way through an
   escape sequence. Esc, Backspace and Ctrl-C named that way count as
   themselves only under their one plain name (`CSI 27 u`, `CSI 127 u`,
   `CSI 99;5 u`); with an alternate key or text of their own they are
   held like any other.
   A frame with more than 16 held keys is refused whole
   (`multiline_unsafe`): that is a message, and `send` types those.
4. **A long draft with a `!` in it is not submitted.** The screen shows
   `!` mode only while the start of the draft is on it. So the daemon
   keeps count of what streams typed into each agent since a line was
   last submitted (Enter not after a backslash), cleared (Ctrl-C), or its
   terminal replaced: the
   bytes, and 40 more for each key that could move the cursor or add a
   line. Past 256 with a `!` (or `！`, or a byte-order mark) among it,
   every held key is refused until Ctrl-C clears the draft. What is
   submitted or cleared at the Mac's keyboard is not seen, so a phone may
   need that Ctrl-C after it. Such a
   message goes through `send`, which is judged by its text.
5. **Ctrl-G and Ctrl-X are refused**, however they are spelled: Claude
   and Codex open an editor with them, over themselves, and what is
   typed there is not typed into the agent.

With the switch on, an agent's terminal is typed into like any other:
none of 1 to 5 is looked at, and there is no wait.

Either way the program must be running (`agent_not_running`), the session
must still be live, and one frame is typed at a time for each terminal,
in turn with `keys`; `send` reads the screen in the same turn, and not
before an agent has had its 0.3 s to draw what a stream typed. A phone's
typing here also makes every `screen`
read before it stale for `keys` ("Never the wrong prompt").

**The screen check does not apply.** `keys` presses one named key on a
screen the user was shown, and refuses if the screen has changed. A
stream carries raw bytes as fast as they are typed, with no `screen` to
compare and no `requestId`: a key lands on whatever is there when it
arrives, as it does at the Mac's own keyboard. A phone that wants the
check (a permission prompt answered from a notification, say) uses
`keys`. A phone whose connection drops does not know whether its last
bytes arrived; it sees the screen when it opens the stream again, and
must not send them again by itself.

What typing into an agent does not catch, beyond what "Never a shell"
lists:

- Any key the agent itself binds to running or opening something. Ctrl-G
  and Ctrl-X are refused because Claude and Codex bind them so today; a
  key bound otherwise, or by another agent, is not known here. If what
  opens becomes the terminal's foreground program, rule 1 refuses from
  then on; an editor an agent runs inside itself is not seen.
- An answer to a prompt that changed under the user's thumb. That is
  what `keys` is for.
- An agent slower than 0.3 s to draw a `!` typed just before an Enter
  (a busy SSH host). The same wait and the same gap as after a key
  ("Never the wrong prompt").

### How fast

A key's round trip through the daemon, on loopback: one byte sent on the
stream, to its echo arriving on the same stream. Measured by
`tests/streaming.rs` (`cargo test --release -p tempest-companion --test
streaming -- --ignored --nocapture`), 200 keys each, on an M5 Max, herdr-core
0.1.22, two runs:

| Typed into | Median | 95th | Slowest |
|---|---|---|---|
| A shell, "Allow typing into shells" on | 0.33–0.36 ms | 0.53–0.61 ms | 0.90 ms |
| An agent, the switch on (no checks but the session) | 0.33–0.37 ms | 0.58 ms | 1.06 ms |
| An agent, the switch off (every check made, for each key) | 0.37–0.38 ms | 0.52–0.63 ms | 1.05 ms |

That is TLS, the WebSocket, the checks, herdr-core in and out, and the
program's own echo. The checks cost a few hundredths of a millisecond
for an ordinary key. A held key (Enter and the others under rule 2) is
different by design: it waits until 0.3 s after the last thing typed, so
a line and its Enter sent together take a third of a second.

The phone measures Wi-Fi and Tailscale.

### What is kept, and what is logged

Nothing a terminal printed and nothing a phone typed is logged or
written down by the daemon, and no error message carries any of it.

## Starting work

Features `launch` and `create-worktree`, session 9 of the mobile plan,
designed before the code. A phone starts an agent in a worktree Tempest
has, or makes a worktree in a repository Tempest has, with or without an
agent. It cannot add a repository (`docs/companion-exception.md`).

### What there is to start with

`GET /v1/launch-options` answers with:

- `repositories`: `id` (the `repoId` of its worktrees), `name`, `path`,
  and `vcs` (`git` or `jj`; other words may appear).
- `agents`: those installed on this Mac, looked for where Tempest looks.
  Each has its `kind` and `name`, `planMode` (whether it has one), the
  `efforts` it takes, and `models`: suggestions, each with an `id`, a
  `name` and, where it has efforts of its own, `efforts`. Any other model
  name may be typed: the list is what the agent said, or the names that
  always mean its latest models, and a new model can be missing from it.
  An empty list means only that nobody said.
- An agent with `refused` set is installed but cannot be started from a
  phone. `refused` is an error kind and `message` says why, for people. Show
  it as unavailable.

Asking Codex and Antigravity for their models takes a second or two, so
the answer is kept for an hour. One that does not answer in five seconds
is listed without models.

### Launching, and making a worktree

Both take a `requestId` and the `epoch`, as `send` does, and an
**agent**: `kind`, `mode` (`normal`, the default, or `plan`), and
optionally `model`, `effort` and `prompt`.

- `POST /v1/agents` takes a `worktreeId` from `GET /v1/worktrees`.
- `POST /v1/worktrees` takes a `repoId`, a `name` (one folder name), and
  optionally a `title`, a `branch` and an agent. `branch` is a `name` and
  whether it is `existing`; without one the new branch is called what the
  worktree is. An existing branch must be one the repository has, here or on
  a remote. A Jujutsu repository takes only an existing bookmark, since a
  new workspace there has no branch.

There is no way yet to start from a pull request or an issue. When there
is, it will be another optional field beside `branch`, and `name` stays.

Nothing takes focus on the Mac. An open Tempest gives the new agent a tab
in the background and lists the new worktree. One opened later lists both,
and gives the agent its tab when its worktree is first chosen there; until
then its `placement` is `noTab`. The prompt is the user's own: it carries no header naming
another agent. The repository's prepare script and `.worktreeinclude` run
as they do from the desktop.

### Going on, done, failed

Making a worktree can take minutes (a big checkout, a prepare script). So
both answer within about 20 seconds, whatever has happened by then:

| Answer | Meaning |
|---|---|
| 202, `state` `working` | Still going on. **Send the same request again** to go on waiting: it starts nothing |
| 200, `state` `done` | Done. `worktree`, and `agent` with its `agentId` if one was asked for |
| 200, `state` `done`, `agentError` | The worktree is made and the agent did not start. `agentError` is an `ApiError`. Offer to launch one in that worktree; do not make the worktree again |
| an error | Nothing was started, and no worktree was made, unless the kind is `delivery_unknown` |

`agent` is what the lists have, so the phone can open it at once. If the
daemon has not heard of it yet, only `agentId` is there and the event
stream brings the rest. `notes` are for people: the prepare script
failed, the title could not be saved. A phone that goes away meanwhile
loses nothing: the work goes on, and the same request asks what came of
it. The new worktree is on the event stream as soon as it is made,
before its agent.

### Never twice, for starting

The rules are those of "Never twice" above: one id, one outcome, kept for
an hour, a refusal included. What is different is a **restart of the
daemon in the middle**, after which it knows nothing of the request and
answers `epoch_changed`:

- An agent carries the `requestId` it was started with, in herdr-core, so
  it outlives the daemon. After `epoch_changed` the phone looks in the new
  `snapshot`: an agent with its `requestId` is the one it asked for. If
  there is none, none was started.
- A worktree's name is taken once. If the snapshot has one of that name
  in that repository, it was made; its agent may not have been, which the
  rule above tells. Asking again with that name answers `worktree_exists`
  and never makes a second.
- So that this is rare, a daemon told to stop (an update, or the switch in
  Settings → Phone) takes no new work and first finishes what is under way,
  for up to 15 seconds. A slower prepare script is cut off. The worktree is
  then there, but not prepared, and nothing says so.

### What a phone cannot say

Everything is checked before git or an agent sees it, and refused with
`bad_request`:

| Field | Must be |
|---|---|
| `repoId`, `worktreeId` | One the daemon gave out, whole. A name or a path is not looked up (`repository_not_found`, `worktree_not_found`) |
| `name` | Letters, digits, `-` and `_`, at most 100, not starting with `-` |
| `branch` | A name git allows, at most 200: no leading `-`, `/` or `.`, no `..`, `//`, `@{`, spaces, control characters or any of ``~^:?*[]\(){}<>|&;$'"` ``, and not `HEAD` or `refs/…`. An existing one must be in the repository's own list (`branch_not_found`) |
| `title` | At most 80 characters on one line, not starting with `-`. It is kept in a file and shown, never given to a command, so `..` and `/` are only text |
| `model` | Letters, digits and `. _ : / @ + - [ ]`, at most 100, starting with a letter or digit, no `..` |
| `effort` | One of those on offer for that agent or one of its models |
| `mode` | `normal` or `plan`, and `plan` only where `planMode` is true |
| `prompt` | Text. Control characters are dropped, as for `send`. A line starting with `!` is refused with `shell_input_off` unless "Allow typing into shells" is on |

The prompt follows a `--` on the agent's command line, or is the value of
the one flag that takes it, and all of it is quoted for the shell. It is
only ever the prompt. Claude runs its own command of that name for a prompt
of one word, even after the `--` (`update`, `mcp`; tried, 2.1.358), so such
a prompt is given a space at its end. A prompt starting with `/` is still a slash command
of the agent's, as it is when typed.

### Never in bypass

An agent started from a phone keeps its permission checks, or is not
started. There is nothing in the API to ask for bypass with: any `mode`
but the two is `bad_request`, and a field the daemon does not know does
nothing. That is not enough, because an agent can be
put in bypass by the user's own settings, and because **Tempest's own
default for `claudeArgs` is `--dangerously-skip-permissions`**. So the
daemon starts agents with `refuse_bypass`
(`tempest-core::agents::LaunchParams`):

| Agent | The arguments set in Tempest | The agent's own settings |
|---|---|---|
| Claude | The flags that mean bypass are left out | `permissions.disableBypassPermissionsMode` is set in the settings file Tempest passes, so `defaultMode: "bypassPermissions"` falls back to a mode that asks, and Shift-Tab cannot reach bypass later (tried, 2.1.358). `claudeArgs` with a `--settings` of its own would replace that file: refused |
| Codex | If they mean no sandbox, all permission arguments are left out | Codex is asked for its settings in that folder, through the login shell and with the variables it will be started with, since those can set `CODEX_HOME`. `danger-full-access` in any form is refused, and so is a Codex that does not answer. `codexArgs` with a `--profile` cannot be asked about: refused |
| Antigravity | The same | `toolPermission: "always-proceed"` is `request-review` for this session. `antigravityArgs` with a `--settings` of its own: refused |
| Mistral Vibe | The same | `VIBE_ENABLE_AUTO_APPROVE=false`, which also keeps it from being switched on later |
| Pi | | Pi has no permission checks to keep, so it is never started from a phone |

A refusal is `bypass_refused`, with a `message` that names the setting.
What is not bypass is left as the user has it: with
`defaultMode: "auto"` in the user's Claude settings, Claude started from a
phone is in auto mode.

**What it starts is held to the same.** An agent has Tempest's tools
without being asked about them, `launch_agent` among them. So an agent
started this way carries the label `tempest.refuse-bypass`, and whatever it
starts with those tools or the `tempest` command line is started with
`refuse_bypass`, and the label too. It can start no Pi, and nothing on an
SSH host.

Scheduled Work starts agents later, from launchd, when there is no agent to
ask about. So `tempest schedule` looks at who asks:

| The agent asks to | A schedule set to bypass, or for Pi | Any other |
|---|---|---|
| `add` one, or `edit` one into it | `bypass_refused` | Saved with `refuseBypass` |
| `edit` anything of it, or `enable` it | `bypass_refused` | Saved with `refuseBypass` |
| `run` it | `bypass_refused` | This run is started with `refuse_bypass` |
| `disable` or `remove` it | As for anyone | As for anyone |

Every run of a schedule saved with `refuseBypass` is started with
`refuse_bypass`, whoever or whatever starts it. A run that cannot keep its
checks, because of `codexArgs` say, fails: the user is notified, and the
reason is in the schedule's history. Only the user (or an agent not held to
this) can take `refuseBypass` off, by setting the schedule to bypass.
Schedules no such agent has added, edited or enabled do not have it, and run
as they always did.

What this does not catch:

- Resuming the conversation later on the Mac, in Tempest or by hand. That
  start is the Mac's, with the user's own arguments.
- What an agent runs as a command once its own checks have let it, which
  could be another agent with any flags, a change to `schedules.json`, or
  `tempest` told to use another data directory or session, or to forget which
  agent it is run by.
- An agent started on the Mac that runs without checks already. A phone
  can type to it, as before.
- A wrapper script set as the agent's path, which can do what it likes.
- Codex and Antigravity can be switched to run without asking later, by
  whoever types into them (`/permissions`), a phone included. Starting them
  that way is what is refused.
- Permission rules that allow everything (`allow: ["Bash"]`). They are the
  user's own rules, not a mode.
- Settings changed between the check and the start, a variable only
  herdr-core's own environment has, and shell start-up files that switch
  `VIBE_ENABLE_AUTO_APPROVE` back on.

### Where an agent gets its environment

launchd gives the daemon almost none, and what it has is not passed on.
herdr-core starts the terminal with its own, and the agent runs through
the user's login shell, as from the desktop. The daemon adds what
Tempest does: its data directory and session, the variables named in
Settings → Environment (from the Keychain), the hooks and the MCP server.
These are the `tempest-hook` and `tempest` beside the daemon's own
program. git, `jj` and the agents are looked for on the login shell's
`PATH`, read once when the daemon starts.

One thing is missing, as for an agent started by the `tempest` command
line: the app's browser token, which only the app can give. Such an
agent's browser tools ask for a tab opened in Tempest.

herdr-core must be running (`herdr_core_unavailable`). It outlives
Tempest, but not a restart of the Mac, and the daemon does not start it.

### SSH hosts

Not from a phone, for now: a worktree is always made on this Mac, even
where Tempest would have chosen a host because the Mac is busy, and
launching in a host's folder is `host_not_supported`. An agent there runs
with the host's own settings, which the daemon has no way to check, so
bypass could not be ruled out. Agents already running on hosts can be read
and answered as before.

### What is kept, and what is logged

A hash of each request, and what came of it, in memory for an hour. No
prompt, title or error is logged. herdr-core keeps an agent's command
line, prompt included, as it does for one started on the Mac.

## Notifications

Designed in session 11 of the mobile plan, before the code (feature
`notifications`). Why CloudKit, and what was measured to choose it, is in
the mobile repository's `docs/notifications-decision.md`. What was tried
on a real Mac is marked "tried".

The daemon decides that an agent deserves a notification, seals the text,
and saves it as a record in the user's own private iCloud database. The
phone's subscription to that database turns the record into a push, and
the phone's extension opens the text. There is no server of ours.

**Off until the user turns them on from a phone**, and off again when the
last phone is removed.

| Request | Gives |
|---|---|
| `GET /v1/notifications` | `Notifications`: the settings, whether notifications can work here and if not why, the key's id |
| `POST /v1/notifications` | Takes `NotificationsRequest`: changes what it names and leaves the rest; the same reply |
| `GET /v1/notifications/key` | `NotificationKey`: the key that opens them |
| `GET /v1/notifications/log` | `NotificationLog`: when each of the last 200 was decided, written and withdrawn |

There is one set of settings for all of the user's phones (decided by the
user, 2027-01-01). Two phones changing it: the later one wins.

### What is worth a notification

| `kind` | When | At first |
|---|---|---|
| `needsInput` | The agent stopped at a prompt or a question, and is still there half a second later | on |
| `finished` | It finished a turn of at least 3 seconds, and has not started another 1.5 seconds later | on |
| `exited` | It ended by itself while it was working, asking or unseen, or with an error | off |

- **The rules are the desktop's**, in `tempest-core::attention`, and the
  daemon runs that same code: the waits above, a turn too short to
  mention, `tempest.notify-on-complete=0` (which silences `finished` and
  never `needsInput`), and worktrees muted in Tempest. The desktop's own
  "silence notifications" is not followed: it is about the Mac's banners,
  and somebody who silences those may be the one who wants the phone.
- **`exited` is the daemon's own.** An agent that was ended on purpose
  (its tab closed, `tempest agent` or `hc kill`, herdr-core stopped) is
  not news, nor is one that had nothing unseen and ended without an error:
  somebody typed `/exit`. herdr-core says which it was (`reason`).
- Only Claude, Codex and Mistral Vibe report `needsInput`. The others stay
  `working` at a prompt, and nothing is sent for it.

### Not what is being looked at

The daemon has no channel to the app and gets none. What it can tell:

- **What is on screen on the desktop.** Tempest already writes
  `tempest.seen`, the turn last looked at, when an agent stops in a tab
  that is on screen in its front window. herdr-core counts a turn when an
  agent stops at a prompt too (tried), so the label covers both a finished
  turn and a prompt. It arrives well within the waits above, and nothing is
  sent. Tempest writes nothing new for this. herdr-core itself cannot tell
  who is looking: an attached terminal may be in a window nobody sees.
- **Whether anyone is there to look.** Somebody who walks away leaves
  Tempest in front, and everything then counts as seen: just when the phone
  matters most. So the daemon believes the label only if the Mac's
  keyboard, mouse or trackpad was used less than **two minutes** before it
  was written, or has been used since, with the screen unlocked. One written
  behind a locked screen never counts, however lately it was locked. Until then
  the agent is unseen as far as the phone is concerned. Coming back to the
  Mac is what withdraws the notification. The daemon reads two things from
  macOS for this, the seconds since the last input and whether the screen
  is locked. It asks for no permission, keeps neither and tells nobody.
- **An agent open on a phone.** A phone that has read the agent's `screen`
  in the last 5 seconds, or holds its stream open and has answered a ping
  in the last 15, is looking at it. So is one that marks a turn seen,
  sends, presses a key or interrupts. Nothing is then sent to any phone.
  An app in the background does neither, so closing it is enough.

What it cannot tell:

- that somebody at the Mac is reading something else with the agent's tab
  still in front (it counts as seen, as on the desktop);
- that somebody is reading the screen without touching anything for over
  two minutes (they get a notification);
- that a prompt is on screen when the agent's hook had no terminal to
  report it through (some sandboxes), or came while the agent was idle:
  herdr-core counts no turn for those, so they are always sent;
- that an agent's end was seen on the desktop: there is no turn to mark,
  so it is taken back when its tab is closed or a phone has looked;
- what is looked at in a window that is not Tempest's (`tempest attach`,
  another terminal).

### Once each, and not old news

Every wait has a name of its own: the agent, what it waits for, and the
turn it was (or the time, for a status that came through the labels). The
ones dealt with are kept in `notices.json`, so that starting again, of the
daemon or of herdr-core, or a Mac waking up, sends nothing twice.

- **What is still true and was not sent is sent.** A prompt that came up
  while the daemon was down is announced when it is back, if nobody has
  seen it. So is a turn that finished then, if it is less than an hour old.
- **What is no longer true is dropped**, wherever it has got to.
- **Turning notifications on** announces nothing that was already waiting:
  the person doing it is looking at the list.
- With `notices.json` lost, everything waiting counts as already told.

### Quiet hours

`quietHours` has `start` and `end` as `HH:MM`, and may pass midnight.
**They go by the phone's clock, not the Mac's**: they are about when a
person sleeps, and the Mac may be at home while the person is not. So the
phone sends its `timeZone` (`Europe/Amsterdam`) with them, and sends it
again when it changes. Without one the Mac's is used.

Nothing is sent during them. **When they end, what is still true is sent
as one notification**, however many agents it is about. What was answered
or seen meanwhile is never mentioned. Changing or turning off quiet hours
counts as their end.

### A burst is one notification

The first is sent at once. What follows within 10 seconds is gathered
until those are over, and then sent as **one notification that replaces
the first** on the phone, about all of it: same `thread`, a new record, and
the first record is deleted once the new one is there. (A phone that takes
a notification away when its record is deleted must therefore go by the
record's name, not by `thread`.) So five agents stopping together are one
banner that changes once. The second carries `"update": true`, so that the
extension can leave out the sound. If the first is still on its way when
the ten seconds are over, the second waits to hear of it, and what happens
in that time is a notification of its own. When nobody can
say whether it got there, the second has its `thread` all the same, without
`update`. Later news of the same agent is a notification of its own, with a
`thread` of its own: one may be about several agents, so `thread` does not
name any.

### Delivery

Behind one small interface (`notify::deliver::Deliver`): whether it can
work, send this, take that back. CloudKit is one implementation, tests use
another, and a relay would be a third. Everything above and below it is
the same for all.

- **On a thread of its own**, one thing at a time, each call given at most
  20 seconds. Nothing else in the daemon waits for it, and no lock is held
  across a call.
- **Only what is known to hold is written.** Nothing is while herdr-core
  cannot be reached, nor after a change of the settings until what waits
  has been held against them, and the clock is looked at right before each
  call. Taking back goes on all the while.
- **Withdrawn when the agent has been dealt with**: answered, seen,
  working again, its terminal gone. One that covers several agents stays
  until the last of them is.
- **Tried again** after 2 seconds, then twice as long each time up to 5
  minutes, or after what CloudKit asks (`CKRetryAfter`). One saved twice is
  the same record, so a reply that was lost makes no second notification.
- **What piles up while iCloud cannot be reached is sent as one** when it
  can be again.
- **Given up** when it no longer matters: `finished` and `exited` an hour
  after it could first be sent, `needsInput` after twelve. Starting the
  daemon again changes nothing about that. Quiet hours do not count against
  it, and it has all of that time again after them. Taking one back is tried
  for a day.
- **What the user no longer wants is dropped** if it is not written yet: of
  a kind that was turned off, or about a worktree that was muted. One that is
  on the phone stays until the agent has been dealt with.
- **What was not sent when the daemon stopped** is worked out again when it
  starts, from what is still true ("Once each" above), so no text is kept
  on disk.

In the database, a notice is a `Notice` record with a random name, in the
zone `tempest`, which every Mac of the user shares so that one
subscription covers them all. It has the two fields there are in
production: `sealed`, and `thread`, a random word that says which
notification on the phone it replaces. Neither says anything about the
agent. An empty zone `mac-…`, with a random name, marks this Mac (see "The
same Apple ID?").

### What Apple sees, and the key

Apple sees that a record was made and deleted, when, and about how long
the text is (padded to a multiple of 256 bytes). No name of an agent, a
worktree, a repository or the Mac is outside the sealed text, the zone and
record names included.

**The key** is 32 random bytes the daemon makes when a phone first asks.
Every phone paired with this Mac gets the same one.

- **A phone gets it from `GET /v1/notifications/key`**, in a session, and
  nowhere else. It was going to travel in `PairReply`; one way for phones
  new and old is simpler, and a phone has to be able to fetch a changed one
  anyway. It is never in `hello`, the log, the settings reply or an error.
- **It is kept** in `notify-key.json` (`0600`, out of Time Machine, beside
  the TLS key). The phone keeps it in its Keychain, readable after the
  first unlock, since its extension runs while the phone is locked.
- **It changes when a phone that was given it is removed.** The file says
  which phones were, so this holds for one removed while the daemon was not
  running too. Nothing is sealed between noticing and changing. The removed
  phone may go on receiving pushes, since it may still be signed in to the
  same iCloud account, but it can open none made since.
- **`keyId`** is the first 8 bytes of
  `SHA-256("tempest notice key v1" ‖ key)`, in hex. It is in the settings
  reply and in every sealed text. A phone whose `keyId` differs fetches the
  key again. It should look whenever it connects.
- **A phone that has not connected since the change**, or that gets a
  notice from another of the user's Macs it is not paired with, finds no
  key of that id. It shows the plain text of the subscription: an agent
  needs you, open Tempest. It must not guess.

### The sealed text

```
v1.<keyId>.<base64(nonce ‖ ciphertext ‖ tag)>
```

ChaCha20-Poly1305 with a random 12-byte nonce: what CryptoKit calls
`ChaChaPoly.SealedBox(combined:)`. The **additional data** is

```
tempest notice v1
<keyId>
<the record's name>
```

so a text put in another record does not open. What it opens to is JSON
(`Notice` in the schema), padded with spaces at the end:

```json
{ "id": "9c1f…", "sentAt": 1798825814931, "title": "fix-login · Claude", "body": "Waiting for your input",
  "agents": [{ "id": "a1…", "kind": "needsInput", "at": 1798825814120, "worktreeId": "…" }],
  "more": 0, "update": false }
```

A password or token in a name is left out of both texts, as Tempest does
elsewhere: they are read on a locked screen. `agents` has at most eight, and `more` is how many were left out. All of
it is at most 2,448 characters: a push loses a field somewhere past 2,572
(measured). `schema/fixtures/vector-notice.json` is a fixed key, record
name and sealed text, with what it must open to.

**What the phone must do with one:**

1. Look up `keyId` among the keys of its Macs, which also says which Mac it
   is from. None: the plain text.
2. Open it with the name of the record the push names. It does not open:
   the plain text.
3. Refuse a repeat. Whoever can write to the database could save an old
   record again under its old name: so the phone remembers the `id`s it has
   shown, for two days, and shows the plain text for one it has shown
   already or whose `sentAt` is more than two days back.

### Can it work here?

`Notifications.unavailable` is null when it can, and otherwise one of:

| `unavailable` | Means | What the phone can say |
|---|---|---|
| `notInThisBuild` | This Tempest is not signed for iCloud: a development build, or one built by hand | Needs a released Tempest |
| `noAccount` | The Mac is not signed in to iCloud | Sign in to iCloud on the Mac |
| `accountNeedsAttention` | It is, but iCloud wants something first, such as the password | Look at System Settings on the Mac |
| `restricted` | Parental controls or a work profile forbid it | |
| `refused` | iCloud refused the last notification: storage full, or access denied. It says so until one is taken, since only that shows that it was put right | Show `message` |
| `unreachable` | iCloud cannot be reached, or asks to wait. What is waiting is sent later | Will try again |
| `unknown` | Not found out yet | Ask again shortly |

More may be added. The answer is no older than ten seconds, unless iCloud
takes more than three to give a newer one or asked to be left alone. `message` is for people. The settings can be changed
whatever this says, and hold once it works.

**A binary that claims iCloud without a profile is killed at launch, and
CloudKit crashes one that uses it without claiming it** (both tried). So
the daemon asks macOS what it was signed with (`SecTaskCopyValueForEntitlement`)
before it touches CloudKit, and without the entitlement never does.

### The same Apple ID?

A phone signed in to another iCloud account than the Mac gets nothing, and
nothing says why. So the reply has `marker`, the random name of an empty
zone the daemon makes in the Mac's private database. The phone looks for a
zone of that name in its own: there, it is the same account; not there, it
is another. The name identifies nobody, and only a paired phone hears it.
It is null until notifications have been turned on and iCloud answered.

### Explaining a late one

`GET /v1/notifications/log` has, for each: `id` (the record's name, which
the push carries too), `decidedAt`, `writtenAt`, `withdrawnAt`, how many
`attempts` it took, and its `outcome`:

| `outcome` | Means |
|---|---|
| `waiting` | Not written yet |
| `written` | In the database, as far as the daemon knows |
| `withdrawn` | It was, and has been taken back |
| `notNeeded` | Dealt with before it was written, or taken into a later one. With a `withdrawnAt`, iCloud never said whether it was written, and it was taken back in case it was |
| `tooOld` | Given up: it no longer mattered |
| `refused` | iCloud would not have it |

No text, and no agent. The times are the Mac's clock. With the phone's
record of when each arrived, a late one is the Mac's doing or Apple's.
`companion.log` has the same as it happens, by id alone. Notification text
is never logged.

## The event stream

`GET /v1/events[?epoch=E&since=N]` upgrades to a WebSocket. The daemon
sends text messages, one JSON `Event` each, tagged by `type`:

| `type` | Fields | Meaning |
|---|---|---|
| `snapshot` | `seq`, `epoch`, `worktrees`, `agents`, `terminals` | Everything as it is now; replaces all the client knew. `terminals` is absent from daemons before 0.37 |
| `agent` | `seq`, `agent` | An agent appeared or changed; replace the one with that `id` |
| `agentRemoved` | `seq`, `id` | Its terminal was removed |
| `worktrees` | `seq`, `worktrees` | The worktree list or a worktree's summary changed |
| `terminal` | `seq`, `terminal` | A terminal appeared or changed; replace the one with that `id` (from 0.37) |
| `terminalRemoved` | `seq`, `id` | Its terminal was removed (from 0.37) |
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
- **How soon.** A change herdr-core announces reaches the stream in
  milliseconds: on a scratch core, an agent's exit within 15 ms, and a
  launched agent as soon as `tempest agent launch` returns (about
  150 ms after it was asked). New worktrees are looked for every 10 s;
  saved tabs and host folders every quarter second.
- **Messages from the client** are ignored on this stream for now, apart
  from closing it.
- **The daemon closes the stream with code 4401** when the session it
  was opened under ends: it ran out, the phone was removed, or the
  network it came in through was turned off. Open a new session and
  resume.

## Errors

Every error reply has the same shape, with an HTTP status to match:

```json
{ "error": { "kind": "unauthorized", "message": "Open a session first: …" } }
```

Clients act on `kind`, which is stable. `message` is for people and may
change. Kinds so far:

| Kind | Status | When | What the phone does |
|---|---|---|---|
| `unauthorized` | 401 | No session, or one that has ended; a challenge that is unknown, used or too old; a signature that does not verify | Open a new session, once |
| `not_paired` | 401 | `auth/session` from a phone this Mac does not know: never paired, or removed | Say so; offer to pair again |
| `pairing_closed` | 403 | `pair` with no code open (none shown, expired, used, cancelled, another phone waiting on it), and equally `pair` with a wrong code, which counts toward the five | Ask for a new QR code |
| `approval_denied` | 403 | The Mac's user pressed Deny | Say so |
| `approval_timeout` | 408 | Nobody answered on the Mac within two minutes | Ask for a new QR code |
| `too_busy` | 503 | Too many challenges, connections or things to type outstanding; or a key that waited 30 s for somebody typing on the Mac | Try again shortly, with a new `requestId` |
| `not_found` | 404 | No such endpoint (with a session) | |
| `bad_request` | 400 | A malformed request | |
| `herdr_core_unavailable` | 503 | herdr-core is not running | Show "Tempest's terminals are not running" |
| `internal` | 500 | Anything else | |
| `agent_not_found` | 404 | No agent or terminal has that id | Drop it; wait for the event |
| `not_an_agent` | 403 | `screen` or `history` of a terminal that is not an agent's; also `send`, `keys` or `interrupt` for one while typing into shells is allowed | Use its stream |
| `agent_not_running` | 409 | Input for an agent that has ended | Show it as ended |
| `agent_changed` | 409 | Two running terminals claim the id, or another took its place just now | Read the screen again |
| `agent_needs_input` | 409 | `send` to an agent at a prompt. Nothing was typed | Show the prompt and the keys |
| `shell_input_off` | 403 | What is typed would or might reach a shell ("Never a shell"), and "Allow typing into shells" is off. On a stream it comes as a `refused` message | Say so, and that Settings → Phone on the Mac allows it; offer no retry |
| `screen_changed` | 409 | `keys` for a screen that is not there any more. Nothing was pressed | Read and show the screen; let the user decide |
| `epoch_changed` | 409 | A request carrying another run's `epoch`. Nothing was typed or started by this request | See "Never twice", and "Never twice, for starting" |
| `request_id_reused` | 409 | A `requestId` used for something else | A bug in the phone; make a new id |
| `delivery_unknown` | 409 | It may or may not have been typed; or the agent may or may not have started | Say so, and show the screen, or the list of agents; never retry by itself |
| `multiline_unsafe` | 409 | A message of several lines that cannot be sent safely there now | Offer to send one line |
| `herdr_core_too_old` | 409 | `send` to an agent while herdr-core older than 0.1.20 is running on its machine, the Mac or an SSH host. Nothing was typed | Show the `message`, which has the command that updates it; keep what was typed |
| `host_unreachable` | 503 | The machine the agent runs on cannot be reached | Say so; keep what was shown |
| `repository_not_found`, `worktree_not_found` | 404 | No repository or worktree has that id, or its folder is gone | Fetch the lists again |
| `branch_not_found` | 404 | The repository has no such existing branch | Say so; offer to make it |
| `worktree_exists` | 409 | The repository has a worktree of that name | Ask for another name, or open that one |
| `create_failed` | 409 | git, `jj` or the disk refused. No worktree was made | Show the `message` |
| `agent_not_available` | 409 | That agent is not installed | Fetch the options again |
| `bypass_refused` | 409 | The agent would have run without permission checks ("Never in bypass") | Show the `message`, which names the setting |
| `launch_failed` | 409 | The agent could not be started, and is not running | Show the `message`; offer to try again |
| `host_not_supported` | 409 | A worktree on an SSH host | Offer no launch there |

More kinds may be added. Treat an unknown kind as `internal`.

## Running it

### As Tempest runs it

Off by default. **Settings → Phone → Let phones connect** registers the
daemon with launchd through `SMAppService` (macOS 13+). The plist is in the
bundle, `Contents/Library/LaunchAgents/<label>.plist`. The binary is in a
small app of its own, `Contents/Helpers/TempestCompanion.app`
(`scripts/bundle.sh`), because only an app can carry the provisioning
profile iCloud needs. launchd starts it at once and at
every login, keeps it running while Tempest is closed, and starts it again
if it ends. Turning the switch off unregisters it, which stops it, and
nothing of it is left in launchd.

| Channel | launchd label | Port | Data directory | hc session |
|---|---|---|---|---|
| Released (`CHANNEL=stable`) | `com.tempest.app.companion` | 7419 | `~/.config/tempest` | `tempest` |
| Development | `com.tempest.app.dev.companion` | 7420 | `~/.config/tempest3-dev` | `tempest3-dev` |

- **The two channels run side by side.** Each build only ever registers,
  restarts or asks after its own channel's daemon.
- **launchd gives it none of Tempest's environment**, so it always uses
  its channel's data directory and session. That holds even when the app
  runs with another `TEMPEST_CONFIG_DIR`, and Settings → Phone then says so.
- **macOS may ask for approval.** If it wants the user to allow the item
  (status "requires approval"), Settings → Phone says so and offers to
  open System Settings → General → Login Items.
- **After an update.** When Tempest starts and finds that the daemon
  reports another version in `/v1/hello`, or that the bundle's binary is
  newer than the daemon's current run, it restarts it with
  `launchctl kickstart -k`. launchd then runs the new binary.
- **After the update that gave the daemon an app of its own**, that is not
  enough. launchd starts only what was registered: the program at that
  place, signed under that name, and both changed. (`kickstart` then waits
  for ever, so Tempest gives it 15 seconds.) So Tempest registers the
  daemon again when it starts, if the switch was on and only then. What
  was tried on macOS 27.3:
  - **Between the update and Tempest's next start** the old daemon goes on
    answering. Once it ends, at a logout or a restart of the Mac, launchd
    cannot start it, and phones cannot connect until Tempest is opened.
    Updating from within Tempest opens it at once.
  - **Registering once is not enough either.** macOS remembers the name the
    old one was signed under, even when it is unregistered, and forgets it
    only after the new one has failed to start twice, ten seconds apart.
    So Tempest registers it, waits 13 seconds for an answer, and registers
    it once more. Phones are without it for about as long.
  - macOS does not ask for approval again, and shows no new notice.
  - Pairings, the certificate and the settings are files in the data folder
    and are not touched.
  - If Tempest is quit in the middle, `register-again` in the daemon's
    folder says to go on when it next starts.
  - Somebody who had turned the switch off before the update meets the same
    when they turn it on after it. So Tempest looks 13 seconds after the
    switch is turned on too, and registers it again if launchd could not
    start it (tried: it answers after 15).
- **Its files** are in `<data dir>/companion/`, listed under "What is
  kept where" above. `state.json` is where it says how it started or why
  it could not, and `companion.log` is moved to `companion.log.1` at
  1 MB, as `perf/backend.jsonl` is.
- **The app learns its state only from outside**: the registration,
  `launchctl print`, those files, and `hello` on loopback, over TLS
  pinned to `tls-cert.der`. An answer is therefore this channel's daemon
  and no other program that took the port.
- **The app tells it things only through those files**: where to listen
  (`settings.json`), a pairing code's hash (`pairing.json`), allow or deny
  (`pairing-decision.json`), and a phone removed (`phones.json`). The
  daemon looks at them twice a second.

`tempest companion status [--json]` shows the same with Tempest closed: the
launchd job, the address, what `hello` answers, the last run and the end of
the log. It exits 0 when the daemon answers and 1 otherwise. It is for
debugging, and is not in the agents' manual.

**Signing.** The daemon's app has the App ID `net.gotempest.companion` in
both channels; its launchd label is the channel's. `scripts/bundle.sh`
signs it in one of two ways:

- **For iCloud**, with a Developer ID certificate (`SIGN_IDENTITY`) and the
  provisioning profile for that App ID (`COMPANION_PROFILE`). The script
  checks that the profile fits the App ID, the container and the
  certificate and has not expired, and that the signed daemon starts.
  macOS kills one that claims iCloud without a profile that allows it. A
  stable bundle signed with a certificate is refused without a profile, so
  a release cannot quietly lose notifications.
- **Without**, in any other build. Everything but notifications works.
  Such a bundle can register and run the agent: tried ad hoc on macOS
  27.2, with no approval asked.

A copy run outside a bundle (`target/release/tempest-app`) has no plist to
register, and Settings → Phone says so. What only a notarised release can
show is how it behaves on a Mac that has never seen it, with the Login
Items entry and its approval prompt as users will see them.

The profile names the certificate, which expires 2027-12-29: a new
certificate needs a new profile, and the daemon already on people's Macs
goes on working only while its profile lasts.

### By hand

```sh
cargo build --release
export TEMPEST_CONFIG_DIR=/path/to/scratch TEMPEST_HC_SESSION=tempest3-scratch   # keep away from the real one
./target/release/tempest-companion                    # 127.0.0.1:7420 (a dev build), TLS only
curl -sk https://127.0.0.1:7420/v1/hello              # -k: curl cannot pin; compare the fingerprint yourself
curl -sk https://127.0.0.1:7420/v1/agents             # 401: there is no token to give it
openssl s_client -connect 127.0.0.1:7420 </dev/null 2>/dev/null | openssl x509 -noout -fingerprint -sha256
echo '{"port":7420,"localNetwork":true}' > "$TEMPEST_CONFIG_DIR/companion/settings.json"   # followed within half a second
```

There is no way in without pairing, by hand either. To drive the API from
a script, do what `tests/common/mod.rs` does: make a P-256 key, write a
pairing code's hash to `pairing.json`, `POST /v1/pair`, write the Allow to
`pairing-decision.json`, then sign a challenge for a session.

Run from a Tempest terminal, it inherits that Tempest's
`TEMPEST_CONFIG_DIR` and `TEMPEST_HC_SESSION`; set them to a scratch
directory and session to keep away from it. Don't run it by hand on the
port of a daemon launchd is running.

`--port` (instead of the one in `settings.json`), `--session` (the hc
session, normally worked out as Tempest does) and `--print-schema` are
its options. It follows the same data directory and hc session as the
build it comes from. It never starts herdr-core itself.

### Tests

`tests/security.rs` is a phone written in Rust, over real TLS on
loopback: pairing, and every refusal in the threat model that a test can
show, those of the terminal stream included. `tests/streaming.rs` watches
and types into terminals on a scratch herdr-core. `tests/daemon.rs` pairs the same way before it follows agents on a
scratch herdr-core. `tests/answering.rs` reads and answers stand-in agents
on one, on this Mac and through a second core standing in for an SSH
host. `tests/coloring.rs` checks the colours against programs that print
known ones. `tests/starting.rs` starts stand-in agents and makes worktrees in a
scratch repository. `tests/notifying.rs` follows notifications from a
stand-in agent's prompt to a stand-in for iCloud, and back. One test is left out of the usual run because it
listens on the local network for a moment:

```sh
cargo test -p tempest-companion --test security -- --ignored
```

## Not yet

These come in later sessions of the mobile plan, as growth:

- a worktree from a pull request or an issue, and on an SSH host;
- the daemon's own connection state on the event stream.

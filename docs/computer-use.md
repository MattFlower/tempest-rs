# Computer use

Agents in Tempest drive the user's Mac apps through
[cua-driver](https://github.com/trycua/cua/tree/main/libs/cua-driver)
(0.85.0, MIT). Every stable bundle holds the driver, as Cua signed it: a
bundle's helpers may be another team's, and the updater and `install.sh` ask
only who signed the app. A dev bundle holds it when built with `CUA_DRIVER`; a
build without it shows nothing of this. The findings below are from a trial
on 2026-12-24, on macOS 27.2 (Apple silicon).

## How it is put together

agent → `tempest mcp` (`computer_*` tools) → `computer.sock` in the app
(`crates/tempest-computer`) → cua-driver, a child of the app → the target app.

The driver is a child of the app because macOS gives a process the
permissions of the app that started it. Started from an agent's shell it
would belong to herdr-core. Tempest judges each request, finds the process
itself and writes every argument of the driver's call; the driver has a
manifest with the same apps as a second limit.

Tempest and the driver talk over a pair of sockets without a name, as the
driver's standard input and output (`mcp --direct`), so no other process can
ask the driver for anything. Its `serve` listens on a socket in the file
system and takes every process of the user's there, whatever `keys.rs`,
`view.rs` and Stop say: do not go back to it. A bundle uses the driver inside
it and ignores `TEMPEST_CUA_DRIVER`, or any process could start Tempest with a
program of its own in the driver's place, and with Tempest's permissions.

## Who decides

The user, in the app, and only there: `computerUse` in `config.json` holds
`enabled`, `stopped` and `apps`. `app_view/computer.rs` tells the server of
each change at once.

- **Settings → Computer Use** turns it on, shows the two macOS permissions
  and lists the apps. Some apps can never be added (`NEVER` in `policy.rs`).
- **An agent asks** with `computer_request_app`. The bar under the title bar
  names the agent, by the token Tempest gave its terminal, and the app, by
  its own bundle. The call waits up to two minutes; the question stays. A no
  holds until Tempest is closed or the user adds the app in Settings. A yes is
  for every agent, not only the one that asked.
- **The bar shows who is using what**, from an action's start until ten
  seconds after the last one, with **Stop**.
- **The Mac's menu bar** says the same while Tempest is behind other apps
  (`tempest-ui/src/menu_bar_sign.rs`): an icon with the app's name, and a menu
  with Stop Computer Use, Let Agents Go On or Answer in Tempest. It is there
  only while the window's bar is. A menu that is open is left as it is.
- **Stop** refuses every request and kills the driver, so that an action
  under way ends too (`control.rs`; it never waits for the desk). It is kept
  in the settings, since agents outlive a restart of Tempest, until the user
  presses Let Agents Go On or turns computer use off and on.
- Taking an app off the list ends the driver the same way.

Tried with the driver killed, as Stop kills it, 1.2 s into typing 2,000
letters into an Electron app: 1,024 had arrived, none came after, the agent's
call failed at once and the next one worked. What an app takes in one piece
cannot be cut short: 4,000 letters go into an AppKit field in 0.16 s.

`config.json` is read when Tempest starts. A process that can write it can
approve apps for the next start, as it could change any other setting.

## What was asked

**Do the permissions show under Tempest's name, and survive an update?** Yes,
for a build signed with the Developer ID: two rebuilds, each with another
code hash, kept them. An ad hoc build's grant is for that one build. When the
signature changes, System Settings shows the old switch as on while macOS
refuses the app, and turning it off and on does not help: the entry has to be
removed (`tccutil reset Accessibility <bundle id>`, and `ScreenCapture`).

**Does it work in the background?** Yes, with the user's browser in front
throughout the final run and the pointer where it was.

| Target | Read | Click | Type |
|---|---|---|---|
| AppKit | elements and picture | by element | by element |
| Electron 45 | picture at once; the page's elements were missing until after the first click | by element or place | by place, then focus |
| Tempest (GPUI) | picture only: GPUI exposes no elements | by place | by place |

Most reads took under half a second; Electron's first took 4.4 s. The driver
often cannot tell whether an action worked, so an agent has to read again.
The AppKit app believed itself active when it was clicked, in the first run
and in all 15 clicks tried with `mcp --direct`, though not in a run in between.
For macOS the user's browser stayed in front through those 15, polled every
5 ms. In the first run a macOS dialog process was in front for a moment, which
was not explained.

**Do the limits hold?** For other apps, yes: their windows could not be read,
clicked or typed into, by name, by window number under an approved app's name,
or by asking the driver directly. For the Mac itself, not at first:

- ⌃⌘Q sent to an approved app locked the screen. Every app has the Apple
  menu, and the driver does not guard it. `keys.rs` now refuses the Mac's
  shortcuts.
- The Apple menu's rows were listed as elements, Restart and Shut Down behind
  them. `view.rs` now hides menu bars and takes only elements it has shown.

Lock, log out and restart are tested in unit tests only. Never send them to a
desktop someone is using.

## Found on the way

- A child inherits the signal mask of the thread that starts it, and GCD's
  threads block SIGCHLD. The driver then waited forever for its helpers. See
  `spawn_hearing_signals` in `driver.rs`.
- Setting that mask with `pre_exec` made Rust `fork` instead of
  `posix_spawn`. With AppKit starting in another thread, the child died before
  it became the driver in 31 of 60 tries, and in none of 120 without the fork.

## Known limits

- With a full-screen app in front macOS hides the menu bar, and the sign with
  it. Nothing else tells the user then that an agent is at work.
- A process of the same user that is not sandboxed can talk to
  `computer.sock` as an agent does, and is held to the same limits.
- With `TEMPEST_NO_DAEMON=1` terminals are children of the app and may share
  its permissions, so what runs in them may not need computer use to drive
  apps. Not tried.
- A window that macOS reports as off-screen (seen with the user's browser in
  a Space of its own) was read as having no elements, only the menu bar that
  is not shown. The agent is not told why.
- Global shortcuts of other tools (Raycast and the like) are not known to
  Tempest and are not refused.
- An approved app's own powers come with it: a browser can reach the user's
  accounts.
- The driver is a pre-release, 26 MB, and changes often. Its provenance was
  checked by checksum and by Cua's Developer ID, not by attestation.

## Trying it

```sh
CUA_DRIVER=$(scripts/fetch-cua-driver.sh) SIGN_IDENTITY="Developer ID Application: …" scripts/bundle.sh
open -n -g --env TEMPEST_CONFIG_DIR=/some/scratch/dir --env TEMPEST_NO_DAEMON=1 \
  "target/bundle/Tempest Dev.app"   # then Settings → Computer Use
```

Check that `bundle.sh` ended with 0: a failed signing step leaves a bundle
that starts, whose driver gets no permissions.

//! Live terminals through the real API with a paired phone
//! (docs/companion-api.md, "Live terminals"), against a scratch herdr-core.
//! Skipped when `hc` is not installed. What a phone may and may not type
//! is in `security.rs`.
//!
//! `RECORD_FIXTURES=1` also writes what the stream said to
//! `schema/fixtures/`.

mod common;

use std::path::Path;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tempest_companion::stream::Limits;
use tempest_hc::{ScratchCore, find_hc};

use common::{Desktop, Rig, Said, Watch, wait};

const BEAT: Duration = Duration::from_secs(15);

fn screens(watch: &Watch, from: usize, reason: &str) -> Vec<(u64, u64)> {
    let said = watch.texts("screen", from).into_iter().filter(|said| said["reason"] == reason);
    said.map(|said| (said["columns"].as_u64().unwrap(), said["rows"].as_u64().unwrap())).collect()
}

fn size_of(rig: &Rig, address: &str) -> (u16, u16) {
    let terminal = rig.scratch.client.get(address).unwrap();
    (terminal.cols, terminal.rows)
}

/// Type on the stream and wait for `echo` to come back on it.
async fn typed(watch: &mut Watch, bytes: &[u8], echo: &str) {
    let from = watch.said.len();
    watch.type_bytes(bytes).await;
    watch.until(echo, |watch| watch.output(from).contains(echo)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_phone_watches_a_terminal_and_types_into_it() {
    let Some(rig) = Rig::start(Limits::default(), Duration::from_secs(2)).await else {
        eprintln!("skipped: hc is not installed");
        return;
    };
    let address = rig.shell("shell-1", None);
    // The tab on the Mac: 100 by 30, and it would notice a resize.
    let desk = Desktop::attach(&rig.scratch.client, &address, 100, 30);
    desk.attachment.write(b"trap 'echo got-winch' WINCH\r");
    wait("the trap", || desk.text().contains("got-winch' WINCH\r\n")).await;
    let painted = desk.bytes();

    // The first frames: the size, whether it may type, the screen.
    let mut watch = rig.watch("shell-1").await;
    let opened = json!({ "type": "screen", "columns": 100, "rows": 30, "reason": "open" });
    let off = json!({ "type": "input", "refused": "shell_input_off" });
    assert_eq!(watch.said[..2], [Said::Text(opened.clone()), Said::Text(off.clone())]);
    watch.until("the screen", |watch| watch.output(0).contains("trap 'echo got-winch'")).await;
    assert!(watch.output(0).contains("\u{1b}[2J"), "a repaint: {}", watch.shown());
    // Watching sent the desktop nothing and resized nothing.
    assert_eq!(desk.bytes(), painted);
    assert_eq!(size_of(&rig, &address), (100, 30));

    // A command's output scrolls by.
    let from = watch.said.len();
    desk.attachment.write(b"seq -f 'line-%g' 1 300; echo done-$((6*7))\r");
    watch.until("the output", |watch| watch.output(from).contains("done-42")).await;
    let output = watch.output(from);
    assert!(output.contains("line-1\r\n") && output.contains("line-300\r\n"));

    // Typing into a shell: refused, until the Mac allows it.
    watch.refused(b"echo typed-$((1+1))\r", "shell_input_off").await;
    rig.daemon.allow_shells(true);
    let from = watch.said.len();
    watch
        .until("told it may type", |watch| {
            watch.texts("input", from).iter().any(|said| said["refused"].is_null())
        })
        .await;
    typed(&mut watch, b"echo typed-$((1+1))\r", "typed-2").await;
    wait("the desktop to show it", || desk.text().contains("typed-2")).await;

    // The desktop's terminal is as it was: its size, and no resize seen
    // by the program, nor a repaint by the viewer.
    assert_eq!(size_of(&rig, &address), (100, 30));
    assert!(!desk.text().contains("\r\ngot-winch"), "{}", desk.text());
    assert_eq!(desk.text().matches("\u{1b}[2J").count(), 1);

    // The desktop resizes: the phone is told, and repainted at that size.
    let from = watch.said.len();
    desk.attachment.resize(90, 25);
    watch.until("resized", |watch| screens(watch, from, "resized") == [(90, 25)]).await;
    watch.until("repainted", |watch| watch.output(from).contains("\u{1b}[2J")).await;
    // And what the phone types after that leaves it so.
    typed(&mut watch, b"echo again-$((2+2))\r", "again-4").await;
    assert_eq!(size_of(&rig, &address), (90, 25));

    // A quiet stream says it is there.
    let from = watch.said.len();
    watch.until("a heartbeat", |watch| !watch.texts("heartbeat", from).is_empty()).await;

    // The program is lost, and herdr-core puts a shell in its place: the
    // phone is shown that one, on the same stream.
    let from = watch.said.len();
    let pid = rig.scratch.client.get(&address).unwrap().pid.unwrap();
    // SAFETY: a signal to a process this test started.
    unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
    watch.until("reattached", |watch| !screens(watch, from, "reattached").is_empty()).await;
    typed(&mut watch, b"echo back-$((4+4))\r", "back-8").await;
    assert_ne!(rig.scratch.client.get(&address).unwrap().pid, Some(pid));

    // herdr-core itself restarts.
    let from = watch.said.len();
    assert!(rig.scratch._core.restart());
    watch.until("reattached again", |watch| !screens(watch, from, "reattached").is_empty()).await;
    typed(&mut watch, b"echo there-$((5+5))\r", "there-10").await;

    // The program ends, and so does the stream.
    let from = watch.said.len();
    watch.type_bytes(b"exit 3\r").await;
    watch.until("closed", Watch::closed).await;
    let ended = json!({ "type": "ended", "reason": "exited", "exitCode": 3 });
    assert_eq!(watch.texts("ended", from), [&ended]);
    assert_eq!(watch.said.last(), Some(&Said::Closed(Some(1000))));
    // There is nothing to watch after that.
    let refused = rig.daemon.stream("shell-1", Some(&rig.token)).await.unwrap_err();
    assert!(refused.contains("409"), "{refused}");
    let refused = rig.daemon.stream("no-such", Some(&rig.token)).await.unwrap_err();
    assert!(refused.contains("404"), "{refused}");

    if std::env::var_os("RECORD_FIXTURES").is_some() {
        let said = |kind: &str, index: usize| watch.texts(kind, 0)[index].clone();
        let resized = watch.texts("screen", 0).into_iter().find(|said| said["reason"] == "resized");
        record(&[
            ("stream-screen", opened),
            ("stream-screen-resized", resized.unwrap().clone()),
            ("stream-input-refused", off),
            ("stream-input", json!({ "type": "input", "refused": null })),
            ("stream-refused", said("refused", 0)),
            ("stream-heartbeat", said("heartbeat", 0)),
            ("stream-ended", ended),
        ]);
    }
}

fn record(fixtures: &[(&str, Value)]) {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("schema").join("fixtures");
    for (name, fixture) in fixtures {
        let mut text = serde_json::to_string_pretty(fixture).unwrap();
        text.push('\n');
        std::fs::write(dir.join(format!("{name}.json")), text).unwrap();
    }
}

/// A phone that reads nothing holds up nobody: not the program, not the
/// desktop, not another phone, not the daemon. It is shown the screen
/// afresh when it reads again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_slow_phone_is_dropped_behind_and_shown_the_screen_afresh() {
    const RESYNC_EVERY: Duration = Duration::from_millis(200);
    let limits = Limits { buffer: 256 * 1024, resync_every: RESYNC_EVERY, ..Limits::default() };
    let Some(rig) = Rig::start(limits, BEAT).await else {
        eprintln!("skipped: hc is not installed");
        return;
    };
    let address = rig.shell("shell-1", None);
    let desk = Desktop::attach(&rig.scratch.client, &address, 100, 30);
    let (_, others) = rig.another_phone("Kept up").await;
    let mut slow = rig.watch("shell-1").await;
    let mut fast = rig.watch_as("shell-1", &others).await;
    let slow_from = slow.said.len();

    // 40 MB of output, which the slow phone does not read a byte of.
    const FLOOD: usize = 40_000_000;
    let started = Instant::now();
    let line = "x".repeat(98);
    desk.attachment.write(
        format!("yes {line} | head -c {FLOOD}; echo; echo flood-$((1+1))-over\r").as_bytes(),
    );
    // The other phone reads as fast as it can, and the daemon answers.
    let from = fast.said.len();
    let mut read = 0;
    while !desk.saw_lately("flood-2-over") {
        assert!(started.elapsed() < Duration::from_secs(60), "the flood never ended");
        fast.read(Duration::from_millis(20)).await;
        read += 1;
        if read % 100 == 1 {
            let before = Instant::now();
            let (status, _) = rig.daemon.get("/v1/terminals", Some(&rig.token)).await;
            assert_eq!(status, 200);
            assert!(before.elapsed() < Duration::from_secs(2), "the daemon was held up");
        }
    }
    let flooded = started.elapsed();
    fast.until("the end, on the phone that reads", |watch| {
        watch.output(from).contains("flood-2-over")
    })
    .await;
    assert_eq!(size_of(&rig, &address), (100, 30));

    // The slow phone reads at last: some of the flood, then that it
    // lagged, then the screen as it is now. It may have lagged more than
    // once: the first time can come before its socket is full, and the
    // screen sent then is followed by more of the flood than it takes.
    slow.until("lagged", |watch| !screens(watch, slow_from, "lagged").is_empty()).await;
    let lagged = slow
        .said
        .iter()
        .rposition(|said| matches!(said, Said::Text(text) if text["reason"] == "lagged"))
        .unwrap();
    slow.until("the screen as it is", |watch| watch.output(lagged).contains("flood-2-over")).await;
    let repaints = screens(&slow, slow_from, "lagged");
    assert!(repaints.iter().all(|size| *size == (100, 30)), "{repaints:?}");
    // But no more often than it can be worth.
    let most = started.elapsed().as_millis() / RESYNC_EVERY.as_millis() + 1;
    assert!(repaints.len() as u128 <= most, "{} repaints, not {most}", repaints.len());
    let got = slow.output(slow_from).len();
    assert!(got < FLOOD / 2, "most of it was dropped, not kept: {got}");
    // And it is live again.
    let from = slow.said.len();
    desk.attachment.write(b"echo after-$((3+3))\r");
    slow.until("live again", |watch| watch.output(from).contains("after-6")).await;
    eprintln!(
        "flood: {FLOOD} bytes in {flooded:?}; the slow phone got {got} and {} repaint(s)",
        screens(&slow, slow_from, "lagged").len()
    );
}

/// One that takes nothing at all is cut off, and its place given back.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_phone_that_takes_nothing_is_cut_off() {
    let limits = Limits {
        buffer: 64 * 1024,
        per_phone: 1,
        send_within: Duration::from_secs(1),
        ..Limits::default()
    };
    let Some(rig) = Rig::start(limits, BEAT).await else {
        eprintln!("skipped: hc is not installed");
        return;
    };
    let address = rig.shell("shell-1", None);
    let desk = Desktop::attach(&rig.scratch.client, &address, 100, 30);
    let stuck = rig.watch("shell-1").await;
    // One stream a phone, here.
    let refused = rig.daemon.stream("shell-1", Some(&rig.token)).await.unwrap_err();
    assert!(refused.contains("503"), "{refused}");
    // Output without end, and nobody reading.
    desk.attachment.write(b"yes line\r");
    let deadline = Instant::now() + Duration::from_secs(30);
    let again = loop {
        match rig.daemon.stream("shell-1", Some(&rig.token)).await {
            Ok(socket) => break socket,
            Err(refused) => {
                assert!(refused.contains("503"), "{refused}");
                assert!(Instant::now() < deadline, "its place was never given back");
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
    };
    drop((stuck, again));
    desk.attachment.write(b"\x03");
}

/// Where herdr-core does not tell the size (an older one on an SSH host),
/// the daemon follows it by asking.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_size_is_followed_where_herdr_core_does_not_tell_it() {
    let limits = Limits { ask_for_sizes: false, ..Limits::default() };
    let Some(rig) = Rig::start(limits, BEAT).await else {
        eprintln!("skipped: hc is not installed");
        return;
    };
    let address = rig.shell("shell-1", None);
    let desk = Desktop::attach(&rig.scratch.client, &address, 100, 30);
    let mut watch = rig.watch("shell-1").await;
    assert_eq!(screens(&watch, 0, "open"), [(100, 30)]);
    let from = watch.said.len();
    desk.attachment.resize(80, 24);
    watch.until("resized", |watch| screens(watch, from, "resized") == [(80, 24)]).await;
    watch.until("repainted", |watch| watch.output(from).contains("\u{1b}[2J")).await;
    let from = watch.said.len();
    desk.attachment.write(b"echo still-$((7+7))\r");
    watch.until("live", |watch| watch.output(from).contains("still-14")).await;
}

/// A terminal on another machine, reached by a command instead of ssh.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn terminals_on_hosts_are_watched_and_typed_into_too() {
    let Some(rig) = Rig::start(Limits::default(), BEAT).await else {
        eprintln!("skipped: hc is not installed");
        return;
    };
    let hc = find_hc(&std::env::var("PATH").unwrap_or_default()).unwrap();
    let root = tempfile::Builder::new().prefix("tqs").tempdir_in("/tmp").unwrap();
    let name = format!("tqs-{}", std::process::id());
    let _far = ScratchCore::watch_far(&hc, &name, root.path(), &rig.scratch._core);
    let socket = tempest_hc::scratch_socket(root.path(), &name);
    let far = |arg: &str| {
        std::process::Command::new(&hc)
            .args(["server", arg])
            .env("HC_SESSION", &name)
            .env("XDG_STATE_HOME", root.path())
            .env_remove("XDG_RUNTIME_DIR")
            .env("HC_SOCKET", &socket)
            .output()
            .unwrap()
    };
    assert!(far("start").status.success());
    let link = root.path().join("link.sh");
    std::fs::write(
        &link,
        format!(
            "unset XDG_RUNTIME_DIR HC_SOCKET HC_SESSION\nXDG_STATE_HOME={} HC_SOCKET={} exec sh -c \"$1\"\n",
            root.path().display(),
            socket.display()
        ),
    )
    .unwrap();
    let client = &rig.scratch.client;
    client.add_machine_via(&format!("sh {}", link.display()), "far", Some(&name)).unwrap();
    wait("connected", || {
        client.machines().is_ok_and(|all| all.iter().any(|m| m.name == "far" && m.is_connected()))
    })
    .await;
    let address = rig.shell("far-shell-1", Some("far"));
    assert!(address.starts_with("far/"), "{address}");
    let desk = Desktop::attach(client, &address, 100, 30);

    let mut watch = rig.watch("far-shell-1").await;
    assert_eq!(screens(&watch, 0, "open"), [(100, 30)]);
    let from = watch.said.len();
    desk.attachment.write(b"echo far-$((6*7))\r");
    watch.until("its output", |watch| watch.output(from).contains("far-42")).await;
    watch.refused(b"echo no\r", "shell_input_off").await;
    rig.daemon.allow_shells(true);
    typed(&mut watch, b"echo typed-far-$((1+1))\r", "typed-far-2").await;
    assert_eq!(size_of(&rig, &address), (100, 30));
    let from = watch.said.len();
    desk.attachment.resize(90, 25);
    watch.until("resized", |watch| screens(watch, from, "resized") == [(90, 25)]).await;
}

/// A key's round trip through the daemon on loopback: a byte in, its echo
/// out. `cargo test --release -p tempest-companion --test streaming --
/// --ignored --nocapture`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "a measurement, not a check"]
async fn how_long_a_key_takes() {
    let Some(rig) = Rig::start(Limits::default(), BEAT).await else {
        eprintln!("skipped: hc is not installed");
        return;
    };
    async fn measure(watch: &mut Watch, what: &str) {
        let keys = b"abcdefghijklmnopqrstuvwxyz0123456789";
        let mut took = Vec::new();
        for round in 0..200 {
            let key = keys[round % keys.len()];
            let from = watch.said.len();
            let sent = Instant::now();
            watch.type_bytes(&[key]).await;
            watch
                .until("the echo", |watch| {
                    watch.said[from..]
                        .iter()
                        .any(|said| matches!(said, Said::Bytes(bytes) if bytes.contains(&key)))
                })
                .await;
            took.push(sent.elapsed());
            if round % keys.len() == keys.len() - 1 {
                // Start a new line now and then, away from the measuring.
                let from = watch.said.len();
                watch.type_bytes(b"\x15").await;
                watch.until("the line cleared", |watch| watch.said.len() > from).await;
                tokio::time::sleep(Duration::from_millis(350)).await;
            }
        }
        took.sort();
        let at = |part: usize| took[(took.len() * part / 100).min(took.len() - 1)];
        eprintln!(
            "{what}: median {:?}, 95th {:?}, slowest {:?}, fastest {:?} ({} keys)",
            at(50),
            at(95),
            took[took.len() - 1],
            took[0],
            took.len()
        );
    }
    // A shell, with typing into shells allowed: nothing is looked at but
    // the terminal itself.
    rig.shell("shell-1", None);
    rig.daemon.allow_shells(true);
    let mut shell = rig.watch("shell-1").await;
    measure(&mut shell, "a shell, typing into shells allowed").await;
    drop(shell);
    // An agent with the switch on, and off: off, the screen is read
    // before each key.
    let id = rig.launch().await;
    let mut agent = rig.watch(&id).await;
    measure(&mut agent, "an agent, typing into shells allowed").await;
    agent
        .type_bytes(
            b"\x7f\x7f\x7f\x7f\x7f\x7f\x7f\x7f\x7f\x7f\x7f\x7f\x7f\x7f\x7f\x7f\x7f\x7f\x7f\x7f",
        )
        .await;
    rig.daemon.allow_shells(false);
    tokio::time::sleep(Duration::from_millis(700)).await;
    measure(&mut agent, "an agent, typing into shells off (every check made)").await;
}

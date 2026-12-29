//! Drives a real herdr-core in a scratch session. Skipped when `hc` is not
//! installed.

use std::collections::BTreeMap;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

use serde_json::Value;
use tempest_hc::{
    AttachSink, HcClient, HcError, HcNotice, RunParams, ScratchCore, Spoilt, find_hc,
    skipped_for_old_hc,
};

/// A core of its own, with its state in a scratch directory, stopped at the end.
struct Scratch {
    client: HcClient,
    core: ScratchCore,
    _state: tempfile::TempDir,
}

impl Scratch {
    fn start(name: &str) -> Option<Scratch> {
        let Some(hc) = find_hc(&std::env::var("PATH").unwrap_or_default()) else {
            eprintln!("skipped: hc is not installed");
            return None;
        };
        // Short, so the socket path fits; scratch, so no real state is touched.
        let state = tempfile::Builder::new().prefix("hc").tempdir_in("/tmp").unwrap();
        let session = format!("t3-{name}-{}", std::process::id());
        let core = ScratchCore::start(&hc, &session, state.path()).unwrap();
        let client = core.connect().unwrap();
        Some(Scratch { client, core, _state: state })
    }

    /// Run `hc` against this core, as a process inside one of its terminals would.
    fn reconnect(&self) -> HcClient {
        self.core.connect().unwrap()
    }
}

/// Collects a stream so a test can wait for text to appear in it.
struct Collector {
    data: Sender<Vec<u8>>,
    closed: Sender<Value>,
}

impl AttachSink for Collector {
    fn data(&mut self, bytes: &[u8]) {
        let _ = self.data.send(bytes.to_vec());
    }
    fn closed(&mut self, reason: Value) {
        let _ = self.closed.send(reason);
    }
}

fn collector() -> (Box<Collector>, Receiver<Vec<u8>>, Receiver<Value>) {
    let (data, data_out) = mpsc::channel();
    let (closed, closed_out) = mpsc::channel();
    (Box::new(Collector { data, closed }), data_out, closed_out)
}

fn read_until(stream: &Receiver<Vec<u8>>, needle: &str) -> String {
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut text = String::new();
    while !text.contains(needle) {
        let left = deadline.saturating_duration_since(Instant::now());
        let chunk = stream
            .recv_timeout(left)
            .unwrap_or_else(|_| panic!("never saw {needle:?} in {text:?}"));
        text.push_str(&String::from_utf8_lossy(&chunk));
    }
    text
}

fn labels(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs.iter().map(|(key, value)| (key.to_string(), value.to_string())).collect()
}

fn shell(script: &str, with: &[(&str, &str)]) -> RunParams {
    RunParams {
        argv: vec!["/bin/sh".into(), "-c".into(), script.into()],
        cwd: Some("/tmp".into()),
        env: BTreeMap::from([("TEMPEST_MARK".to_owned(), "from-tempest".to_owned())]),
        labels: labels(with),
        cols: 100,
        rows: 30,
        on: None,
    }
}

#[test]
fn runs_attaches_types_and_detaches() {
    let Some(scratch) = Scratch::start("io") else {
        return;
    };
    let client = &scratch.client;
    let terminal = client
        .run(shell(
            "echo \"mark=$TEMPEST_MARK\"; read line; echo \"got $line\"; sleep 30",
            &[("tempest.kind", "shell")],
        ))
        .unwrap();
    assert!(terminal.is_live());
    assert!(terminal.pid.is_some());
    assert_eq!(terminal.labels["tempest.kind"], "shell");

    let (sink, stream, _closed) = collector();
    let attachment = client.attach(&terminal.address, 100, 30, 100, sink).unwrap();
    // The first paint shows what was printed before anyone was looking.
    assert!(read_until(&stream, "mark=from-tempest").contains("mark=from-tempest"));
    attachment.write(b"hello\n");
    read_until(&stream, "got hello");

    // Detached, the program runs on and can be read and attached again.
    drop(attachment);
    assert!(client.get(&terminal.address).unwrap().is_live());
    assert!(client.read(&terminal.address, 20).unwrap().contains("got hello"));
    let (sink, stream, closed) = collector();
    let again = client.attach(&terminal.address, 100, 30, 100, sink).unwrap();
    read_until(&stream, "got hello");

    client.kill(&terminal.address).unwrap();
    let reason = closed.recv_timeout(Duration::from_secs(10)).unwrap();
    assert_eq!(reason["reason"], "killed", "{reason}");
    drop(again);
}

#[test]
fn a_viewers_size_reaches_the_program() {
    let Some(scratch) = Scratch::start("size") else {
        return;
    };
    let client = &scratch.client;
    let terminal = client
        .run(shell("trap 'stty size' WINCH; echo ready; while :; do sleep 0.1; done", &[]))
        .unwrap();
    let (sink, stream, _closed) = collector();
    let attachment = client.attach(&terminal.address, 100, 30, 0, sink).unwrap();
    read_until(&stream, "ready");
    attachment.resize(132, 50);
    read_until(&stream, "50 132");
    assert_eq!(
        (client.get(&terminal.address).unwrap().cols, client.get(&terminal.address).unwrap().rows),
        (132, 50)
    );
    client.kill(&terminal.address).unwrap();
}

#[test]
fn lists_by_label_and_survives_the_client_going_away() {
    let Some(scratch) = Scratch::start("list") else {
        return;
    };
    let ours = labels(&[("tempest.terminal", "11111111-2222-3333-4444-555555555555")]);
    let started = scratch
        .client
        .run(shell(
            "sleep 30",
            &[
                ("tempest.terminal", "11111111-2222-3333-4444-555555555555"),
                ("tempest.workspace", "/ws/a"),
            ],
        ))
        .unwrap();
    scratch.client.run(shell("sleep 30", &[("someone", "else")])).unwrap();

    // A second connection, as a relaunched app would make.
    let later = scratch.reconnect();
    let found = later.list(&ours).unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].address, started.address);
    assert_eq!(found[0].labels["tempest.workspace"], "/ws/a");
    assert_eq!(later.list(&BTreeMap::new()).unwrap().len(), 2);

    later.label(&started.address, &labels(&[("tempest.session", "abc")])).unwrap();
    assert_eq!(scratch.client.get(&started.address).unwrap().labels["tempest.session"], "abc");

    let missing = later.get("t999").unwrap_err();
    assert_eq!(missing.kind(), Some("not_found"), "{missing:?}");
    assert!(matches!(missing, HcError::Refused { .. }));
}

/// Whoever asks what is running must not take it for nothing.
#[test]
fn an_answer_without_a_list_of_terminals_is_not_an_empty_list() {
    let Some(scratch) = Scratch::start("nolist") else { return };
    let none = labels(&[("tempest", "nobody")]);
    assert_eq!(scratch.client.list(&none), Ok(Vec::new()));
    assert_eq!(scratch.client.list_all(&none), Ok(Vec::new()));
    assert_eq!(scratch.client.list_with_machines(&none), Ok((Vec::new(), Vec::new())));

    for how in [Spoilt::Unreadable, Spoilt::Replaced(r#"{"terminals":null,"machines":[]}"#)] {
        let socket =
            scratch.core.spoiling_answers(move |method| (method == "terminal.list").then_some(how));
        let client = HcClient::connect_socket(&socket).unwrap();
        for error in [
            client.list(&none).unwrap_err(),
            client.list_all(&none).unwrap_err(),
            client.list_with_machines(&none).unwrap_err(),
        ] {
            assert_eq!(error.to_string(), "herdr-core did not say which terminals there are");
            // It is also asked for before something that is then not sent.
            assert!(!error.may_be_done(), "{how:?}");
        }
    }
}

#[test]
fn status_reported_from_inside_a_terminal_arrives_as_events() {
    let Some(scratch) = Scratch::start("status") else {
        return;
    };
    let client = &scratch.client;
    let ours = labels(&[("tempest.kind", "claude")]);
    let (notices, heard) = mpsc::channel();
    let before = client.subscribe(&ours, move |notice| drop(notices.send(notice))).unwrap();
    assert!(before.is_empty());

    // What a hook does: a child process writes OSC 7501 to the terminal.
    let script = "read go; (printf '\\033]7501;state=working:app=claude\\033\\\\' > /dev/tty); read go; \
                  (printf '\\033]7501;state=blocked:kind=permission:app=claude\\033\\\\' > /dev/tty); sleep 30";
    let terminal = client.run(shell(script, &[("tempest.kind", "claude")])).unwrap();
    let (sink, _stream, _closed) = collector();
    let attachment = client.attach(&terminal.address, 100, 30, 0, sink).unwrap();

    let next = |kind: &str| loop {
        match heard
            .recv_timeout(Duration::from_secs(10))
            .unwrap_or_else(|_| panic!("no {kind} event"))
        {
            HcNotice::Event(event) if event.kind == kind => break event,
            _ => {}
        }
    };
    assert_eq!(next("created").terminal.as_deref(), Some(terminal.address.as_str()));

    attachment.write(b"\n");
    let working = next("status");
    assert_eq!(working.data["status"]["state"], "working");
    assert_eq!(working.data["status"]["app"], "claude");

    attachment.write(b"\n");
    let blocked = next("status");
    assert_eq!(blocked.data["status"]["state"], "blocked");
    assert_eq!(blocked.data["status"]["kind"], "permission");
    // Leaving "working" ended a turn; that arrives in the same frame.
    let turn = next("turn");
    assert_eq!(
        (turn.data["turn"].clone(), turn.data["state"].clone()),
        (1.into(), "blocked".into())
    );

    // The core remembers it for whoever asks later, with the turn counted.
    let now = client.get(&terminal.address).unwrap();
    let status = now.status.unwrap();
    assert_eq!((status.state.as_str(), status.kind.as_deref()), ("blocked", Some("permission")));
    assert_eq!(now.turn, 1);
    assert!(now.status_ms.is_some());
}

#[test]
fn a_dropped_connection_fails_calls_and_closes_streams() {
    let Some(scratch) = Scratch::start("drop") else {
        return;
    };
    let other = scratch.reconnect();
    let terminal = other.run(shell("sleep 30", &[])).unwrap();
    let (sink, _stream, closed) = collector();
    let _attachment = other.attach(&terminal.address, 100, 30, 0, sink).unwrap();
    let (notices, heard) = mpsc::channel();
    other.subscribe(&BTreeMap::new(), move |notice| drop(notices.send(notice))).unwrap();

    scratch.client.stop_server().unwrap();
    assert_eq!(
        closed
            .recv_timeout(Duration::from_secs(10))
            .ok()
            .map(|reason| reason.is_object() || reason.is_null()),
        Some(true)
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    while other.is_connected() {
        assert!(Instant::now() < deadline, "never noticed the core going away");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(other.get(&terminal.address), Err(HcError::Disconnected));
    assert!(heard.try_iter().any(|notice| notice == HcNotice::Resync));
}

/// A second core in a scratch directory of its own, reached through a
/// command as another machine would be through ssh.
struct Far {
    // Before `state`, so the core is stopped before its directory goes.
    core: ScratchCore,
    state: tempfile::TempDir,
    session: String,
}

impl Far {
    /// A far machine that `scratch`'s core reaches.
    fn new(name: &str, scratch: &Scratch) -> Far {
        let state = tempfile::Builder::new().prefix("hf").tempdir_in("/tmp").unwrap();
        let session = format!("t3-far-{name}-{}", std::process::id());
        let hc = find_hc(&std::env::var("PATH").unwrap_or_default()).unwrap();
        let core = ScratchCore::watch_far(&hc, &session, state.path(), &scratch.core);
        Far { core, state, session }
    }

    /// The command that stands in for ssh: a script that runs the line it
    /// is given with the far core's state directory, and notes its own
    /// process so that a test can cut the line.
    fn via(&self) -> String {
        let script = self.state.path().join("link.sh");
        let noted = self.state.path().join("link.pid");
        std::fs::write(
            &script,
            format!(
                "[ -e {0}.down ] && exit 1\necho $$ > {0}\nunset XDG_RUNTIME_DIR HC_SOCKET HC_SESSION\nXDG_STATE_HOME={1} HC_SOCKET={2} exec sh -c \"$1\"\n",
                noted.display(),
                self.state.path().display(),
                tempest_hc::scratch_socket(self.state.path(), &self.session).display(),
            ),
        )
        .unwrap();
        format!("sh {}", script.display())
    }

    /// Whether the machine can be reached at all from now on.
    fn reachable(&self, reachable: bool) {
        let flag = self.state.path().join("link.pid.down");
        if reachable {
            let _ = std::fs::remove_file(flag);
        } else {
            std::fs::write(flag, "").unwrap();
        }
    }

    /// Cut the line, as a network that went away would.
    fn cut(&self) {
        let noted = std::fs::read_to_string(self.state.path().join("link.pid")).unwrap();
        let pid = noted.trim();
        let _ = std::process::Command::new("pkill").args(["-P", pid]).status();
        let _ = std::process::Command::new("kill").arg(pid).status();
    }

    fn client(&self) -> Option<HcClient> {
        self.core.connect().ok()
    }
}

fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut wait = Duration::from_millis(5);
    while !done() {
        assert!(Instant::now() < deadline, "never: {what}");
        std::thread::sleep(wait);
        wait = (wait * 2).min(Duration::from_millis(25));
    }
}

#[test]
fn a_program_runs_on_another_machine_and_is_seen_from_here() {
    let Some(scratch) = Scratch::start("far") else {
        return;
    };
    let client = &scratch.client;
    assert!(client.machines().unwrap().is_empty());
    let far = Far::new("run", &scratch);
    let added = client.add_machine_via(&far.via(), "box", Some(&far.session)).unwrap();
    assert_eq!((added.name.as_str(), added.via), ("box", true));
    wait_for("the machine connects", || {
        client
            .machines()
            .unwrap()
            .iter()
            .any(|machine| machine.name == "box" && machine.is_connected())
    });

    // Without a terminal: what it wrote, and how it ended.
    let ran = client
        .exec(Some("box"), "echo out; echo err >&2; exit 3", Some("/tmp"), Duration::from_secs(10))
        .unwrap();
    assert_eq!(
        (ran.code, ran.text().as_str(), ran.stderr.as_slice()),
        (Some(3), "out", &b"err\n"[..])
    );
    assert!(!ran.succeeded());

    // Changes there arrive here, to a subscription by label.
    let (events, heard) = mpsc::channel();
    client
        .subscribe(&labels(&[("tempest", "1")]), move |notice| {
            let _ = events.send(notice);
        })
        .unwrap();
    let mut params =
        shell("echo far-away; read line; echo \"got $line\"; sleep 30", &[("tempest", "1")]);
    params.on = Some("box".into());
    let terminal = client.run(params).unwrap();
    assert_eq!(terminal.address.split_once('/').map(|(machine, _)| machine), Some("box"));
    match heard.recv_timeout(Duration::from_secs(10)).unwrap() {
        HcNotice::Event(event) => {
            assert_eq!(event.kind, "created");
            assert_eq!(event.terminal.as_deref(), Some(terminal.address.as_str()));
        }
        HcNotice::Resync => panic!("expected the terminal's creation"),
    }

    // It is among this core's terminals, by label.
    let listed = client.list(&labels(&[("tempest", "1")])).unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].address, terminal.address);

    let (sink, stream, closed) = collector();
    let attachment = client.attach(&terminal.address, 100, 30, 100, sink).unwrap();
    read_until(&stream, "far-away");
    attachment.write(b"hello\n");
    read_until(&stream, "got hello");

    // The far core itself has it, as its own.
    let there = far.client().unwrap();
    assert_eq!(there.list(&labels(&[("tempest", "1")])).unwrap().len(), 1);

    // Forgetting the machine ends the stream and the listing here, and
    // leaves the program running there.
    client.remove_machine("box").unwrap();
    assert_eq!(closed.recv_timeout(Duration::from_secs(10)).unwrap(), Value::Null);
    assert!(client.machines().unwrap().is_empty());
    assert!(client.list(&labels(&[("tempest", "1")])).unwrap().is_empty());
    assert_eq!(there.list(&labels(&[("tempest", "1")])).unwrap().len(), 1);
}

#[test]
fn a_machine_that_cannot_be_reached_keeps_its_terminals_for_later() {
    let Some(scratch) = Scratch::start("loss") else {
        return;
    };
    let client = &scratch.client;
    let far = Far::new("loss", &scratch);
    client.add_machine_via(&far.via(), "box", Some(&far.session)).unwrap();
    let state = || client.machines().unwrap().first().map(|machine| machine.state.clone());
    wait_for("the machine connects", || state().as_deref() == Some("connected"));
    let ours = labels(&[("tempest", "1")]);
    let mut params =
        shell("echo far-away; read line; echo \"got $line\"; sleep 60", &[("tempest", "1")]);
    params.on = Some("box".into());
    let terminal = client.run(params).unwrap();
    let (sink, stream, closed) = collector();
    let attachment = client.attach(&terminal.address, 100, 30, 100, sink).unwrap();
    read_until(&stream, "far-away");

    far.reachable(false);
    far.cut();
    wait_for("the machine is seen to be out of reach", || {
        state().as_deref() == Some("unreachable")
    });
    let machine = client.machines().unwrap().remove(0);
    assert!(machine.why.is_some_and(|why| why.contains("cannot reach")));
    // Its terminals are not listed meanwhile, and nothing can be started
    // there: neither means that the program has ended.
    assert!(client.list(&ours).unwrap().is_empty());
    let mut another = shell("true", &[]);
    another.on = Some("box".into());
    let refused = client.run(another).unwrap_err();
    assert_eq!(refused.kind(), Some("unavailable"));
    assert!(!refused.may_be_done(), "{refused}");
    let refused = client.exec(Some("box"), "true", None, Duration::from_secs(5)).unwrap_err();
    assert_eq!(refused.kind(), Some("unavailable"));
    // The stream is not ended either: it waits.
    assert!(closed.try_recv().is_err());

    far.reachable(true);
    assert!(client.connect_machine("box").unwrap().is_connected());
    wait_for("the terminal is listed again", || client.list(&ours).unwrap().len() == 1);
    // The same stream carries on.
    attachment.write(b"hello\n");
    read_until(&stream, "got hello");
}

/// The core has the same kind for this as for a machine that was out of reach
/// before the call, though what was asked may have been done.
#[test]
fn a_call_under_way_when_the_line_is_lost_may_have_been_done() {
    let Some(scratch) = Scratch::start("midway") else {
        return;
    };
    let client = &scratch.client;
    let far = Far::new("midway", &scratch);
    client.add_machine_via(&far.via(), "box", Some(&far.session)).unwrap();
    wait_for("the machine connects", || {
        client.machines().unwrap().first().is_some_and(|machine| machine.is_connected())
    });
    // The line is held, so that the call goes out and no answer comes back.
    let noted = std::fs::read_to_string(far.state.path().join("link.pid")).unwrap();
    let signal = |signal: &str| {
        let sent = std::process::Command::new("kill").args([signal, noted.trim()]).status();
        assert!(sent.unwrap().success());
    };
    signal("-STOP");
    let lost = std::thread::scope(|scope| {
        let call = scope.spawn(|| {
            let mut params = shell("sleep 60", &[]);
            params.on = Some("box".into());
            client.run(params).unwrap_err()
        });
        std::thread::sleep(Duration::from_millis(500));
        far.reachable(false);
        signal("-KILL");
        call.join().unwrap()
    });
    assert_eq!(lost.kind(), Some("unavailable"));
    assert!(lost.may_be_done(), "{lost}");
}

#[test]
fn exec_argv_and_file_read_write_work_on_another_machine() {
    use std::os::unix::fs::PermissionsExt as _;

    let Some(scratch) = Scratch::start("files") else {
        return;
    };
    let client = &scratch.client;
    let far = Far::new("files", &scratch);
    client.add_machine_via(&far.via(), "box", Some(&far.session)).unwrap();
    wait_for("the machine connects", || {
        client
            .machines()
            .unwrap()
            .iter()
            .any(|machine| machine.name == "box" && machine.is_connected())
    });

    // exec_argv passes arguments verbatim without a shell, and feeds stdin.
    let ran = client
        .exec_argv(
            Some("box"),
            &["/bin/sh", "-c", "printf '%s|%s|' \"$1\" \"$2\"; cat", "_", "it's $HOME", "[1]"],
            Some("/tmp"),
            &BTreeMap::new(),
            Some(b"from-stdin"),
            Duration::from_secs(10),
        )
        .unwrap();
    assert!(ran.succeeded());
    assert_eq!(String::from_utf8_lossy(&ran.stdout), "it's $HOME|[1]|from-stdin");

    // file.read and file.write work through symlinks and preserve modes.
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("run.sh");
    let link = dir.path().join("link.sh");
    let empty = dir.path().join("empty.txt");
    let binary = dir.path().join("blob.bin");
    std::fs::write(&script, "old\n").unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::os::unix::fs::symlink(&script, &link).unwrap();
    std::fs::write(&empty, "").unwrap();
    std::fs::write(&binary, [0u8, 1, 2, 0xff]).unwrap();

    let read = client.file_read(Some("box"), &link.to_string_lossy(), None).unwrap();
    assert_eq!(read.text, "old\n");
    assert!(!read.is_truncated());

    let read_empty = client.file_read(Some("box"), &empty.to_string_lossy(), None).unwrap();
    assert_eq!(read_empty.text, "");
    assert!(!read_empty.is_truncated());

    assert_eq!(
        client.file_read(Some("box"), &binary.to_string_lossy(), None).unwrap_err().kind(),
        Some("not_text")
    );
    assert_eq!(
        client
            .file_read(Some("box"), &dir.path().join("missing").to_string_lossy(), None)
            .unwrap_err()
            .kind(),
        Some("not_found")
    );

    let written =
        client.file_write(Some("box"), &link.to_string_lossy(), None, b"new\nline2\n").unwrap();
    assert_eq!(written, 10);
    assert!(link.symlink_metadata().unwrap().file_type().is_symlink());
    assert_eq!(std::fs::read_to_string(&script).unwrap(), "new\nline2\n");
    assert_eq!(script.metadata().unwrap().permissions().mode() & 0o777, 0o755);
}

#[test]
fn a_machine_with_a_shell_of_its_own_is_not_taken_for_a_windows_one() {
    let Some(scratch) = Scratch::start("posix") else { return };
    let far = Far::new("posix", &scratch);
    let client = &scratch.client;
    client.add_machine_via(&far.via(), "box", Some(&far.session)).unwrap();
    wait_for("the machine connects", || {
        client.machines().unwrap().iter().any(|machine| machine.is_connected())
    });

    // What cannot be started is what is said, not that Windows lacks it.
    for client in [client.clone(), client.posix_only()] {
        let none = BTreeMap::new();
        let within = Duration::from_secs(10);
        let argv = ["/bin/sh", "-c", ":"];
        let nowhere = client
            .exec_argv(Some("box"), &argv, Some("/no/such/folder"), &none, None, within)
            .unwrap_err();
        assert_eq!(nowhere.kind(), Some("spawn_failed"), "{nowhere}");
        assert!(nowhere.to_string().contains("/no/such/folder"), "{nowhere}");
        assert!(
            client.exec_argv(Some("box"), &argv, None, &none, None, within).unwrap().succeeded()
        );
    }
    assert_eq!(client.windows_machine("box").unwrap(), None);
    assert_eq!(client.known_windows("box"), None);
    let unknown = client.windows_machine("nobody").unwrap_err();
    assert_eq!(unknown.kind(), Some("machine_unknown"), "{unknown}");
}

/// Listing a host's worktrees goes by what was said before one of them hung.
#[test]
fn what_a_program_printed_before_it_ran_out_of_time_is_told() {
    let Some(scratch) = Scratch::start("cut-off") else {
        return;
    };
    let argv = ["/bin/sh", "-c", "echo one; { sleep 30; echo never; } & echo two; wait"];
    let within = Duration::from_secs(1);
    let started = Instant::now();
    let out = scratch.client.exec_argv(None, &argv, None, &Default::default(), None, within);
    let out = out.unwrap();
    assert!(out.timed_out);
    // Not once what still runs in the background has ended.
    assert!(started.elapsed() < Duration::from_secs(10), "{:?}", started.elapsed());
    assert_eq!(out.stdout, b"one\ntwo\n");
}

#[test]
fn doc_get_set_and_subscribe_round_trip_on_remote_machine() {
    // Older ones also tell a subscriber of documents it did not ask for.
    if skipped_for_old_hc([0, 1, 22]) {
        return;
    }
    let Some(scratch) = Scratch::start("doc-remote") else {
        return;
    };
    let far = Far::new("doc-far", &scratch);
    let client = &scratch.client;
    client.add_machine_via(&far.via(), "box", Some(&far.session)).unwrap();
    wait_for("the machine connects", || {
        client.machines().unwrap().iter().any(|m| m.name == "box" && m.is_connected())
    });

    // Subscribe to doc updates on the remote core (as a host agent CLI would).
    let far_client = far.client().expect("far core client");
    let (tx, rx) = mpsc::channel();
    far_client.subscribe_docs(&["tempest-brp-*"], move |notice| drop(tx.send(notice))).unwrap();

    // Remote agent writes request doc; Mac reads and clears it via `on: Some("box")`.
    let req_ver = far_client
        .doc_set(
            None,
            "tempest-brq-0123456789abcdef",
            serde_json::json!({ "method": "browser.forwards" }),
            0,
        )
        .unwrap();
    assert_eq!(req_ver, 1);
    let (val, ver) = client.doc_get(Some("box"), "tempest-brq-0123456789abcdef").unwrap();
    assert_eq!(ver, 1);
    assert_eq!(val["method"], "browser.forwards");
    client.doc_set(Some("box"), "tempest-brq-0123456789abcdef", Value::Null, ver).unwrap();

    // Mac writes response doc onto `box`; remote subscriber receives a push `doc` event.
    let resp_ver = client
        .doc_set(Some("box"), "tempest-brp-0123456789abcdef", serde_json::json!({ "ok": true }), 0)
        .unwrap();
    assert_eq!(resp_ver, 1);

    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(left).expect("expected remote doc event") {
            HcNotice::Event(ev) if ev.kind == "doc" => {
                assert_eq!(ev.data["name"], "tempest-brp-0123456789abcdef");
                assert_eq!(ev.data["version"], 1);
                break;
            }
            _ => {}
        }
    }
    let (reply, rver) = far_client.doc_get(None, "tempest-brp-0123456789abcdef").unwrap();
    assert_eq!(reply["ok"], true);
    assert_eq!(rver, 1);
}

#[test]
fn a_scratch_core_is_stopped_when_its_test_panics() {
    let Some(hc) = find_hc(&std::env::var("PATH").unwrap_or_default()) else {
        return;
    };
    let state = tempfile::Builder::new().prefix("hp").tempdir_in("/tmp").unwrap();
    let session = format!("t3-panic-{}", std::process::id());
    let panicked = std::panic::catch_unwind(|| {
        let core = ScratchCore::start(&hc, &session, state.path()).unwrap();
        core.connect().unwrap();
        std::panic::panic_any(core.socket());
    });
    let socket = panicked.unwrap_err().downcast::<std::path::PathBuf>().unwrap();
    assert!(HcClient::connect_socket(&socket).is_err(), "the core outlived its test");
}

#[test]
fn a_far_core_stays_stopped_once_its_guard_is_dropped() {
    let Some(scratch) = Scratch::start("farstop") else {
        return;
    };
    let client = &scratch.client;
    let far = Far::new("farstop", &scratch);
    client.add_machine_via(&far.via(), "box", Some(&far.session)).unwrap();
    wait_for("the machine connects", || {
        client
            .machines()
            .unwrap()
            .iter()
            .any(|machine| machine.name == "box" && machine.is_connected())
    });
    let socket = far.core.socket();
    // The far core's directory outlives its guard, so a far core started
    // again would be found.
    let Far { core, state: _state, .. } = far;
    drop(core);
    // Stopped while the local core still ran, the far core would be started
    // again by the local core reconnecting to it.
    std::thread::sleep(Duration::from_millis(1500));
    assert!(HcClient::connect_socket(&socket).is_err(), "the far core was started again");
}

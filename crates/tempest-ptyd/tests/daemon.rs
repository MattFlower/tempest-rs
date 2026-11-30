//! Starts real daemons against scratch directories and talks to them over
//! their sockets, as the app does.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tempest_proto::frame::{self, Frame, FrameDecoder};
use tempest_proto::message::{
    DisconnectPolicy, Event, Message, Request, RequestEnvelope, Response,
};
use tempest_proto::paths::{DaemonInfo, DaemonPaths, daemon_paths, is_pid_alive};
use tempest_ptyd::server::{Daemon, DaemonOptions};

const BUILD: &str = "p1-test";

/// A daemon in its own scratch directory.
struct Fixture {
    _scratch: tempfile::TempDir,
    dir: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        // Short, so the socket paths fit; canonical, because /tmp is a link.
        let scratch = tempfile::Builder::new()
            .prefix("ptyd")
            .tempdir_in("/tmp")
            .unwrap();
        let dir = scratch.path().canonicalize().unwrap().join("d");
        Self {
            _scratch: scratch,
            dir,
        }
    }

    fn daemon(&self, idle_exit: Duration) -> Daemon {
        let options = DaemonOptions {
            dir: self.dir.clone(),
            build: BUILD.into(),
            idle_exit,
            on_stopped: None,
        };
        Daemon::new(options).unwrap()
    }

    fn start(&self) -> Daemon {
        let daemon = self.daemon(Duration::from_secs(30));
        assert!(daemon.start().unwrap());
        daemon
    }

    fn paths(&self) -> DaemonPaths {
        daemon_paths(&self.dir, BUILD)
    }

    fn info(&self) -> DaemonInfo {
        serde_json::from_slice(&std::fs::read(self.paths().info_path).unwrap()).unwrap()
    }

    fn client(&self, policy: DisconnectPolicy) -> Client {
        let mut client = Client::connect(&self.paths().socket_path);
        let response = client.hello(&self.info().token, Some(policy));
        assert!(response.ok, "{response:?}");
        client
    }
}

struct Client {
    stream: UnixStream,
    decoder: FrameDecoder,
    /// Frames received while waiting for something else.
    backlog: Vec<Frame>,
    next_rid: u32,
}

impl Client {
    fn connect(socket: &Path) -> Self {
        let stream = UnixStream::connect(socket).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_millis(50)))
            .unwrap();
        Self {
            stream,
            decoder: FrameDecoder::default(),
            backlog: Vec::new(),
            next_rid: 0,
        }
    }

    /// Read whatever has arrived. False once the daemon has hung up.
    fn pump(&mut self) -> bool {
        let mut buffer = [0u8; 64 * 1024];
        match self.stream.read(&mut buffer) {
            Ok(0) => false,
            Ok(count) => {
                self.backlog
                    .extend(self.decoder.push(&buffer[..count]).unwrap());
                true
            }
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                true
            }
            Err(_) => false,
        }
    }

    /// Wait for a frame the picker accepts, and take it out of the backlog.
    fn wait<T>(&mut self, what: &str, mut pick: impl FnMut(&Frame) -> Option<T>) -> T {
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            if let Some(index) = self.backlog.iter().position(|frame| pick(frame).is_some()) {
                let frame = self.backlog.remove(index);
                return pick(&frame).unwrap();
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {what}; have {:?}",
                self.backlog
            );
            assert!(self.pump(), "daemon hung up while waiting for {what}");
        }
    }

    fn send(&mut self, request: Request) -> u32 {
        self.next_rid += 1;
        let envelope = RequestEnvelope::new(Some(self.next_rid), request);
        self.stream
            .write_all(&frame::encode_json(&envelope))
            .unwrap();
        self.next_rid
    }

    fn request(&mut self, request: Request) -> Response {
        let rid = self.send(request);
        self.wait("a response", |frame| match frame {
            Frame::Json(value) => match Message::from_value(value.clone()) {
                Some(Message::Response(response)) if response.rid == rid => Some(response),
                _ => None,
            },
            _ => None,
        })
    }

    fn hello(&mut self, token: &str, policy: Option<DisconnectPolicy>) -> Response {
        self.request(Request::Hello {
            protocol: 1,
            token: token.to_owned(),
            client: None,
            on_disconnect: policy,
        })
    }

    fn spawn(&mut self, id: &str, script: &str) -> Response {
        self.request(Request::Spawn {
            id: id.to_owned(),
            command: vec!["/bin/sh".into(), "-c".into(), script.into()],
            cwd: "/tmp".into(),
            env: BTreeMap::from([("PATH".to_owned(), "/usr/bin:/bin".to_owned())]),
            cols: 80,
            rows: 24,
            meta: Some(json!({ "kind": "shell", "label": "Shell", "workspacePath": "/ws" })),
        })
    }

    fn input(&mut self, id: &str, text: &str) {
        self.stream
            .write_all(&frame::encode_input(id, text.as_bytes()))
            .unwrap();
    }

    /// Collect a terminal's output until it contains `needle`. Returns the
    /// text and the sequence numbers seen.
    fn output_until(&mut self, id: &str, needle: &str) -> (String, Vec<u32>) {
        let mut text = String::new();
        let mut seqs = Vec::new();
        while !text.contains(needle) {
            let (seq, data) = self.wait(
                &format!("output containing {needle:?} (have {text:?})"),
                |frame| match frame {
                    Frame::Output {
                        id: from,
                        seq,
                        data,
                    } if from == id => Some((*seq, data.clone())),
                    _ => None,
                },
            );
            seqs.push(seq);
            text.push_str(&String::from_utf8_lossy(&data));
        }
        (text, seqs)
    }

    fn exit_of(&mut self, id: &str) -> i32 {
        self.wait("an exit event", |frame| match frame {
            Frame::Json(value) => match Message::from_value(value.clone()) {
                Some(Message::Event(Event::Exit { id: from, code })) if from == id => Some(code),
                _ => None,
            },
            _ => None,
        })
    }

    fn hook_event(&mut self) -> (u64, String) {
        self.wait("a hook event", |frame| match frame {
            Frame::Json(value) => match Message::from_value(value.clone()) {
                Some(Message::Event(Event::Hook { n, payload })) => Some((n, payload)),
                _ => None,
            },
            _ => None,
        })
    }

    /// Wait for the hook event with this number, skipping earlier ones
    /// that were still on their way when this client connected.
    fn hook_numbered(&mut self, wanted: u64) -> String {
        loop {
            let (n, payload) = self.hook_event();
            if n == wanted {
                return payload;
            }
            assert!(
                n < wanted,
                "hook event {n} arrived while waiting for {wanted}"
            );
        }
    }

    fn terminal_ids(&mut self) -> Vec<String> {
        let response = self.request(Request::List);
        response.fields["terminals"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["id"].as_str().unwrap().to_owned())
            .collect()
    }
}

fn until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(8);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn send_hook(fixture: &Fixture, payload: &Value) {
    let mut stream = UnixStream::connect(fixture.paths().hook_socket_path).unwrap();
    stream.write_all(payload.to_string().as_bytes()).unwrap();
}

#[test]
fn relays_ordered_output_and_input_and_reports_pid_and_exit() {
    let fixture = Fixture::new();
    let _daemon = fixture.start();
    let mut client = fixture.client(DisconnectPolicy::Kill);

    let spawned = client.spawn("t1", "echo ready; read line; echo \"got $line\"; exit 4");
    assert!(spawned.ok);
    let pid = spawned.fields["pid"].as_u64().unwrap() as u32;
    assert!(is_pid_alive(pid));

    let (_, first) = client.output_until("t1", "ready");
    client.input("t1", "hello\n");
    let (text, second) = client.output_until("t1", "got hello");
    assert!(text.contains("got hello"));
    let seqs: Vec<u32> = first.into_iter().chain(second).collect();
    assert_eq!(
        seqs,
        (1..=seqs.len() as u32).collect::<Vec<_>>(),
        "numbered from one without gaps"
    );

    assert_eq!(client.exit_of("t1"), 4);
    assert!(client.terminal_ids().is_empty());

    // Attaching after the exit still gives the final output and the code.
    let rid = client.send(Request::Attach { id: "t1".into() });
    let replay = client.wait("the replay", |frame| match frame {
        Frame::Replay {
            rid: for_rid, data, ..
        } if *for_rid == rid => Some(data.clone()),
        _ => None,
    });
    assert!(String::from_utf8_lossy(&replay).contains("got hello"));
    let attached = client.wait("the attach response", |frame| match frame {
        Frame::Json(value) if value["rid"] == rid => Some(value.clone()),
        _ => None,
    });
    assert_eq!(
        (attached["running"].clone(), attached["exitCode"].clone()),
        (json!(false), json!(4))
    );

    let missing = client.request(Request::Attach { id: "never".into() });
    assert_eq!(
        missing.error.as_deref(),
        Some("Terminal never is not running")
    );
    let duplicate_free = client.spawn("t2", "sleep 30");
    assert!(duplicate_free.ok);
    assert_eq!(
        client.spawn("t2", "sleep 30").error.as_deref(),
        Some("Terminal t2 already exists")
    );
}

#[test]
fn resizes_and_kills_a_terminal() {
    let fixture = Fixture::new();
    let _daemon = fixture.start();
    let mut client = fixture.client(DisconnectPolicy::Kill);
    assert!(
        client
            .spawn(
                "t1",
                "trap 'stty size' WINCH; echo ready; while :; do sleep 0.1; done"
            )
            .ok
    );
    client.output_until("t1", "ready");

    assert!(
        client
            .request(Request::Resize {
                id: "t1".into(),
                cols: 132,
                rows: 50
            })
            .ok
    );
    client.output_until("t1", "50 132");
    let listed = client.request(Request::List);
    let terminal = &listed.fields["terminals"][0];
    assert_eq!(
        (terminal["cols"].clone(), terminal["rows"].clone()),
        (json!(132), json!(50))
    );
    assert_eq!(terminal["meta"]["workspacePath"], "/ws");
    assert!(!terminal["startedAt"].as_str().unwrap().is_empty());

    assert!(
        client
            .request(Request::SetMeta {
                id: "t1".into(),
                meta: json!({ "label": "Renamed" })
            })
            .ok
    );
    assert!(
        !client
            .request(Request::SetMeta {
                id: "nope".into(),
                meta: json!({})
            })
            .ok
    );
    assert_eq!(
        client.request(Request::List).fields["terminals"][0]["meta"]["label"],
        "Renamed"
    );

    assert!(client.request(Request::Kill { id: "t1".into() }).ok);
    client.exit_of("t1");
    assert!(client.terminal_ids().is_empty());
}

#[test]
fn with_the_kill_policy_losing_the_client_stops_everything_and_the_idle_daemon_exits() {
    let fixture = Fixture::new();
    let daemon = fixture.daemon(Duration::from_millis(200));
    assert!(daemon.start().unwrap());
    let mut client = fixture.client(DisconnectPolicy::Kill);
    let pid = client.spawn("t1", "sleep 60").fields["pid"]
        .as_u64()
        .unwrap() as u32;
    drop(client);

    until("the terminal to stop", || !is_pid_alive(pid));
    until("the daemon to exit", || daemon.is_stopped());
    let paths = fixture.paths();
    for file in [
        &paths.socket_path,
        &paths.hook_socket_path,
        &paths.info_path,
        &paths.lock_path,
    ] {
        assert!(!file.exists(), "{} was left behind", file.display());
    }
}

#[test]
fn with_the_keep_policy_terminals_outlive_the_client_and_a_new_one_picks_them_up() {
    let fixture = Fixture::new();
    let daemon = fixture.daemon(Duration::from_millis(200));
    assert!(daemon.start().unwrap());
    let mut first = fixture.client(DisconnectPolicy::Keep);
    let pid = first
        .spawn(
            "t1",
            "echo before; read line; echo \"after $line\"; sleep 60",
        )
        .fields["pid"]
        .as_u64()
        .unwrap() as u32;
    first.output_until("t1", "before");
    drop(first);

    // Longer than the idle limit: a daemon holding a terminal is not idle.
    std::thread::sleep(Duration::from_millis(600));
    assert!(is_pid_alive(pid) && !daemon.is_stopped());

    let mut second = Client::connect(&fixture.paths().socket_path);
    let hello = second.hello(&fixture.info().token, Some(DisconnectPolicy::Keep));
    assert_eq!(hello.fields["protocol"], 1);
    assert_eq!(hello.fields["terminals"][0]["id"], "t1");
    assert_eq!(hello.fields["terminals"][0]["pid"], pid);

    let rid = second.send(Request::Attach { id: "t1".into() });
    let (replay_seq, replay) = second.wait("the replay", |frame| match frame {
        Frame::Replay {
            rid: for_rid,
            seq,
            data,
        } if *for_rid == rid => Some((*seq, data.clone())),
        _ => None,
    });
    assert!(String::from_utf8_lossy(&replay).contains("before"));
    let attached = second.wait("the attach response", |frame| match frame {
        Frame::Json(value) if value["rid"] == rid => Some(value.clone()),
        _ => None,
    });
    assert_eq!(attached["running"], true);
    assert_eq!(attached["seq"], replay_seq);
    assert_eq!(attached["truncated"], false);

    // Output continues exactly where the replay left off.
    second.input("t1", "reattached\n");
    let (text, seqs) = second.output_until("t1", "after reattached");
    assert!(text.contains("after reattached"));
    assert_eq!(seqs[0], replay_seq + 1);

    assert!(second.request(Request::Kill { id: "t1".into() }).ok);
    second.exit_of("t1");
}

#[test]
fn a_truncated_ring_is_replayed_with_the_modes_that_left_it() {
    let fixture = Fixture::new();
    let _daemon = fixture.start();
    let mut client = fixture.client(DisconnectPolicy::Kill);
    // Set modes, then print well over the ring's megabyte.
    let script = "printf '\\033[?1049h\\033[?2004h\\033[>1u'; \
                  i=0; while [ $i -lt 400 ]; do printf '%04096d' 0; i=$((i+1)); done; \
                  printf 'END-OF-FLOOD'; sleep 60";
    assert!(client.spawn("t1", script).ok);
    client.output_until("t1", "END-OF-FLOOD");

    let rid = client.send(Request::Attach { id: "t1".into() });
    let replay = client.wait("the replay", |frame| match frame {
        Frame::Replay {
            rid: for_rid, data, ..
        } if *for_rid == rid => Some(data.clone()),
        _ => None,
    });
    let attached = client.wait("the attach response", |frame| match frame {
        Frame::Json(value) if value["rid"] == rid => Some(value.clone()),
        _ => None,
    });
    assert_eq!(
        (attached["truncated"].clone(), attached["altScreen"].clone()),
        (json!(true), json!(true))
    );
    assert!(
        replay.starts_with(b"\x1b[?1049h\x1b[?2004h\x1b[>1u"),
        "{:?}",
        &replay[..40]
    );
    assert!(replay.ends_with(b"END-OF-FLOOD"));
    assert!(replay.len() <= 1024 * 1024 + 64);
}

#[test]
fn shutdown_also_stops_background_children_of_a_terminal() {
    let fixture = Fixture::new();
    let daemon = fixture.start();
    let mut client = fixture.client(DisconnectPolicy::Keep);
    let marker = fixture.dir.join("child.pid");
    // A child that ignores the hang-up its terminal gets.
    let script = format!(
        "(trap '' HUP; echo $$ > /dev/null; sh -c 'echo $$ > {}; trap \"\" HUP; sleep 60') & echo started; sleep 60",
        marker.display()
    );
    assert!(client.spawn("t1", &script).ok);
    client.output_until("t1", "started");
    until("the child to record its pid", || {
        marker.exists() && std::fs::read_to_string(&marker).is_ok_and(|s| !s.trim().is_empty())
    });
    let child: u32 = std::fs::read_to_string(&marker)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(is_pid_alive(child));

    let response = client.request(Request::Shutdown { kill_all: true });
    assert_eq!(response.fields["remaining"], 0);
    until("the background child to die", || !is_pid_alive(child));
    until("the daemon to stop", || daemon.is_stopped());
}

#[test]
fn shutdown_without_kill_leaves_running_terminals_alone() {
    let fixture = Fixture::new();
    let daemon = fixture.start();
    let mut client = fixture.client(DisconnectPolicy::Keep);
    assert!(client.spawn("t1", "sleep 60").ok);
    assert_eq!(
        client.request(Request::Shutdown { kill_all: false }).fields["remaining"],
        1
    );
    assert!(!daemon.is_stopped());
    client.request(Request::Kill { id: "t1".into() });
    client.exit_of("t1");
    assert_eq!(
        client.request(Request::Shutdown { kill_all: false }).fields["remaining"],
        0
    );
    until("the daemon to stop", || daemon.is_stopped());
}

#[test]
fn hook_events_are_relayed_live_and_journaled_for_a_client_that_arrives_later() {
    let fixture = Fixture::new();
    let _daemon = fixture.start();

    // Nobody is connected: the hook is accepted at once and kept.
    send_hook(&fixture, &json!({ "pid": 100, "eventType": "user_prompt" }));
    until("the hook socket to be read", || {
        let mut probe = fixture.client(DisconnectPolicy::Keep);
        probe.request(Request::Hooks { after: None }).fields["last"] == 1
    });

    let mut client = fixture.client(DisconnectPolicy::Keep);
    let journal = client.request(Request::Hooks { after: None });
    let events = journal.fields["events"].as_array().unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["n"], 1);
    assert!(
        events[0]["payload"]
            .as_str()
            .unwrap()
            .contains("user_prompt")
    );

    // Now an app is listening: the next one arrives live, numbered on.
    send_hook(&fixture, &json!({ "pid": 100, "eventType": "stop" }));
    assert!(client.hook_numbered(2).contains("stop"));

    // Not JSON, or too large: dropped without a number.
    let mut junk = UnixStream::connect(fixture.paths().hook_socket_path).unwrap();
    junk.write_all(b"not json").unwrap();
    drop(junk);
    send_hook(&fixture, &json!({ "pid": 100, "eventType": "after-junk" }));
    assert!(client.hook_numbered(3).contains("after-junk"));
    assert_eq!(
        client.request(Request::Hooks { after: Some(2) }).fields["events"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn replayed_hook_events_are_news_once_flag_lost_history_and_include_notes() {
    let fixture = Fixture::new();
    let _daemon = fixture.start();
    let attended = |client: &mut Client| -> Vec<(u64, bool, bool)> {
        client.request(Request::Hooks { after: None }).fields["events"]
            .as_array()
            .unwrap()
            .iter()
            .map(|event| {
                (
                    event["n"].as_u64().unwrap(),
                    event["attended"] == true,
                    event.get("historyLost").is_some(),
                )
            })
            .collect()
    };

    // An event with no app listening is unattended: news for whoever comes.
    send_hook(&fixture, &json!({ "pid": 7, "eventType": "stop" }));
    until("the event to be journaled", || {
        let mut probe = Client::connect(&fixture.paths().socket_path);
        probe.hello(&fixture.info().token, None);
        // A plain list does not mark the probe as showing hooks.
        probe.request(Request::List).ok && fixture.paths().hook_socket_path.exists()
    });
    std::thread::sleep(Duration::from_millis(200));
    let mut first = fixture.client(DisconnectPolicy::Keep);
    // Asking for the journal marks this client as one that shows hooks.
    assert_eq!(attended(&mut first), [(1, false, false)]);

    // While it listens, events are attended as they happen.
    send_hook(&fixture, &json!({ "pid": 7, "eventType": "user_prompt" }));
    first.hook_numbered(2);
    assert_eq!(attended(&mut first), [(1, false, false), (2, true, false)]);

    // Only once the app confirms does the first event become history.
    assert!(first.request(Request::HooksSeen { up_to: 1 }).ok);
    assert_eq!(attended(&mut first), [(1, true, false), (2, true, false)]);

    // The app's own note joins the journal in order.
    assert!(
        first
            .request(Request::HookNote {
                payload: json!({ "pid": 7, "eventType": "tempest_input_response" }).to_string()
            })
            .ok
    );
    assert!(first.hook_numbered(3).contains("tempest_input_response"));

    // More events than are kept per process: the oldest go, and the rest say so.
    for index in 0..205 {
        assert!(
            first
                .request(Request::HookNote {
                    payload: json!({ "pid": 9, "i": index }).to_string()
                })
                .ok
        );
    }
    let events = attended(&mut first);
    let of_pid_9: Vec<&(u64, bool, bool)> = events.iter().filter(|(n, _, _)| *n > 3).collect();
    assert_eq!(of_pid_9.len(), 200);
    assert!(of_pid_9.iter().all(|(_, _, history_lost)| *history_lost));
    assert!(
        events
            .iter()
            .filter(|(n, _, _)| *n <= 3)
            .all(|(_, _, history_lost)| !history_lost)
    );
}

#[test]
fn an_agents_hook_history_goes_when_its_terminal_exits() {
    let fixture = Fixture::new();
    let _daemon = fixture.start();
    let mut client = fixture.client(DisconnectPolicy::Kill);
    let pid = client.spawn("t1", "read line").fields["pid"]
        .as_u64()
        .unwrap();
    client.request(Request::Hooks { after: None });
    client.request(Request::HookNote {
        payload: json!({ "pid": pid, "eventType": "stop" }).to_string(),
    });
    client.request(Request::HookNote {
        payload: json!({ "pid": 4242, "eventType": "stop" }).to_string(),
    });
    assert_eq!(
        client.request(Request::Hooks { after: None }).fields["events"]
            .as_array()
            .unwrap()
            .len(),
        2
    );

    client.input("t1", "\n");
    client.exit_of("t1");
    let left = client.request(Request::Hooks { after: None });
    let events = left.fields["events"].as_array().unwrap();
    assert_eq!(events.len(), 1);
    assert!(events[0]["payload"].as_str().unwrap().contains("4242"));
}

#[test]
fn rejects_a_wrong_token_and_anything_before_hello() {
    let fixture = Fixture::new();
    let _daemon = fixture.start();

    let mut wrong = Client::connect(&fixture.paths().socket_path);
    let refused = wrong.hello("not-the-token", None);
    assert_eq!(
        (refused.ok, refused.error.as_deref()),
        (false, Some("unauthorized"))
    );
    until("the daemon to hang up", || !wrong.pump());

    let mut silent = Client::connect(&fixture.paths().socket_path);
    let refused = silent.request(Request::List);
    assert_eq!(
        (refused.ok, refused.error.as_deref()),
        (false, Some("unauthorized"))
    );
    until("the daemon to hang up", || !silent.pump());

    // Input from a client that never authenticated goes nowhere.
    let mut authed = fixture.client(DisconnectPolicy::Kill);
    assert!(authed.spawn("t1", "cat").ok);
    let mut intruder = Client::connect(&fixture.paths().socket_path);
    intruder.input("t1", "injected\n");
    std::thread::sleep(Duration::from_millis(200));
    authed.input("t1", "legitimate\n");
    let (text, _) = authed.output_until("t1", "legitimate");
    assert!(!text.contains("injected"));

    let unknown = {
        authed
            .stream
            .write_all(&frame::encode_json(
                &json!({ "t": "req", "rid": 900, "op": "teleport" }),
            ))
            .unwrap();
        authed.wait("the refusal", |frame| match frame {
            Frame::Json(value) if value["rid"] == 900 => Some(value.clone()),
            _ => None,
        })
    };
    assert_eq!(
        (unknown["ok"].clone(), unknown["error"].clone()),
        (json!(false), json!("unknown op teleport"))
    );
}

#[test]
fn only_one_daemon_serves_a_directory_and_build() {
    let fixture = Fixture::new();
    let first = fixture.start();
    let second = fixture.daemon(Duration::from_secs(30));
    assert!(!second.start().unwrap());
    // The loser leaves the winner's files alone.
    second.stop();
    assert!(fixture.paths().info_path.exists());
    assert!(
        fixture
            .client(DisconnectPolicy::Keep)
            .request(Request::List)
            .ok
    );
    first.stop();
    assert!(!fixture.paths().lock_path.exists());
}

#[test]
fn a_stale_lock_from_a_dead_daemon_is_taken_over() {
    let fixture = Fixture::new();
    std::fs::create_dir_all(&fixture.dir).unwrap();
    // A pid that is certainly not running.
    std::fs::write(fixture.paths().lock_path, "999999").unwrap();
    std::fs::write(fixture.paths().socket_path, "left over, not a socket").unwrap();
    let daemon = fixture.start();
    assert_eq!(
        std::fs::read_to_string(fixture.paths().lock_path).unwrap(),
        std::process::id().to_string()
    );
    assert!(
        fixture
            .client(DisconnectPolicy::Keep)
            .request(Request::List)
            .ok
    );
    daemon.stop();
}

#[test]
fn a_daemon_whose_lock_was_taken_over_leaves_the_new_owners_files_alone() {
    let fixture = Fixture::new();
    let daemon = fixture.start();
    // Another daemon judged this one dead and took the lock.
    std::fs::write(fixture.paths().lock_path, "12345").unwrap();
    daemon.stop();
    assert!(fixture.paths().lock_path.exists());
    assert!(fixture.paths().info_path.exists());
}

/// What any future Tempest relies on to list and stop this daemon, spelled
/// out byte by byte with no help from this version's own types.
#[test]
fn the_frozen_core() {
    let fixture = Fixture::new();
    let daemon = fixture.start();

    // On disk: ptyd-<build>.json with pid, token and socketPath, private.
    let info_path = fixture.dir.join(format!("ptyd-{BUILD}.json"));
    let info: Value = serde_json::from_slice(&std::fs::read(&info_path).unwrap()).unwrap();
    assert_eq!(info["pid"], std::process::id());
    let token = info["token"].as_str().unwrap().to_owned();
    let socket = info["socketPath"].as_str().unwrap().to_owned();
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(
        info_path.metadata().unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(
        Path::new(&socket).metadata().unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(
        fixture.dir.metadata().unwrap().permissions().mode() & 0o777,
        0o700
    );

    fn send(stream: &mut UnixStream, message: Value) {
        let body = message.to_string().into_bytes();
        let mut frame = ((body.len() + 1) as u32).to_be_bytes().to_vec();
        frame.push(1); // FRAME_JSON
        frame.extend(body);
        stream.write_all(&frame).unwrap();
    }
    fn receive(stream: &mut UnixStream, rid: u64) -> Value {
        loop {
            let mut header = [0u8; 5];
            stream.read_exact(&mut header).unwrap();
            let length = u32::from_be_bytes(header[..4].try_into().unwrap()) as usize;
            let mut payload = vec![0u8; length - 1];
            stream.read_exact(&mut payload).unwrap();
            if header[4] != 1 {
                continue;
            }
            let message: Value = serde_json::from_slice(&payload).unwrap();
            if message["t"] == "res" && message["rid"] == rid {
                return message;
            }
        }
    }

    let mut stream = UnixStream::connect(&socket).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(8)))
        .unwrap();
    send(
        &mut stream,
        json!({ "t": "req", "rid": 1, "op": "hello", "protocol": 99, "token": token }),
    );
    let hello = receive(&mut stream, 1);
    assert_eq!(hello["ok"], true);
    assert!(hello["protocol"].is_number());
    assert!(hello["terminals"].is_array());

    // A terminal started by this version, as a future one would see it.
    let mut helper = fixture.client(DisconnectPolicy::Keep);
    assert!(helper.spawn("frozen", "sleep 60").ok);
    send(&mut stream, json!({ "t": "req", "rid": 2, "op": "list" }));
    let listed = receive(&mut stream, 2);
    let terminal = &listed["terminals"][0];
    assert_eq!(terminal["id"], "frozen");
    assert!(terminal["pid"].is_number());
    assert!(terminal["startedAt"].is_string());
    assert_eq!(terminal["meta"]["kind"], "shell");
    assert_eq!(terminal["meta"]["label"], "Shell");
    assert_eq!(terminal["meta"]["workspacePath"], "/ws");

    send(
        &mut stream,
        json!({ "t": "req", "rid": 3, "op": "kill", "id": "frozen" }),
    );
    assert_eq!(receive(&mut stream, 3)["ok"], true);
    helper.exit_of("frozen");

    send(
        &mut stream,
        json!({ "t": "req", "rid": 4, "op": "shutdown", "killAll": true }),
    );
    let shutdown = receive(&mut stream, 4);
    assert_eq!(
        (shutdown["ok"].clone(), shutdown["remaining"].clone()),
        (json!(true), json!(0))
    );
    until("the daemon to stop", || daemon.is_stopped());
    assert!(!info_path.exists());
}

/// The real binary: it starts, publishes its info file, ignores a hang-up,
/// and on SIGTERM stops its terminals and removes its files.
#[test]
fn the_binary_runs_as_a_process() {
    let fixture = Fixture::new();
    let mut process = std::process::Command::new(env!("CARGO_BIN_EXE_tempest-ptyd"))
        .args([
            "--dir",
            fixture.dir.to_str().unwrap(),
            "--build",
            BUILD,
            "--idle-ms",
            "60000",
        ])
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let paths = fixture.paths();
    until("the daemon to publish its info file", || {
        paths.info_path.exists()
    });
    assert_eq!(fixture.info().pid, process.id());

    let mut client = fixture.client(DisconnectPolicy::Keep);
    let pid = client.spawn("t1", "sleep 60").fields["pid"]
        .as_u64()
        .unwrap() as u32;

    // SAFETY: signalling a child process we own.
    unsafe { libc::kill(process.id() as i32, libc::SIGHUP) };
    std::thread::sleep(Duration::from_millis(200));
    assert!(
        client.request(Request::List).ok,
        "a hang-up does not end the daemon"
    );

    unsafe { libc::kill(process.id() as i32, libc::SIGTERM) };
    assert!(process.wait().unwrap().success());
    assert!(!is_pid_alive(pid));
    assert!(!paths.info_path.exists() && !paths.lock_path.exists());

    let missing_args = std::process::Command::new(env!("CARGO_BIN_EXE_tempest-ptyd"))
        .output()
        .unwrap();
    assert_eq!(missing_args.status.code(), Some(2));
}

//! Sessions left running by the Tempest before this one.
//!
//! Tempest 0.26 kept terminals and agents in a daemon of its own
//! (`tempest-ptyd`, run by Bun) that outlives the app. This Tempest keeps
//! them in herdr-core and cannot show those, so at the first launch after
//! the update they would run on unseen. Here they are found and stopped,
//! through the part of that daemon's protocol it promised never to change
//! (tempest2's `src/daemon/protocol.ts`, "frozen core"): the frame layout,
//! `hello`, `list` and `shutdown`, and the info file's `pid`, `token` and
//! `socketPath`.

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Value, json};

use crate::config::Paths;

const FRAME_JSON: u8 = 1;
const PROTOCOL: u64 = 1;
/// More than any answer to `list` should be; a guard against nonsense.
const MAX_FRAME: usize = 32 * 1024 * 1024;

/// One program a daemon is keeping.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PreviousSession {
    pub id: String,
    /// `claude`, `shell` and so on; `terminal` when the daemon does not say.
    pub kind: String,
    pub workspace: Option<String>,
}

/// A daemon that answers, and what it keeps.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PreviousDaemon {
    /// Its info file: `daemon/<channel>/ptyd-<build>.json`.
    pub info: PathBuf,
    pub sessions: Vec<PreviousSession>,
}

#[derive(Debug, thiserror::Error)]
pub enum PreviousError {
    #[error("{0}")]
    Io(#[from] std::io::Error),
    #[error("the daemon's answer could not be read")]
    Malformed,
    #[error("the daemon refused: {0}")]
    Refused(String),
}

struct Connection {
    stream: UnixStream,
    next: u64,
}

impl Connection {
    /// Connect and say hello. `keep`: our going away again must not end
    /// what the daemon holds.
    fn open(info: &Path, within: Duration) -> Result<Connection, PreviousError> {
        let raw = std::fs::read(info)?;
        let described: Value =
            serde_json::from_slice(&raw).map_err(|_| PreviousError::Malformed)?;
        let socket = described["socketPath"].as_str().ok_or(PreviousError::Malformed)?;
        let token = described["token"].as_str().ok_or(PreviousError::Malformed)?;
        let stream = UnixStream::connect(socket)?;
        stream.set_read_timeout(Some(within))?;
        stream.set_write_timeout(Some(within))?;
        let mut connection = Connection { stream, next: 1 };
        connection.request(json!({
            "op": "hello",
            "protocol": PROTOCOL,
            "token": token,
            "client": { "pid": std::process::id() },
            "onDisconnect": "keep",
        }))?;
        Ok(connection)
    }

    fn request(&mut self, mut request: Value) -> Result<Value, PreviousError> {
        let rid = self.next;
        self.next += 1;
        request["t"] = json!("req");
        request["rid"] = json!(rid);
        let body = serde_json::to_vec(&request).map_err(|_| PreviousError::Malformed)?;
        let mut frame = Vec::with_capacity(5 + body.len());
        frame.extend_from_slice(&((body.len() + 1) as u32).to_be_bytes());
        frame.push(FRAME_JSON);
        frame.extend_from_slice(&body);
        self.stream.write_all(&frame)?;
        // Events and terminal output may come in between; the answer is
        // the response carrying our number.
        loop {
            let mut head = [0u8; 5];
            self.stream.read_exact(&mut head)?;
            let length = u32::from_be_bytes([head[0], head[1], head[2], head[3]]) as usize;
            if length == 0 || length > MAX_FRAME {
                return Err(PreviousError::Malformed);
            }
            let mut payload = vec![0u8; length - 1];
            self.stream.read_exact(&mut payload)?;
            if head[4] != FRAME_JSON {
                continue;
            }
            let Ok(message) = serde_json::from_slice::<Value>(&payload) else { continue };
            if message["t"] != "res" || message["rid"].as_u64() != Some(rid) {
                continue;
            }
            if message["ok"].as_bool() != Some(true) {
                let why = message["error"].as_str().unwrap_or("no reason given");
                return Err(PreviousError::Refused(why.to_owned()));
            }
            return Ok(message);
        }
    }
}

fn info_files(paths: &Paths) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let Ok(channels) = std::fs::read_dir(paths.root().join("daemon")) else { return found };
    for channel in channels.flatten() {
        let Ok(entries) = std::fs::read_dir(channel.path()) else { continue };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with("ptyd-") && name.ends_with(".json") {
                found.push(entry.path());
            }
        }
    }
    found.sort();
    found
}

fn sessions_of(answer: &Value) -> Vec<PreviousSession> {
    let Some(terminals) = answer["terminals"].as_array() else { return Vec::new() };
    terminals
        .iter()
        .filter_map(|terminal| {
            let meta = &terminal["meta"];
            Some(PreviousSession {
                id: terminal["id"].as_str()?.to_owned(),
                kind: meta["kind"].as_str().unwrap_or("terminal").to_owned(),
                workspace: meta["workspacePath"].as_str().map(str::to_owned),
            })
        })
        .collect()
}

/// The daemons under this data directory that answer and keep something.
/// One that is gone, hung or keeps nothing is left out. Blocks, for at
/// most `within` per daemon and step: keep it off the main thread.
pub fn find(paths: &Paths, within: Duration) -> Vec<PreviousDaemon> {
    info_files(paths)
        .into_iter()
        .filter_map(|info| {
            let mut connection = Connection::open(&info, within).ok()?;
            let answer = connection.request(json!({ "op": "list" })).ok()?;
            let sessions = sessions_of(&answer);
            (!sessions.is_empty()).then_some(PreviousDaemon { info, sessions })
        })
        .collect()
}

/// End everything a daemon keeps and the daemon with it. Returns how many
/// of its programs would not end.
pub fn stop(daemon: &PreviousDaemon, within: Duration) -> Result<u64, PreviousError> {
    let mut connection = Connection::open(&daemon.info, within)?;
    let answer = connection.request(json!({ "op": "shutdown", "killAll": true }))?;
    Ok(answer["remaining"].as_u64().unwrap_or(0))
}

/// Where the files the Tempest before this one wrote are kept as they were.
pub const COPIES_DIR: &str = "before-tempest-0.27";

/// The first time this Tempest starts on a data directory an earlier one
/// used, keep copies of the files both write, so that going back to the
/// earlier one is a matter of copying them back. Does nothing once the
/// copies exist, or when there is nothing to copy.
pub fn keep_copies(paths: &Paths) -> std::io::Result<()> {
    let copies = paths.root().join(COPIES_DIR);
    if copies.exists() || !paths.config_file().exists() {
        return Ok(());
    }
    // Under another name first: copies that are only half there must not
    // look finished.
    let making = paths.root().join(format!("{COPIES_DIR}.{}", std::process::id()));
    std::fs::create_dir_all(&making)?;
    for file in [
        paths.config_file(),
        paths.repos_file(),
        paths.repo_settings_file(),
        paths.session_state_file(),
    ] {
        if let Some(name) = file.file_name().filter(|_| file.is_file()) {
            std::fs::copy(&file, making.join(name))?;
        }
    }
    std::fs::rename(&making, &copies)
}

#[cfg(test)]
mod tests {
    use std::os::unix::net::UnixListener;
    use std::sync::mpsc;

    use super::*;

    fn read_frame(stream: &mut UnixStream) -> Option<Value> {
        let mut head = [0u8; 5];
        stream.read_exact(&mut head).ok()?;
        let length = u32::from_be_bytes([head[0], head[1], head[2], head[3]]) as usize;
        let mut payload = vec![0u8; length - 1];
        stream.read_exact(&mut payload).ok()?;
        serde_json::from_slice(&payload).ok()
    }

    fn write_frame(stream: &mut UnixStream, kind: u8, body: &[u8]) {
        let mut frame = ((body.len() + 1) as u32).to_be_bytes().to_vec();
        frame.push(kind);
        frame.extend_from_slice(body);
        stream.write_all(&frame).unwrap();
    }

    /// A daemon of the old kind, as far as the frozen core goes. Sends
    /// what it was asked down the channel.
    fn daemon(dir: &Path, channel: &str, terminals: Value) -> mpsc::Receiver<Value> {
        let home = dir.join("daemon").join(channel);
        std::fs::create_dir_all(&home).unwrap();
        let socket = home.join("ptyd-p1-abc.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        std::fs::write(
            home.join("ptyd-p1-abc.json"),
            json!({ "pid": 1, "token": "secret", "socketPath": socket }).to_string(),
        )
        .unwrap();
        let (asked, requests) = mpsc::channel();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { return };
                while let Some(request) = read_frame(&mut stream) {
                    let rid = request["rid"].clone();
                    let answer = match request["op"].as_str() {
                        Some("hello") if request["token"] == "secret" => {
                            json!({ "t": "res", "rid": rid, "ok": true, "protocol": 1 })
                        }
                        Some("hello") => {
                            json!({ "t": "res", "rid": rid, "ok": false, "error": "bad token" })
                        }
                        Some("list") => {
                            // Something else first, as a live daemon may send.
                            write_frame(&mut stream, 2, b"\0\x01aoutput");
                            write_frame(
                                &mut stream,
                                FRAME_JSON,
                                br#"{"t":"ev","ev":"exit","id":"x","code":0}"#,
                            );
                            json!({ "t": "res", "rid": rid, "ok": true, "terminals": terminals })
                        }
                        Some("shutdown") => {
                            json!({ "t": "res", "rid": rid, "ok": true, "remaining": 0 })
                        }
                        _ => json!({ "t": "res", "rid": rid, "ok": false, "error": "unknown" }),
                    };
                    let _ = asked.send(request);
                    write_frame(&mut stream, FRAME_JSON, answer.to_string().as_bytes());
                }
            }
        });
        requests
    }

    #[test]
    fn what_an_old_daemon_keeps_is_found_and_stopped() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path());
        assert!(find(&paths, Duration::from_secs(2)).is_empty());

        let requests = daemon(
            dir.path(),
            "stable",
            json!([
                { "id": "a", "pid": 7, "startedAt": "", "meta": { "kind": "claude", "workspacePath": "/w" } },
                { "id": "b", "pid": 8, "startedAt": "" },
            ]),
        );
        // One that keeps nothing, and the remains of one that is gone.
        let _idle = daemon(dir.path(), "dev", json!([]));
        let gone = dir.path().join("daemon/canary");
        std::fs::create_dir_all(&gone).unwrap();
        std::fs::write(
            gone.join("ptyd-p1-old.json"),
            json!({ "pid": 1, "token": "t", "socketPath": gone.join("none.sock") }).to_string(),
        )
        .unwrap();

        let found = find(&paths, Duration::from_secs(2));
        assert_eq!(found.len(), 1);
        assert_eq!(
            found[0].sessions,
            vec![
                PreviousSession {
                    id: "a".into(),
                    kind: "claude".into(),
                    workspace: Some("/w".into())
                },
                PreviousSession { id: "b".into(), kind: "terminal".into(), workspace: None },
            ]
        );
        let hello = requests.recv().unwrap();
        assert_eq!(hello["onDisconnect"], "keep");
        assert_eq!(requests.recv().unwrap()["op"], "list");

        assert_eq!(stop(&found[0], Duration::from_secs(2)).unwrap(), 0);
        assert_eq!(requests.recv().unwrap()["op"], "hello");
        let shutdown = requests.recv().unwrap();
        assert_eq!(
            (shutdown["op"].as_str(), shutdown["killAll"].as_bool()),
            (Some("shutdown"), Some(true))
        );
    }

    #[test]
    fn the_earlier_files_are_copied_once() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path());
        keep_copies(&paths).unwrap();
        assert!(!dir.path().join(COPIES_DIR).exists(), "nothing to copy on a first run");

        std::fs::write(paths.config_file(), "old settings").unwrap();
        std::fs::write(paths.session_state_file(), "old tabs").unwrap();
        keep_copies(&paths).unwrap();
        let copies = dir.path().join(COPIES_DIR);
        assert_eq!(std::fs::read_to_string(copies.join("config.json")).unwrap(), "old settings");
        assert_eq!(std::fs::read_to_string(copies.join("session-state.json")).unwrap(), "old tabs");
        assert!(!copies.join("repos.json").exists());

        // What this Tempest writes later does not replace them.
        std::fs::write(paths.config_file(), "new settings").unwrap();
        keep_copies(&paths).unwrap();
        assert_eq!(std::fs::read_to_string(copies.join("config.json")).unwrap(), "old settings");
    }

    #[test]
    fn a_daemon_that_refuses_the_token_is_left_out() {
        let dir = tempfile::tempdir().unwrap();
        let _requests = daemon(dir.path(), "stable", json!([{ "id": "a" }]));
        let info = dir.path().join("daemon/stable/ptyd-p1-abc.json");
        let mut described: Value = serde_json::from_slice(&std::fs::read(&info).unwrap()).unwrap();
        described["token"] = json!("wrong");
        std::fs::write(&info, described.to_string()).unwrap();
        assert!(find(&Paths::new(dir.path()), Duration::from_secs(2)).is_empty());
    }
}

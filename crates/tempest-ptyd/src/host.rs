//! Owns real PTYs. It deals in raw bytes and a fully resolved environment,
//! numbers each chunk of output and keeps a bounded ring of recent output
//! per terminal. There is no emulator here.
//!
//! The host is not synchronized itself. Its owner keeps it behind a lock
//! and implements [`HostSink`]; the reader and wait threads call the sink,
//! which takes that lock and calls [`PtyHost::record_output`] or
//! [`PtyHost::record_exit`]. That keeps "append to the ring" and "tell the
//! clients" one atomic step from the point of view of an attaching client.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::io::{Read, Write};
use std::path::Path;
use std::sync::Arc;
use std::sync::mpsc;
use std::time::Duration;

use portable_pty::{ChildKiller, CommandBuilder, MasterPty, PtySize, native_pty_system};

use crate::ring::OutputRing;

/// Rings and exit codes of this many exited terminals are kept, so a late
/// attacher can still see the final output and status.
const MAX_EXITED_RING_BUFFERS: usize = 32;
/// How long an exit waits for the last output to be read.
const DRAIN_GRACE: Duration = Duration::from_millis(200);

#[derive(Clone, Debug)]
pub struct SpawnParams {
    pub id: String,
    pub command: Vec<String>,
    pub cwd: String,
    /// The child's complete environment. Nothing is inherited.
    pub env: BTreeMap<String, String>,
    pub cols: u16,
    pub rows: u16,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TerminalInfo {
    pub id: String,
    pub pid: u32,
    pub cols: u16,
    pub rows: u16,
    pub seq: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BufferedOutput {
    pub data: Vec<u8>,
    pub seq: u32,
    pub truncated: bool,
}

/// Where a terminal's threads deliver what happens. `generation` tells a
/// terminal from an earlier one that used the same id.
pub trait HostSink: Send + Sync + 'static {
    fn output(&self, id: &str, generation: u64, data: Vec<u8>);
    fn exit(&self, id: &str, generation: u64, code: i32);
}

struct Instance {
    generation: u64,
    pid: u32,
    cols: u16,
    rows: u16,
    master: Box<dyn MasterPty + Send>,
    writer: Box<dyn Write + Send>,
    killer: Box<dyn ChildKiller + Send + Sync>,
}

#[derive(Default)]
pub struct PtyHost {
    terminals: HashMap<String, Instance>,
    /// Ids in creation order.
    order: Vec<String>,
    seq: HashMap<String, u32>,
    rings: HashMap<String, OutputRing>,
    exited_codes: HashMap<String, i32>,
    exited_order: VecDeque<String>,
    /// Asked to end, not yet exited.
    terminating: HashSet<String>,
    next_generation: u64,
}

impl PtyHost {
    /// Start a program on a new PTY. Returns its pid.
    pub fn spawn(&mut self, params: SpawnParams, sink: Arc<dyn HostSink>) -> Result<u32, String> {
        let id = params.id.clone();
        if self.terminating.contains(&id) {
            return Err(format!("Terminal {id} is shutting down"));
        }
        if self.terminals.contains_key(&id) {
            return Err(format!("Terminal {id} already exists"));
        }
        match std::fs::metadata(Path::new(&params.cwd)) {
            Ok(metadata) if metadata.is_dir() => {}
            Ok(_) => return Err(format!("cwd is not a directory: {}", params.cwd)),
            Err(_) => return Err(format!("cwd does not exist: {}", params.cwd)),
        }
        let Some((program, args)) = params.command.split_first() else {
            return Err("command is empty".to_owned());
        };

        let size = PtySize {
            rows: params.rows,
            cols: params.cols,
            pixel_width: 0,
            pixel_height: 0,
        };
        let pair = native_pty_system()
            .openpty(size)
            .map_err(|error| error.to_string())?;
        let mut command = CommandBuilder::new(program);
        command.args(args);
        command.env_clear();
        for (key, value) in &params.env {
            command.env(key, value);
        }
        command.cwd(&params.cwd);
        let mut child = pair
            .slave
            .spawn_command(command)
            .map_err(|error| error.to_string())?;
        drop(pair.slave);
        let pid = child.process_id().unwrap_or(0);
        let mut reader = pair
            .master
            .try_clone_reader()
            .map_err(|error| error.to_string())?;
        let writer = pair
            .master
            .take_writer()
            .map_err(|error| error.to_string())?;
        let killer = child.clone_killer();

        self.next_generation += 1;
        let generation = self.next_generation;
        self.seq.insert(id.clone(), 0);
        self.rings.remove(&id);
        self.exited_codes.remove(&id);
        self.exited_order.retain(|exited| exited != &id);
        self.order.push(id.clone());
        self.terminals.insert(
            id.clone(),
            Instance {
                generation,
                pid,
                cols: params.cols,
                rows: params.rows,
                master: pair.master,
                writer,
                killer,
            },
        );

        let (drained, wait_for_drain) = mpsc::channel::<()>();
        {
            let (id, sink) = (id.clone(), sink.clone());
            std::thread::Builder::new()
                .name("pty-reader".into())
                .spawn(move || {
                    let mut buffer = vec![0u8; 64 * 1024];
                    loop {
                        match reader.read(&mut buffer) {
                            Ok(0) | Err(_) => break,
                            Ok(count) => sink.output(&id, generation, buffer[..count].to_vec()),
                        }
                    }
                    let _ = drained.send(());
                })
                .map_err(|error| error.to_string())?;
        }
        std::thread::Builder::new()
            .name("pty-wait".into())
            .spawn(move || {
                let code = child
                    .wait()
                    .map(|status| status.exit_code() as i32)
                    .unwrap_or(-1);
                // Let the last output through first. A background child may
                // keep the PTY open, so this cannot wait for ever.
                let _ = wait_for_drain.recv_timeout(DRAIN_GRACE);
                sink.exit(&id, generation, code);
            })
            .map_err(|error| error.to_string())?;

        // Only the executable is logged: agent command lines can carry secrets.
        eprintln!(
            "[pty] Created terminal \"{}\": {program} (pid {pid}, {}x{})",
            params.id, params.cols, params.rows
        );
        Ok(pid)
    }

    /// Number a chunk of output and add it to the ring. `None` if it came
    /// from a terminal that is no longer the holder of this id.
    pub fn record_output(&mut self, id: &str, generation: u64, data: &[u8]) -> Option<u32> {
        if self.terminals.get(id)?.generation != generation {
            return None;
        }
        let seq = self.seq.entry(id.to_owned()).or_insert(0);
        *seq = seq.wrapping_add(1);
        let seq = *seq;
        self.rings
            .entry(id.to_owned())
            .or_default()
            .append(data.to_vec(), seq);
        Some(seq)
    }

    /// Forget an exited terminal, keeping its ring and code for a while.
    /// False for a stale exit from an earlier holder of the id.
    pub fn record_exit(&mut self, id: &str, generation: u64, code: i32) -> bool {
        if self
            .terminals
            .get(id)
            .is_none_or(|instance| instance.generation != generation)
        {
            return false;
        }
        self.terminals.remove(id);
        self.order.retain(|existing| existing != id);
        self.seq.remove(id);
        self.terminating.remove(id);
        self.exited_codes.insert(id.to_owned(), code);
        self.exited_order.retain(|exited| exited != id);
        self.exited_order.push_back(id.to_owned());
        while self.exited_order.len() > MAX_EXITED_RING_BUFFERS {
            if let Some(oldest) = self.exited_order.pop_front()
                && !self.terminals.contains_key(&oldest)
            {
                self.rings.remove(&oldest);
                self.exited_codes.remove(&oldest);
            }
        }
        true
    }

    /// The exit code of a recently exited terminal, if still remembered.
    pub fn exit_code(&self, id: &str) -> Option<i32> {
        self.exited_codes.get(id).copied()
    }

    /// Everything in a terminal's ring with the newest sequence number.
    pub fn buffered_output(&self, id: &str) -> Option<BufferedOutput> {
        match self.rings.get(id) {
            Some(ring) => Some(BufferedOutput {
                data: ring.snapshot(),
                seq: ring.seq,
                truncated: ring.truncated,
            }),
            None if self.terminals.contains_key(id) => Some(BufferedOutput {
                data: Vec::new(),
                seq: self.seq.get(id).copied().unwrap_or(0),
                truncated: false,
            }),
            None => None,
        }
    }

    pub fn write(&mut self, id: &str, data: &[u8]) {
        if let Some(instance) = self.terminals.get_mut(id) {
            let _ = instance
                .writer
                .write_all(data)
                .and_then(|()| instance.writer.flush());
        }
    }

    pub fn resize(&mut self, id: &str, cols: u16, rows: u16) {
        if let Some(instance) = self.terminals.get_mut(id) {
            let size = PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            };
            if instance.master.resize(size).is_ok() {
                instance.cols = cols;
                instance.rows = rows;
            }
        }
    }

    /// Hang up a terminal. Its exit arrives through the sink.
    pub fn kill(&mut self, id: &str) {
        let Some(instance) = self.terminals.get_mut(id) else {
            return;
        };
        if !self.terminating.insert(id.to_owned()) {
            return;
        }
        eprintln!("[pty] Killing terminal \"{id}\"");
        let _ = instance.killer.kill();
    }

    pub fn kill_all(&mut self) {
        for id in self.order.clone() {
            self.kill(&id);
        }
    }

    pub fn pid(&self, id: &str) -> Option<u32> {
        self.terminals.get(id).map(|instance| instance.pid)
    }

    pub fn is_running(&self, id: &str) -> bool {
        self.terminals.contains_key(id)
    }

    /// Live terminals, in creation order.
    pub fn list(&self) -> Vec<TerminalInfo> {
        self.order
            .iter()
            .filter_map(|id| {
                let instance = self.terminals.get(id)?;
                Some(TerminalInfo {
                    id: id.clone(),
                    pid: instance.pid,
                    cols: instance.cols,
                    rows: instance.rows,
                    seq: self.seq.get(id).copied().unwrap_or(0),
                })
            })
            .collect()
    }

    pub fn len(&self) -> usize {
        self.terminals.len()
    }

    pub fn is_empty(&self) -> bool {
        self.terminals.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use parking_lot::Mutex;
    use std::time::Instant;

    /// A host behind a lock with a sink that records what happened.
    #[derive(Default)]
    struct Harness {
        host: Mutex<PtyHost>,
        output: Mutex<Vec<(String, u32, Vec<u8>)>>,
        exits: Mutex<Vec<(String, i32)>>,
    }

    impl HostSink for Harness {
        fn output(&self, id: &str, generation: u64, data: Vec<u8>) {
            if let Some(seq) = self.host.lock().record_output(id, generation, &data) {
                self.output.lock().push((id.to_owned(), seq, data));
            }
        }
        fn exit(&self, id: &str, generation: u64, code: i32) {
            if self.host.lock().record_exit(id, generation, code) {
                self.exits.lock().push((id.to_owned(), code));
            }
        }
    }

    fn params(id: &str, script: &str) -> SpawnParams {
        SpawnParams {
            id: id.to_owned(),
            command: vec!["/bin/sh".into(), "-c".into(), script.into()],
            cwd: "/tmp".into(),
            env: BTreeMap::from([
                ("PATH".to_owned(), "/usr/bin:/bin".to_owned()),
                ("MARK".to_owned(), "from-env".to_owned()),
            ]),
            cols: 80,
            rows: 24,
        }
    }

    fn until(what: &str, done: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !done() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn text(harness: &Harness, id: &str) -> String {
        let output = harness.output.lock();
        let bytes: Vec<u8> = output
            .iter()
            .filter(|(owner, _, _)| owner == id)
            .flat_map(|(_, _, data)| data.clone())
            .collect();
        String::from_utf8_lossy(&bytes).into_owned()
    }

    #[test]
    fn runs_with_exactly_the_given_environment_and_reports_exit() {
        let harness = Arc::new(Harness::default());
        let pid = harness
            .host
            .lock()
            .spawn(
                params("a", "echo \"$MARK home=${HOME:-unset}\"; exit 7"),
                harness.clone(),
            )
            .unwrap();
        assert!(pid > 0);
        until("exit", || !harness.exits.lock().is_empty());
        assert_eq!(*harness.exits.lock(), [("a".to_owned(), 7)]);
        assert!(text(&harness, "a").contains("from-env home=unset"));

        let host = harness.host.lock();
        assert!(!host.is_running("a"));
        assert_eq!(host.exit_code("a"), Some(7));
        // The ring outlives the process for late attachers.
        let buffered = host.buffered_output("a").unwrap();
        assert!(String::from_utf8_lossy(&buffered.data).contains("from-env"));
        let seqs: Vec<u32> = harness
            .output
            .lock()
            .iter()
            .map(|(_, seq, _)| *seq)
            .collect();
        assert_eq!(
            seqs,
            (1..=seqs.len() as u32).collect::<Vec<_>>(),
            "numbered from one without gaps"
        );
        assert_eq!(buffered.seq, seqs.len() as u32);
    }

    #[test]
    fn input_resize_and_kill() {
        let harness = Arc::new(Harness::default());
        harness
            .host
            .lock()
            .spawn(params("a", "stty -echo; cat"), harness.clone())
            .unwrap();
        until("the terminal to start", || {
            harness.host.lock().is_running("a")
        });
        std::thread::sleep(Duration::from_millis(100));
        harness.host.lock().write("a", b"typed\n");
        until("the echo", || text(&harness, "a").contains("typed"));

        harness.host.lock().resize("a", 132, 50);
        let listed = harness.host.lock().list();
        assert_eq!(
            (listed[0].cols, listed[0].rows, listed[0].id.as_str()),
            (132, 50, "a")
        );
        assert!(listed[0].seq >= 1);

        harness.host.lock().kill("a");
        harness.host.lock().kill("a");
        until("the kill", || !harness.exits.lock().is_empty());
        assert!(harness.host.lock().is_empty());
    }

    #[test]
    fn refuses_bad_spawns() {
        let harness = Arc::new(Harness::default());
        let spawn = |p: SpawnParams| harness.host.lock().spawn(p, harness.clone());
        spawn(params("a", "sleep 5")).unwrap();
        assert_eq!(
            spawn(params("a", "sleep 5")),
            Err("Terminal a already exists".into())
        );
        let mut missing = params("b", "true");
        missing.cwd = "/definitely/not/here".into();
        assert_eq!(
            spawn(missing),
            Err("cwd does not exist: /definitely/not/here".into())
        );
        let mut file = params("c", "true");
        file.cwd = "/etc/hosts".into();
        assert_eq!(
            spawn(file),
            Err("cwd is not a directory: /etc/hosts".into())
        );
        let mut empty = params("d", "true");
        empty.command.clear();
        assert!(spawn(empty).is_err());
        harness.host.lock().kill_all();
        until("cleanup", || harness.host.lock().is_empty());
    }

    #[test]
    fn an_id_can_be_reused_and_stale_events_are_ignored() {
        let harness = Arc::new(Harness::default());
        harness
            .host
            .lock()
            .spawn(params("a", "echo first"), harness.clone())
            .unwrap();
        until("the first exit", || harness.exits.lock().len() == 1);
        harness
            .host
            .lock()
            .spawn(params("a", "echo second; sleep 5"), harness.clone())
            .unwrap();
        until("the second output", || {
            text(&harness, "a").contains("second")
        });
        {
            let mut host = harness.host.lock();
            // The ring started over with the new process.
            let buffered = host.buffered_output("a").unwrap();
            assert!(!String::from_utf8_lossy(&buffered.data).contains("first"));
            assert_eq!(host.exit_code("a"), None);
            // Events carrying the first process's generation change nothing.
            assert_eq!(host.record_output("a", 1, b"late"), None);
            assert!(!host.record_exit("a", 1, 0));
            assert!(host.is_running("a"));
            host.kill_all();
        }
        until("cleanup", || harness.host.lock().is_empty());
    }
}

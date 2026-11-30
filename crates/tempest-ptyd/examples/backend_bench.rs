//! Spike: compares three ways of hosting a terminal, with no UI involved.
//!
//! - `local`: a PTY in this process
//! - `ptyd`: our daemon, over its socket
//! - `hc`: herdr-core, over its framed API (needs `hc` running; pass its
//!   socket path with `--hc <path>`)
//!
//! For each it measures keystroke echo (write one byte to `cat`, time until
//! output comes back) and throughput (`cat` of a large file).
//!
//! `cargo run --release -p tempest-ptyd --example backend_bench -- --file BIG [--hc SOCKET]`

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

use portable_pty::{CommandBuilder, PtySize, native_pty_system};
use serde_json::{Value, json};
use tempest_proto::frame::{self, Frame, FrameDecoder};
use tempest_ptyd::server::{Daemon, DaemonOptions};

type Input = Box<dyn FnMut(&[u8])>;

/// A hosted terminal: write bytes in, get chunks of output out.
struct Session {
    input: Input,
    output: Receiver<Vec<u8>>,
    /// Keeps whatever must outlive the session (daemon, child) alive.
    _keep: Box<dyn std::any::Any>,
}

fn script(file: &str) -> String {
    // Echo mode first; a line starting with G starts the flood.
    format!(
        "stty -icanon min 1; while IFS= read -r -n1 c; do [ \"$c\" = G ] && break; done; cat {file}; echo; echo ALLDONE; sleep 2"
    )
}

fn local(file: &str) -> Session {
    let pair = native_pty_system()
        .openpty(PtySize {
            rows: 40,
            cols: 120,
            pixel_width: 0,
            pixel_height: 0,
        })
        .unwrap();
    let mut command = CommandBuilder::new("/bin/bash");
    command.args(["-c", &script(file)]);
    command.cwd("/tmp");
    let child = pair.slave.spawn_command(command).unwrap();
    drop(pair.slave);
    let mut reader = pair.master.try_clone_reader().unwrap();
    let mut writer = pair.master.take_writer().unwrap();
    let (sender, output) = mpsc::channel();
    std::thread::spawn(move || {
        let mut buffer = vec![0u8; 64 * 1024];
        while let Ok(count) = reader.read(&mut buffer) {
            if count == 0 || sender.send(buffer[..count].to_vec()).is_err() {
                break;
            }
        }
    });
    Session {
        input: Box::new(move |bytes| {
            writer.write_all(bytes).unwrap();
            writer.flush().unwrap();
        }),
        output,
        _keep: Box::new((child, pair.master)),
    }
}

fn ptyd(file: &str) -> Session {
    let scratch = tempfile::Builder::new()
        .prefix("bench")
        .tempdir_in("/tmp")
        .unwrap();
    let dir = scratch.path().canonicalize().unwrap().join("d");
    let daemon = Daemon::new(DaemonOptions {
        dir: dir.clone(),
        build: "bench".into(),
        idle_exit: Duration::from_secs(60),
        on_stopped: None,
    })
    .unwrap();
    assert!(daemon.start().unwrap());
    let info: Value =
        serde_json::from_slice(&std::fs::read(&daemon.paths().info_path).unwrap()).unwrap();
    let mut stream = UnixStream::connect(&daemon.paths().socket_path).unwrap();
    let send = |stream: &mut UnixStream, message: Value| {
        stream.write_all(&frame::encode_json(&message)).unwrap()
    };
    send(
        &mut stream,
        json!({ "t": "req", "rid": 1, "op": "hello", "protocol": 1, "token": info["token"], "onDisconnect": "kill" }),
    );
    let env: BTreeMap<&str, &str> =
        BTreeMap::from([("PATH", "/usr/bin:/bin"), ("TERM", "xterm-256color")]);
    send(
        &mut stream,
        json!({ "t": "req", "rid": 2, "op": "spawn", "id": "bench", "command": ["/bin/bash", "-c", script(file)],
                "cwd": "/tmp", "env": env, "cols": 120, "rows": 40 }),
    );
    let mut reader = stream.try_clone().unwrap();
    let (sender, output) = mpsc::channel();
    std::thread::spawn(move || {
        let mut decoder = FrameDecoder::default();
        let mut buffer = vec![0u8; 64 * 1024];
        while let Ok(count) = reader.read(&mut buffer) {
            if count == 0 {
                break;
            }
            for frame in decoder.push(&buffer[..count]).unwrap() {
                if let Frame::Output { data, .. } = frame
                    && sender.send(data).is_err()
                {
                    return;
                }
            }
        }
    });
    Session {
        input: Box::new(move |bytes| {
            stream
                .write_all(&frame::encode_input("bench", bytes))
                .unwrap()
        }),
        output,
        _keep: Box::new((daemon, scratch)),
    }
}

/// herdr-core's framed mode: `[channel u32 LE][kind u8][len u32 LE][payload]`.
fn hc_frame(channel: u32, kind: u8, payload: &[u8]) -> Vec<u8> {
    let mut frame = Vec::with_capacity(9 + payload.len());
    frame.extend_from_slice(&channel.to_le_bytes());
    frame.push(kind);
    frame.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    frame.extend_from_slice(payload);
    frame
}

fn hc_read_frame(reader: &mut impl Read) -> Option<(u32, u8, Vec<u8>)> {
    let mut header = [0u8; 9];
    reader.read_exact(&mut header).ok()?;
    let channel = u32::from_le_bytes(header[..4].try_into().unwrap());
    let length = u32::from_le_bytes(header[5..9].try_into().unwrap()) as usize;
    let mut payload = vec![0u8; length];
    reader.read_exact(&mut payload).ok()?;
    Some((channel, header[4], payload))
}

fn hc(socket: &Path, file: &str) -> Session {
    let mut stream = UnixStream::connect(socket).expect("connect to hc; is it running?");
    // Plain mode until hello asks for frames.
    stream
        .write_all(
            b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"hello\",\"params\":{\"framed\":true}}\n",
        )
        .unwrap();
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    let hello: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(hello["result"]["framed"], true, "{hello}");

    let mut call = |id: u32, method: &str, params: Value| -> Value {
        let message = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        stream
            .write_all(&hc_frame(0, 0, message.to_string().as_bytes()))
            .unwrap();
        loop {
            let (channel, kind, payload) = hc_read_frame(&mut reader).unwrap();
            if channel == 0 && kind == 0 {
                let reply: Value = serde_json::from_slice(&payload).unwrap();
                if reply["id"] == id {
                    assert!(reply.get("error").is_none(), "{method}: {reply}");
                    return reply["result"].clone();
                }
            }
        }
    };
    let run = call(
        2,
        "terminal.run",
        json!({ "argv": ["/bin/bash", "-c", script(file)], "cwd": "/tmp", "size": { "cols": 120, "rows": 40 },
                "no_parent": true, "rm": true }),
    );
    let address = run["address"].as_str().unwrap().to_owned();
    let attach = call(
        3,
        "terminal.attach",
        json!({ "terminal": address, "cols": 120, "rows": 40 }),
    );
    let channel = attach["channel"].as_u64().unwrap() as u32;

    let mut credit = stream.try_clone().unwrap();
    let (sender, output) = mpsc::channel();
    std::thread::spawn(move || {
        while let Some((from, kind, payload)) = hc_read_frame(&mut reader) {
            if from != channel || kind != 0 {
                continue;
            }
            // Tell the core these bytes were consumed, so it keeps sending.
            let consumed = (payload.len() as u32).to_le_bytes();
            if credit.write_all(&hc_frame(channel, 1, &consumed)).is_err()
                || sender.send(payload).is_err()
            {
                break;
            }
        }
    });
    Session {
        input: Box::new(move |bytes| stream.write_all(&hc_frame(channel, 0, bytes)).unwrap()),
        output,
        _keep: Box::new(()),
    }
}

fn percentile(sorted: &[Duration], p: f64) -> f64 {
    sorted[((sorted.len() - 1) as f64 * p).round() as usize].as_secs_f64() * 1e6
}

fn measure(name: &str, mut session: Session, file_bytes: u64) {
    // Let the program start and any first paint arrive.
    std::thread::sleep(Duration::from_millis(600));
    while session.output.try_recv().is_ok() {}

    let mut samples = Vec::new();
    for _ in 0..400 {
        let sent = Instant::now();
        (session.input)(b"x");
        match session.output.recv_timeout(Duration::from_secs(2)) {
            Ok(_) => samples.push(sent.elapsed()),
            Err(_) => panic!("{name}: no echo"),
        }
        std::thread::sleep(Duration::from_millis(4));
        while session.output.try_recv().is_ok() {}
    }
    samples.sort();

    let started = Instant::now();
    (session.input)(b"G");
    let mut received = 0u64;
    let mut tail = Vec::new();
    loop {
        let chunk = session
            .output
            .recv_timeout(Duration::from_secs(30))
            .unwrap_or_else(|_| panic!("{name}: flood stalled at {received} bytes"));
        received += chunk.len() as u64;
        tail.extend_from_slice(&chunk);
        if tail.len() > 64 {
            tail.drain(..tail.len() - 64);
        }
        if String::from_utf8_lossy(&tail).contains("ALLDONE") {
            break;
        }
    }
    let seconds = started.elapsed().as_secs_f64();
    println!(
        "{name:<6} echo p50 {:>5.0}µs  p95 {:>5.0}µs  max {:>6.0}µs | flood {:>5.1} MB in {seconds:.2}s = {:>4.0} MB/s (received {:.1} MB)",
        percentile(&samples, 0.5),
        percentile(&samples, 0.95),
        percentile(&samples, 1.0),
        file_bytes as f64 / 1e6,
        file_bytes as f64 / 1e6 / seconds,
        received as f64 / 1e6,
    );
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let value = |flag: &str| {
        args.iter()
            .position(|arg| arg == flag)
            .and_then(|index| args.get(index + 1).cloned())
    };
    let file = value("--file").expect("--file <large text file>");
    let file_bytes = std::fs::metadata(&file).unwrap().len();

    for round in 1..=2 {
        println!("round {round}");
        measure("local", local(&file), file_bytes);
        measure("ptyd", ptyd(&file), file_bytes);
        if let Some(socket) = value("--hc") {
            measure("hc", hc(Path::new(&socket), &file), file_bytes);
        }
    }
}

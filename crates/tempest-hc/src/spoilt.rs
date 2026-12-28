//! For tests: a way to a scratch core on which its answers to launches do not
//! come through.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::Shutdown;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use parking_lot::Mutex;
use serde_json::{Value, json};

/// What becomes of herdr-core's answer to a launch on its way to who asked.
#[derive(Clone, Copy, Debug)]
pub enum Spoilt {
    /// The connection ends in its place.
    Lost,
    /// It has nothing in it.
    Unreadable,
}

/// Listen at `socket`, and pass on all that is said to and by the core at
/// `core`, but for its answers to launches.
pub(crate) fn listen(socket: &Path, core: PathBuf, how: Spoilt) {
    let listener = UnixListener::bind(socket).unwrap();
    std::thread::spawn(move || {
        while let Ok((caller, _)) = listener.accept() {
            pass_on(caller, UnixStream::connect(&core).unwrap(), how);
        }
    });
}

fn pass_on(mut caller: UnixStream, mut core: UnixStream, how: Spoilt) {
    let mut from_caller = BufReader::new(caller.try_clone().unwrap());
    let mut from_core = BufReader::new(core.try_clone().unwrap());
    // One line each way, and frames from then on.
    let mut hello = String::new();
    from_caller.read_line(&mut hello).unwrap();
    core.write_all(hello.as_bytes()).unwrap();
    hello.clear();
    from_core.read_line(&mut hello).unwrap();
    caller.write_all(hello.as_bytes()).unwrap();

    let launches = Arc::new(Mutex::new(Vec::new()));
    let asked = launches.clone();
    std::thread::spawn(move || {
        while let Some((header, payload)) = frame(&mut from_caller) {
            if let Ok(call) = serde_json::from_slice::<Value>(&payload)
                && call["method"] == "terminal.run"
            {
                asked.lock().push(call["id"].clone());
            }
            if core.write_all(&[&header[..], &payload].concat()).is_err() {
                break;
            }
        }
        let _ = core.shutdown(Shutdown::Both);
    });
    std::thread::spawn(move || {
        while let Some((mut header, mut payload)) = frame(&mut from_core) {
            if let Ok(answer) = serde_json::from_slice::<Value>(&payload)
                && launches.lock().contains(&answer["id"])
            {
                if matches!(how, Spoilt::Lost) {
                    break;
                }
                payload = json!({ "id": answer["id"], "result": {} }).to_string().into_bytes();
                header[5..].copy_from_slice(&(payload.len() as u32).to_le_bytes());
            }
            if caller.write_all(&[&header[..], &payload].concat()).is_err() {
                break;
            }
        }
        let _ = caller.shutdown(Shutdown::Both);
    });
}

/// One frame: its header and what it carries.
fn frame(from: &mut impl Read) -> Option<([u8; 9], Vec<u8>)> {
    let mut header = [0; 9];
    from.read_exact(&mut header).ok()?;
    let mut payload = vec![0; u32::from_le_bytes(header[5..].try_into().unwrap()) as usize];
    from.read_exact(&mut payload).ok()?;
    Some((header, payload))
}

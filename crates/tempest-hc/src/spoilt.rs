//! For tests: a way to a scratch core on which some of its answers do not come
//! through.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::Shutdown;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use parking_lot::Mutex;
use serde_json::{Value, json};

/// What becomes of an answer of herdr-core's on its way to who asked.
#[derive(Clone, Copy, Debug)]
pub enum Spoilt {
    /// The connection ends in its place.
    Lost,
    /// It says that the call failed. The connection stays.
    Refused,
    /// It has nothing in it.
    Unreadable,
    /// It has this in it, as JSON, and not what the core said.
    Replaced(&'static str),
}

/// Listen at `socket`, and pass on all that is said to and by the core at
/// `core`, but for the answers `spoils` picks. With a `version`, the core is
/// said to be of that one.
pub(crate) fn listen(
    socket: &Path,
    core: PathBuf,
    version: Option<&'static str>,
    spoils: impl Fn(&str) -> Option<Spoilt> + Send + Sync + 'static,
) {
    let listener = UnixListener::bind(socket).unwrap();
    let spoils = Arc::new(spoils);
    std::thread::spawn(move || {
        while let Ok((caller, _)) = listener.accept() {
            pass_on(caller, UnixStream::connect(&core).unwrap(), version, spoils.clone());
        }
    });
}

fn pass_on(
    mut caller: UnixStream,
    mut core: UnixStream,
    version: Option<&str>,
    spoils: Arc<impl Fn(&str) -> Option<Spoilt> + Send + Sync + 'static>,
) {
    let mut from_caller = BufReader::new(caller.try_clone().unwrap());
    let mut from_core = BufReader::new(core.try_clone().unwrap());
    // One line each way, and frames from then on.
    let mut hello = String::new();
    from_caller.read_line(&mut hello).unwrap();
    core.write_all(hello.as_bytes()).unwrap();
    hello.clear();
    from_core.read_line(&mut hello).unwrap();
    if let Some(version) = version {
        let mut answer: Value = serde_json::from_str(&hello).unwrap();
        answer["result"]["version"] = version.into();
        hello = format!("{answer}\n");
    }
    caller.write_all(hello.as_bytes()).unwrap();

    let spoilt = Arc::new(Mutex::new(Vec::new()));
    let asked = spoilt.clone();
    std::thread::spawn(move || {
        while let Some((header, payload)) = frame(&mut from_caller) {
            if let Ok(call) = serde_json::from_slice::<Value>(&payload)
                && let Some(how) = call["method"].as_str().and_then(|it| spoils(it))
            {
                asked.lock().push((call["id"].clone(), how));
            }
            if core.write_all(&[&header[..], &payload].concat()).is_err() {
                break;
            }
        }
        let _ = core.shutdown(Shutdown::Both);
    });
    std::thread::spawn(move || {
        while let Some((mut header, mut payload)) = frame(&mut from_core) {
            let how = |answer: &Value| {
                let spoilt = spoilt.lock();
                spoilt.iter().find(|(id, _)| *id == answer["id"]).map(|(_, how)| *how)
            };
            if let Ok(answer) = serde_json::from_slice::<Value>(&payload)
                && let Some(how) = how(&answer)
            {
                let id = &answer["id"];
                let said = match how {
                    Spoilt::Lost => break,
                    Spoilt::Refused => json!({ "id": id, "error": { "message": "spoilt" } }),
                    Spoilt::Unreadable => json!({ "id": id, "result": {} }),
                    Spoilt::Replaced(result) => {
                        let result: Value = serde_json::from_str(result).unwrap();
                        json!({ "id": id, "result": result })
                    }
                };
                payload = said.to_string().into_bytes();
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

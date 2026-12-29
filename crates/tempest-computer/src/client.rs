//! The agents' side of `computer.sock`, used by `tempest mcp`.

use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

use serde_json::Value;

use crate::Request;
use crate::request::Call;

const MAX_ANSWER: u64 = 64 * 1024 * 1024;

pub fn call(socket: &Path, request: Request, token: Option<String>) -> Result<Value, String> {
    let said = |error: std::io::Error| format!("Tempest's computer use did not answer: {error}");
    let mut stream = UnixStream::connect(socket).map_err(said)?;
    if !crate::server::same_user(&stream) {
        return Err("computer.sock is not this user's".into());
    }
    // Longer than the driver has, and others may be served first.
    stream.set_read_timeout(Some(Duration::from_secs(180))).map_err(said)?;
    let mut line =
        serde_json::to_string(&Call { request, token }).map_err(|error| error.to_string())?;
    line.push('\n');
    stream.write_all(line.as_bytes()).map_err(said)?;
    let mut answer = String::new();
    BufReader::new(stream.take(MAX_ANSWER)).read_line(&mut answer).map_err(said)?;
    let mut answer: Value =
        serde_json::from_str(&answer).map_err(|_| "Tempest gave no whole answer".to_owned())?;
    if answer["ok"] == true {
        return Ok(answer["result"].take());
    }
    Err(answer["error"].as_str().unwrap_or("Refused").to_owned())
}

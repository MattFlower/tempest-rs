//! Watches terminal output for the few OSC sequences Tempest acts on itself:
//! the working directory (OSC 7), desktop notifications (OSC 9 and 99) and
//! progress (OSC 9;4). The bytes still go to the emulator unchanged; this
//! only listens.

/// ConEmu progress states, as sent in `OSC 9 ; 4 ; state ; value`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProgressState {
    None,
    Set,
    Error,
    Indeterminate,
    Pause,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OscEvent {
    /// The shell's working directory changed.
    Cwd(String),
    Notification {
        title: String,
        body: Option<String>,
    },
    /// `value` is a percentage, 0 to 100.
    Progress {
        state: ProgressState,
        value: u8,
    },
    /// Agent status reported via OSC 7501 (`state=working|blocked|idle|clear`).
    /// `None` clears the status (`state=clear`).
    AgentStatus(Option<String>),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Ground,
    Escape,
    Osc,
    /// An ESC inside an OSC, which ends it if a backslash follows.
    OscEscape,
}

/// Longer OSC payloads (clipboard writes, images) are not ours; stop
/// collecting them rather than hold megabytes.
const MAX_PAYLOAD: usize = 4096;

pub struct OscScanner {
    state: State,
    payload: Vec<u8>,
    overflowed: bool,
}

impl Default for OscScanner {
    fn default() -> Self {
        Self { state: State::Ground, payload: Vec::new(), overflowed: false }
    }
}

impl OscScanner {
    /// Scan a chunk of output, appending any events found. Sequences may
    /// span chunks.
    pub fn feed(&mut self, bytes: &[u8], events: &mut Vec<OscEvent>) {
        // Nearly all output has no escape in it at all.
        if self.state == State::Ground && !bytes.contains(&0x1b) {
            return;
        }
        for &byte in bytes {
            self.state = match (self.state, byte) {
                (State::Ground, 0x1b) => State::Escape,
                (State::Ground, _) => State::Ground,
                (State::Escape, b']') => {
                    self.payload.clear();
                    self.overflowed = false;
                    State::Osc
                }
                (State::Escape, 0x1b) => State::Escape,
                (State::Escape, _) => State::Ground,
                (State::Osc, 0x07) => self.finish(events),
                (State::Osc, 0x1b) => State::OscEscape,
                (State::Osc, _) => {
                    if self.payload.len() < MAX_PAYLOAD {
                        self.payload.push(byte);
                    } else {
                        self.overflowed = true;
                    }
                    State::Osc
                }
                (State::OscEscape, b'\\') => self.finish(events),
                // Anything else abandons the sequence; a new one may start here.
                (State::OscEscape, b']') => {
                    self.payload.clear();
                    self.overflowed = false;
                    State::Osc
                }
                (State::OscEscape, 0x1b) => State::Escape,
                (State::OscEscape, _) => State::Ground,
            };
        }
    }

    fn finish(&mut self, events: &mut Vec<OscEvent>) -> State {
        if !self.overflowed {
            let payload = String::from_utf8_lossy(&self.payload);
            events.extend(parse(&payload));
        }
        self.payload.clear();
        State::Ground
    }
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        let hex = (bytes[index] == b'%')
            .then(|| text.get(index + 1..index + 3))
            .flatten()
            .and_then(|pair| u8::from_str_radix(pair, 16).ok());
        match hex {
            Some(byte) => {
                out.push(byte);
                index += 3;
            }
            None => {
                out.push(bytes[index]);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn parse(payload: &str) -> Option<OscEvent> {
    let (code, data) = payload.split_once(';').unwrap_or((payload, ""));
    match code {
        "7" => {
            let data = data.trim();
            let path = match data.strip_prefix("file://") {
                // Skip the host name, up to the path's leading slash.
                Some(rest) => percent_decode(&rest[rest.find('/')?..]),
                None if data.starts_with('/') => data.to_owned(),
                None => return None,
            };
            Some(OscEvent::Cwd(path))
        }
        "9" => {
            if let Some(progress) = data.strip_prefix('4') {
                // `4;state;value`. Other payloads starting with 4 are ignored, as in tempest2.
                let mut parts = progress.strip_prefix(';')?.split(';');
                let state = match parts.next()?.trim() {
                    "0" => ProgressState::None,
                    "1" => ProgressState::Set,
                    "2" => ProgressState::Error,
                    "3" => ProgressState::Indeterminate,
                    "4" => ProgressState::Pause,
                    _ => return None,
                };
                let value = parts.next().and_then(|v| v.trim().parse::<u32>().ok()).unwrap_or(0);
                return Some(OscEvent::Progress { state, value: value.min(100) as u8 });
            }
            let title = if data.is_empty() { "Terminal notification" } else { data };
            Some(OscEvent::Notification { title: title.to_owned(), body: None })
        }
        "99" => {
            // Kitty: `i=<id>:d=<done>[:p=title|body];<text>`.
            let (meta, text) = data.split_once(';')?;
            if text.is_empty() {
                return None;
            }
            Some(if meta.contains("p=body") {
                OscEvent::Notification { title: "Terminal".to_owned(), body: Some(text.to_owned()) }
            } else {
                OscEvent::Notification { title: text.to_owned(), body: None }
            })
        }
        "7501" => {
            let state = data.split(':').find_map(|field| field.strip_prefix("state="))?.trim();
            if state.is_empty() {
                return None;
            }
            Some(OscEvent::AgentStatus((state != "clear").then(|| state.to_owned())))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scan(chunks: &[&[u8]]) -> Vec<OscEvent> {
        let mut scanner = OscScanner::default();
        let mut events = Vec::new();
        for chunk in chunks {
            scanner.feed(chunk, &mut events);
        }
        events
    }

    fn title(text: &str) -> OscEvent {
        OscEvent::Notification { title: text.into(), body: None }
    }

    #[test]
    fn working_directory() {
        assert_eq!(
            scan(&[b"\x1b]7;file://my-mac.local/Users/me/My%20Code\x07"]),
            [OscEvent::Cwd("/Users/me/My Code".into())]
        );
        assert_eq!(scan(&[b"\x1b]7;file:///tmp\x1b\\"]), [OscEvent::Cwd("/tmp".into())]);
        assert_eq!(scan(&[b"\x1b]7;/plain/path\x07"]), [OscEvent::Cwd("/plain/path".into())]);
        assert_eq!(
            scan(&[
                b"\x1b]7501;state=blocked:kind=permission:app=claude\x1b\\",
                b"\x1b]7501;state=working:app=claude\x1b\\",
                b"\x1b]7501;state=clear\x1b\\",
            ]),
            [
                OscEvent::AgentStatus(Some("blocked".into())),
                OscEvent::AgentStatus(Some("working".into())),
                OscEvent::AgentStatus(None),
            ]
        );
        assert_eq!(scan(&[b"\x1b]7;relative\x07", b"\x1b]7;file://hostonly\x07"]), []);
    }

    #[test]
    fn notifications() {
        assert_eq!(scan(&[b"\x1b]9;Build finished\x07"]), [title("Build finished")]);
        assert_eq!(scan(&[b"\x1b]9;\x07"]), [title("Terminal notification")]);
        assert_eq!(scan(&[b"\x1b]99;i=1:d=0;Hello\x1b\\"]), [title("Hello")]);
        assert_eq!(
            scan(&[b"\x1b]99;i=1:d=1:p=body;Details here\x1b\\"]),
            [OscEvent::Notification {
                title: "Terminal".into(),
                body: Some("Details here".into())
            }]
        );
        assert_eq!(scan(&[b"\x1b]99;i=1;\x07", b"\x1b]99;nosemicolon\x07"]), []);
    }

    #[test]
    fn progress() {
        let progress = |state, value| OscEvent::Progress { state, value };
        assert_eq!(scan(&[b"\x1b]9;4;1;42\x07"]), [progress(ProgressState::Set, 42)]);
        assert_eq!(scan(&[b"\x1b]9;4;3\x07"]), [progress(ProgressState::Indeterminate, 0)]);
        assert_eq!(scan(&[b"\x1b]9;4;0;0\x1b\\"]), [progress(ProgressState::None, 0)]);
        assert_eq!(scan(&[b"\x1b]9;4;2;250\x07"]), [progress(ProgressState::Error, 100)]);
        // Not progress, and not treated as a notification either.
        assert_eq!(scan(&[b"\x1b]9;4 files changed\x07", b"\x1b]9;4;9;1\x07"]), []);
    }

    #[test]
    fn sequences_may_span_chunks_and_sit_among_other_output() {
        let events = scan(&[
            b"plain text \x1b[31mred\x1b[0m \x1b",
            b"]9;Split ",
            b"across\x1b",
            b"\\ more \x1b]0;window title\x07",
        ]);
        assert_eq!(events, [title("Split across")]);
        assert_eq!(scan(&[b"no escapes at all"]), []);
    }

    #[test]
    fn broken_and_oversized_sequences_are_dropped() {
        // ESC followed by something other than a backslash abandons the OSC.
        assert_eq!(scan(&[b"\x1b]9;lost\x1b[0m\x1b]9;kept\x07"]), [title("kept")]);
        assert_eq!(scan(&[b"\x1b]9;restarted\x1b]9;second\x07"]), [title("second")]);
        let mut huge = b"\x1b]9;".to_vec();
        huge.extend(std::iter::repeat_n(b'x', MAX_PAYLOAD + 10));
        huge.push(0x07);
        huge.extend_from_slice(b"\x1b]9;after\x07");
        assert_eq!(scan(&[&huge]), [title("after")]);
    }
}

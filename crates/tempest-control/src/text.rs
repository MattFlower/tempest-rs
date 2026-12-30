//! The text around agent messages: the header that says who sent one,
//! cleaning what is typed into a terminal, and making terminal output
//! readable as plain text.

use tempest_core::issue::one_line;

use crate::types::AgentKind;

/// Who a message is from, for its header.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Sender {
    pub id: String,
    pub kind: AgentKind,
    pub worktree_name: Option<String>,
}

impl Sender {
    /// `worktree` is the name of its folder, which can have anything in it, and
    /// is typed into a terminal with the header: it is cleaned as the message
    /// is, and kept to one line.
    pub fn new(id: String, kind: AgentKind, worktree: Option<&str>) -> Self {
        let worktree_name = worktree.map(one_line).filter(|name| !name.is_empty());
        Self { id, kind, worktree_name }
    }
}

/// The first prompt of an agent launched by another, with a header saying
/// who launched it and how to answer. `mcp_hint` mentions the MCP tool,
/// which works where a sandbox blocks the command line's socket.
pub fn launch_prompt_with_header(prompt: &str, sender: &Sender, mcp_hint: bool) -> String {
    let worktree = sender
        .worktree_name
        .as_ref()
        .map(|name| format!(" (worktree: {name})"))
        .unwrap_or_default();
    let id = &sender.id;
    let reply = if mcp_hint {
        format!(
            "call the reply_to_agent MCP tool (works inside sandboxes) or run: tempest agent reply \"<message>\" / tempest agent send {id} \"<message>\""
        )
    } else {
        format!("run: tempest agent reply \"<message>\" or tempest agent send {id} \"<message>\"")
    };
    format!(
        "[Tempest message from {} agent {id}{worktree}]\n[To reply back to this agent, {reply}]\n\n{prompt}",
        sender.kind
    )
}

/// A message to a running agent, with a header saying who sent it.
pub fn message_with_header(message: &str, sender: &Sender, mcp_hint: bool) -> String {
    let worktree =
        sender.worktree_name.as_ref().map(|name| format!(", worktree: {name}")).unwrap_or_default();
    let id = &sender.id;
    let reply = if mcp_hint {
        format!(
            "reply with reply_to_agent MCP tool or: tempest agent reply \"<message>\" / tempest agent send {id} \"<message>\""
        )
    } else {
        format!(
            "reply with: tempest agent reply \"<message>\" or tempest agent send {id} \"<message>\""
        )
    };
    let header = format!("[Tempest message from {} agent {id}{worktree} — {reply}]", sender.kind);
    if message.contains(['\n', '\r']) {
        format!("{header}\n{message}")
    } else {
        format!("{header}: {message}")
    }
}

/// Cancel and substitute: a terminal ends a sequence it is in at either.
const CAN: char = '\u{0018}';
const SUB: char = '\u{001a}';

/// Remove escape sequences from text: 7-bit (`ESC`) and 8-bit C1 forms of
/// CSI, OSC, the string sequences (DCS, SOS, PM, APC) and the short ESC
/// forms. A cancelled sequence goes up to where it was cancelled. An
/// unfinished sequence at the end is dropped.
fn without_escapes(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            // 8-bit C1 CSI (U+009B).
            '\u{009b}' => {
                for c in chars.by_ref() {
                    if matches!(c, '@'..='~' | CAN | SUB) {
                        break;
                    }
                }
            }
            // 8-bit C1 OSC (U+009D), ended by BEL, C1 ST (U+009C), or ESC \.
            '\u{009d}' => {
                while let Some(c) = chars.next() {
                    if matches!(c, '\x07' | '\u{009c}' | CAN | SUB) {
                        break;
                    }
                    if c == '\x1b' {
                        if chars.peek() == Some(&'\\') {
                            chars.next();
                        }
                        break;
                    }
                }
            }
            // 8-bit C1 DCS (0x90), SOS (0x98), PM (0x9E), APC (0x9F): ended by ST.
            '\u{0090}' | '\u{0098}' | '\u{009e}' | '\u{009f}' => {
                while let Some(c) = chars.next() {
                    if matches!(c, '\u{009c}' | CAN | SUB) {
                        break;
                    }
                    if c == '\x1b' && chars.peek() == Some(&'\\') {
                        chars.next();
                        break;
                    }
                }
            }
            '\x1b' => match chars.peek().copied() {
                // CSI: parameters, intermediates, then a final byte.
                Some('[') => {
                    chars.next();
                    for c in chars.by_ref() {
                        if matches!(c, '@'..='~' | CAN | SUB) {
                            break;
                        }
                    }
                }
                // OSC, ended by BEL, C1 ST, or ESC \.
                Some(']') => {
                    chars.next();
                    while let Some(c) = chars.next() {
                        if matches!(c, '\x07' | '\u{009c}' | CAN | SUB) {
                            break;
                        }
                        if c == '\x1b' {
                            if chars.peek() == Some(&'\\') {
                                chars.next();
                            }
                            break;
                        }
                    }
                }
                // DCS, SOS, PM, APC: ended by ST.
                Some('P' | 'X' | '^' | '_') => {
                    chars.next();
                    while let Some(c) = chars.next() {
                        if matches!(c, '\u{009c}' | CAN | SUB) {
                            break;
                        }
                        if c == '\x1b' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                // Character-set selection and its kin: one more byte follows.
                Some('(' | ')' | '#' | '%' | '*' | '+' | '-' | '.' | '/') => {
                    chars.next();
                    chars.next();
                }
                // The single-byte forms, with keypad modes, save and restore
                // cursor, and reset, which full-screen programs send constantly.
                Some('0'..='~') => {
                    chars.next();
                }
                _ => {}
            },
            _ => out.push(c),
        }
    }
    out
}

/// Make raw terminal output readable: escape sequences and control
/// characters go, and a bare carriage return overwrites the line from its
/// start, as a spinner or progress bar intends.
pub fn strip_ansi(input: &str) -> String {
    let plain: String = without_escapes(input)
        .chars()
        .filter(|&c| matches!(c, '\n' | '\r' | '\t') || !c.is_control())
        .collect();
    plain
        .replace("\r\n", "\n")
        .split('\n')
        .map(|line| {
            if !line.contains('\r') {
                return line.to_owned();
            }
            let mut current: Vec<char> = Vec::new();
            for segment in line.split('\r').filter(|segment| !segment.is_empty()) {
                let segment: Vec<char> = segment.chars().collect();
                if segment.len() >= current.len() {
                    current = segment;
                } else {
                    current.splice(..segment.len(), segment);
                }
            }
            current.into_iter().collect()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The last `max_lines` lines of text (100 if zero, at most 10,000),
/// without the blank lines that trail a screen.
pub fn tail_lines(text: &str, max_lines: usize) -> Vec<String> {
    let limit = if max_lines == 0 { 100 } else { max_lines.min(10_000) };
    let normalized = text.replace("\r\n", "\n");
    let mut lines: Vec<&str> = normalized.split('\n').collect();
    while lines.last().is_some_and(|line| line.trim().is_empty()) {
        lines.pop();
    }
    let skip = lines.len().saturating_sub(limit);
    lines[skip..].iter().map(|line| line.to_string()).collect()
}

/// Strip escape sequences and control characters other than `\n`, `\r`, and `\t`
/// (normalizing `\r\n` to `\n`), leaving bare `\r` intact so callers can redact
/// line-scoped secrets before converting bare `\r` to `\n`.
pub(crate) fn strip_escapes_and_controls(text: &str) -> String {
    without_escapes(text)
        .replace("\r\n", "\n")
        .chars()
        .filter(|&c| matches!(c, '\n' | '\r' | '\t') || !c.is_control())
        .collect()
}

/// Clean a message before it is typed into an agent's terminal: no escape
/// sequences (7-bit ESC or 8-bit C1, which could end a bracketed paste
/// early and run what follows) and no control characters but tab and
/// newline.
pub fn sanitize_message(text: &str) -> String {
    strip_escapes_and_controls(text).replace('\r', "\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sender() -> Sender {
        Sender::new("claude-parent".into(), AgentKind::Claude, Some("api"))
    }

    #[test]
    fn strips_colors_titles_and_string_sequences() {
        let input = "\x1b]0;Claude Code\x07\x1b[32mHello\x1b[0m \x1b[1;34mworld\x1b[0m\x1bP1+r524742=38\x1b\\!";
        assert_eq!(strip_ansi(input), "Hello world!");
        assert_eq!(strip_ansi("a\x1b(Bb\x1b=c\x1b]8;;http://x\x1b\\link\x1b]8;;\x1b\\"), "abclink");
        assert_eq!(strip_ansi("bell\x07 and \x00null"), "bell and null");
        assert_eq!(strip_ansi("cut off \x1b[3"), "cut off ");
        assert_eq!(strip_ansi("tab\tkept, 日本語 kept"), "tab\tkept, 日本語 kept");
    }

    #[test]
    fn carriage_returns_overwrite_the_line() {
        let input = "Working... 10%\rWorking... 50%\rDone!         \r\nNext line";
        assert_eq!(strip_ansi(input), "Done!         \nNext line");
        assert_eq!(strip_ansi("abcdef\rxy"), "xycdef");
    }

    #[test]
    fn tail_keeps_the_last_lines_and_drops_trailing_blanks() {
        let text = "line 1\nline 2\r\nline 3\nline 4\n\n   \n";
        assert_eq!(tail_lines(text, 2), ["line 3", "line 4"]);
        assert_eq!(tail_lines(text, 10), ["line 1", "line 2", "line 3", "line 4"]);
        assert_eq!(tail_lines("a\nb", 0), ["a", "b"]);
        assert!(tail_lines("\n\n", 5).is_empty());
    }

    #[test]
    fn messages_are_cleaned_before_being_typed() {
        // The end-of-paste marker must not survive, or the rest would run as typed.
        assert_eq!(sanitize_message("safe\x1b[201~rm -rf /"), "saferm -rf /");
        assert_eq!(sanitize_message("a\r\nb\rc\td\x03\x7f"), "a\nb\nc\td");
        // 8-bit C1 sequences and standalone C1 controls are stripped too.
        assert_eq!(sanitize_message("safe\u{009b}201~rm -rf /"), "saferm -rf /");
        assert_eq!(
            sanitize_message("a\u{009d}0;evil\u{009c}b\u{0090}dcs\u{009c}c\u{0085}d"),
            "abcd"
        );
    }

    #[test]
    fn short_sequences_are_taken_out_whole() {
        assert_eq!(sanitize_message("check\x1bnout failed"), "checkout failed");
        for last in '0'..='~' {
            // These start a longer one.
            if !matches!(last, '[' | ']' | 'P' | 'X' | '^' | '_') {
                assert_eq!(strip_ansi(&format!("a\x1b{last}b")), "ab", "{last:?}");
            }
        }
        // What is no part of one stays: a `!` could have an agent run the line.
        assert_eq!(sanitize_message("a\x1b\nb\x1béc"), "a\nbéc");
        assert_eq!(sanitize_message("\x1b!ls"), "!ls");
        assert_eq!(sanitize_message("\x1bn!ls"), "!ls");
        assert_eq!(sanitize_message("a\x1b"), "a");
    }

    #[test]
    fn what_follows_a_cancelled_sequence_is_kept() {
        for start in [
            "\x1b[3", "\x1b]0;", "\x1bP", "\x1bX", "\x1b^", "\x1b_", "\u{9b}3", "\u{9d}0;",
            "\u{90}", "\u{98}", "\u{9e}", "\u{9f}",
        ] {
            for cancel in ["\x18", "\x1a"] {
                let text = format!("checkout: {start}1{cancel}disk full");
                assert_eq!(sanitize_message(&text), "checkout: disk full", "{text:?}");
                assert_eq!(strip_ansi(&text), "checkout: disk full", "{text:?}");
                // The end-of-paste marker is still taken out after it.
                for end in ["\x1b[201~", "\u{9b}201~"] {
                    let text = format!("safe{start}1{cancel}{end}rm -rf /");
                    assert_eq!(sanitize_message(&text), "saferm -rf /", "{text:?}");
                }
            }
        }
    }

    #[test]
    fn no_mix_of_sequences_leaves_a_control_character_to_type() {
        const BITS: [&str; 18] = [
            "\x1b", "[", "]", "P", "(", "\\", "201~", "0;", "n", "a", "\x07", "\x18", "\x1a",
            "\u{90}", "\u{9b}", "\u{9c}", "\u{9d}", "\r",
        ];
        for mix in 0..BITS.len().pow(4) {
            let mut text = String::new();
            let mut rest = mix;
            for _ in 0..4 {
                text.push_str(BITS[rest % BITS.len()]);
                rest /= BITS.len();
            }
            text.push_str("\x1b[201~rm");
            let typed = sanitize_message(&text);
            assert!(!typed.contains(|c: char| c.is_control() && c != '\n'), "{text:?}: {typed:?}");
        }
    }

    #[test]
    fn a_senders_worktree_is_named_in_the_header_without_escape_sequences() {
        let named = |name| Sender::new("a".into(), AgentKind::Claude, Some(name));
        for name in ["topic\x1b[31mred", "topic\x1b[201~red", "topic\u{9b}201~red", "topic\x03red"]
        {
            assert_eq!(named(name).worktree_name.as_deref(), Some("topicred"), "{name:?}");
            for header in [
                message_with_header("hello", &named(name), true),
                launch_prompt_with_header("hello", &named(name), true),
            ] {
                assert!(header.contains("worktree: topicred"), "{header:?}");
                assert!(!header.contains(|c: char| c.is_control() && c != '\n'), "{header:?}");
            }
        }
        // Nor does a line break in it end the header.
        assert_eq!(named("topic]\n!ls").worktree_name.as_deref(), Some("topic] !ls"));
        assert_eq!(named("\x1b[31m").worktree_name, None);
    }

    #[test]
    fn headers_say_who_sent_a_message_and_how_to_reply() {
        assert_eq!(
            message_with_header("status?", &sender(), true),
            "[Tempest message from claude agent claude-parent, worktree: api — reply with reply_to_agent MCP tool or: tempest agent reply \"<message>\" / tempest agent send claude-parent \"<message>\"]: status?"
        );
        let plain = Sender { worktree_name: None, ..sender() };
        assert_eq!(
            message_with_header("two\nlines", &plain, false),
            "[Tempest message from claude agent claude-parent — reply with: tempest agent reply \"<message>\" or tempest agent send claude-parent \"<message>\"]\ntwo\nlines"
        );
        assert_eq!(
            launch_prompt_with_header("Review the diff", &sender(), false),
            "[Tempest message from claude agent claude-parent (worktree: api)]\n[To reply back to this agent, run: tempest agent reply \"<message>\" or tempest agent send claude-parent \"<message>\"]\n\nReview the diff"
        );
        assert!(
            launch_prompt_with_header("x", &sender(), true)
                .contains("call the reply_to_agent MCP tool (works inside sandboxes)")
        );
    }
}

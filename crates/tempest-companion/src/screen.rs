//! What can be told from an agent's screen (docs/companion-api.md, "Never
//! the wrong prompt"): whether it is still the one the user was looking
//! at, whether it looks like a prompt, and whether the agent is taking a
//! shell command.

use ring::digest::{Context, SHA256};
use tempest_core::attention::reports_needing_input;
use tempest_hc::{HcTerminal, labels};

/// Bullets and spinners that agents blink or turn at the start of a line.
fn is_bullet(c: char) -> bool {
    "⏺●○◉◌•·∙✢✳✶✻✽✺✷✸*◐◓◑◒◴◷◶◵".contains(c) || ('\u{2800}'..='\u{28ff}').contains(&c)
}

/// Whether what follows a bullet is a spinner's: a word, or anything with
/// times after it (`Cogitating…`, `Fixing the tests… (12s · 1.2k tokens)`).
fn is_spinner(rest: &str) -> bool {
    let Some((doing, after)) = rest.rsplit_once('…') else {
        return false;
    };
    let after = after.trim();
    let word = !doing.trim().is_empty() && doing.trim().chars().all(char::is_alphabetic);
    (after.is_empty() && word)
        || (after.starts_with('(')
            && after.ends_with(')')
            && after.contains(|c: char| c.is_ascii_digit()))
}

/// A line drawn across, as above and below an input box.
fn is_rule(line: &str) -> bool {
    let line = line.trim();
    line.starts_with('─') && line.chars().filter(|c| *c == '─').count() >= 20
}

/// A line less the sides of a box drawn around it.
fn inside(line: &str) -> &str {
    line.trim_matches(|c: char| c.is_whitespace() || "│┃|".contains(c))
}

fn has_text(line: &&str) -> bool {
    !line.trim().is_empty()
}

/// The lines between the last two rules, and what is below them, when that
/// is an input box at the bottom of the screen.
///
/// Text an agent shows, a command it asks to run included, can look like
/// one. So what is below it must be looked at too.
fn input_box<'a>(lines: &[&'a str]) -> Option<InputBox<'a>> {
    let mut rules = (0..lines.len()).rev().filter(|index| is_rule(lines[*index]));
    let bottom = rules.next()?;
    let top = rules.next()?;
    if lines[bottom..].iter().filter(|line| has_text(line)).count() > 8 {
        return None;
    }
    let first = inside(lines[top + 1..bottom].first()?);
    let prompt = first.starts_with(['❯', '>', '›', '!']) && !is_option(first);
    prompt.then_some(InputBox { first, top, bottom })
}

struct InputBox<'a> {
    /// What is in its first line, after the sides.
    first: &'a str,
    /// The lines that are its rules.
    top: usize,
    bottom: usize,
}

/// `❯ 1. Yes`: an option of a menu with the cursor on it.
fn is_option(line: &str) -> bool {
    let line = inside(line);
    let Some(rest) = line.strip_prefix(['❯', '›', '>', '▸', '▶']) else {
        return false;
    };
    let rest = rest.trim_start();
    let digits = rest.chars().take_while(char::is_ascii_digit).count();
    digits > 0 && rest[digits..].starts_with(['.', ')'])
}

/// Whether the agent is taking a shell command: the prompt on screen is in
/// the mode that `!` starts.
pub fn in_shell_mode(text: &str) -> bool {
    let lines: Vec<&str> = text.lines().collect();
    let shown: Vec<&str> = lines.iter().copied().filter(has_text).collect();
    let bottom = &shown[shown.len().saturating_sub(8)..];
    let said = |line: &str| {
        let line = line.to_lowercase();
        line.contains("! for shell mode")
            || line.contains("! for bash mode")
            || line.contains("shell mode enabled")
    };
    if bottom.iter().any(|line| said(line)) {
        return true;
    }
    let starts = |line: &str| {
        let line = inside(line);
        let line = line.strip_prefix(['❯', '>', '›']).unwrap_or(line);
        // What an agent trims off first is not always what Rust calls
        // white space (a byte-order mark, in Pi), and `！` is `!` to some.
        let unseen = |c: &char| {
            c.is_whitespace()
                || c.is_control()
                || matches!(c, '\u{feff}' | '\u{200b}'..='\u{200f}' | '\u{2060}'..='\u{2064}')
        };
        let first = line.chars().find(|c| !unseen(c));
        matches!(first, Some('!' | '！'))
    };
    match input_box(&lines) {
        Some(found) => {
            starts(found.first) || lines[found.bottom + 1..].iter().any(|line| starts(line))
        }
        None => bottom.iter().any(|line| starts(line)),
    }
}

/// Whether the screen looks like a prompt that a key or Enter would
/// answer, whatever the agent reports.
pub fn looks_like_a_prompt(text: &str) -> bool {
    let lines: Vec<&str> = text.lines().collect();
    // Above an input box is history.
    let from = input_box(&lines).map_or(0, |found| found.bottom + 1);
    let shown: Vec<&str> = lines[from..].iter().copied().filter(has_text).collect();
    let bottom = &shown[shown.len().saturating_sub(14)..];
    // Whatever is above a line to type on, or a message of the user's, is
    // history: that is not where Enter would go.
    let typing =
        bottom.iter().rposition(|line| inside(line).starts_with(['❯', '›']) && !is_option(line));
    let bottom = &bottom[typing.map_or(0, |at| at + 1)..];
    const HINTS: &[&str] = &[
        "esc to cancel",
        "enter to confirm",
        "enter to select",
        "enter to continue",
        "enter continue",
        "to navigate",
        "tab to amend",
        "(y/n",
        "[y/n",
    ];
    let hinted = bottom.iter().any(|line| {
        let line = line.to_lowercase();
        HINTS.iter().any(|hint| line.contains(hint))
    });
    // A menu: an option with the cursor on it, and another beside it.
    let numbered = |line: &&str| {
        let line = inside(line);
        let digits = line.chars().take_while(char::is_ascii_digit).count();
        digits > 0 && line[digits..].starts_with(['.', ')'])
    };
    let menu = bottom.iter().any(|line| is_option(line)) && bottom.iter().any(numbered);
    hinted || menu
}

/// The screen without what moves by itself.
fn settled(text: &str, prompt: bool) -> Vec<String> {
    let mut lines: Vec<String> = text.lines().map(|line| settled_line(line, prompt)).collect();
    let last: Vec<usize> =
        (0..lines.len()).rev().filter(|index| !lines[*index].is_empty()).take(3).collect();
    for index in last {
        lines[index] = without_clock(&lines[index], !prompt);
    }
    lines
}

fn settled_line(line: &str, prompt: bool) -> String {
    let line = line.trim_end();
    let indent = line.len() - line.trim_start().len();
    let (space, rest) = line.split_at(indent);
    let mut chars = rest.chars();
    let Some(first) = chars.next() else {
        return String::new();
    };
    let alone = chars.clone().next().is_none_or(char::is_whitespace);
    let bullet = is_bullet(first) && alone;
    // A spinner's line: its glyph, its word and its times all change.
    // At a prompt only the times: what it says may be part of the question.
    if bullet && is_spinner(chars.as_str()) {
        return if prompt {
            format!("{space} {}", without_times(chars.as_str()))
        } else {
            String::new()
        };
    }
    // How long a tool has run: `⎿  Running… (3s)`.
    if first == '⎿' && is_spinner(chars.as_str()) {
        return without_times(line);
    }
    if !prompt && rest.to_lowercase().contains("to interrupt") {
        return without_digits(if bullet { chars.as_str() } else { line });
    }
    if bullet {
        return format!("{space} {}", chars.as_str()).trim_end().to_owned();
    }
    line.to_owned()
}

/// A spinner's line without the digits after its dots.
fn without_times(line: &str) -> String {
    let (doing, after) = line.rsplit_once('…').unwrap_or((line, ""));
    format!("{doing}…{}", without_digits(after))
}

fn without_digits(line: &str) -> String {
    let mut out = String::new();
    for c in line.chars() {
        let c = if c.is_ascii_digit() { '#' } else { c };
        // `9s` and `10s` alike.
        if !(c == '#' && out.ends_with('#')) {
            out.push(c);
        }
    }
    out.trim_end().to_owned()
}

/// Without times of day (`12:34`), or without any digits.
fn without_clock(line: &str, all_digits: bool) -> String {
    if all_digits {
        return without_digits(line);
    }
    let chars: Vec<char> = line.chars().collect();
    let digit = |at: usize| chars.get(at).is_some_and(char::is_ascii_digit);
    let mut out = String::new();
    let mut at = 0;
    while at < chars.len() {
        let starts = digit(at) && (at == 0 || !digit(at - 1));
        let hour = if digit(at + 1) { 2 } else { 1 };
        if starts
            && chars.get(at + hour) == Some(&':')
            && digit(at + hour + 1)
            && digit(at + hour + 2)
            && !digit(at + hour + 3)
        {
            at += hour + 3;
            while chars.get(at) == Some(&':') && digit(at + 1) && digit(at + 2) {
                at += 3;
            }
            out.push_str("#:#");
        } else {
            out.push(chars[at]);
            at += 1;
        }
    }
    out
}

fn hash<'a>(parts: impl IntoIterator<Item = &'a str>) -> String {
    let mut context = Context::new(&SHA256);
    for part in parts {
        context.update(&(part.len() as u64).to_le_bytes());
        context.update(part.as_bytes());
    }
    let digest = context.finish();
    digest.as_ref()[..12].iter().map(|byte| format!("{byte:02x}")).collect()
}

/// A hash naming anything exactly.
pub fn exact(parts: &[&str]) -> String {
    hash(parts.iter().copied())
}

/// What a phone was shown, or what is there now: enough to tell whether
/// the one is still the other.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fingerprint {
    /// The daemon's run, and how often phones had typed there.
    run: String,
    typed: u64,
    /// The terminal, and the prompt it is at, if it says it is at one.
    state: String,
    /// Whether the whole screen counts.
    strict: bool,
    whole: String,
    /// The input box and what is below it.
    bottom: String,
}

impl Fingerprint {
    pub fn of(run: &str, typed: u64, terminal: &HcTerminal, kind: &str, text: &str) -> Self {
        let blocked = terminal.reported_state() == Some("blocked");
        let prompt = blocked || looks_like_a_prompt(text);
        // Only Claude and Codex say when they are at a prompt, and only
        // once their hooks have said anything.
        let trusted = reports_needing_input(kind) && terminal.reported_state().is_some();
        let lines = settled(text, prompt);
        let all: Vec<&str> = lines.iter().map(String::as_str).collect();
        let raw: Vec<&str> = text.lines().collect();
        let start = match input_box(&raw) {
            Some(found) => found.top,
            None => (0..all.len())
                .rev()
                .filter(|index| !all[*index].is_empty())
                .nth(3)
                .unwrap_or_default(),
        };
        // Which prompt: when herdr-core was told of it. The hook helper's
        // label says so too, but again and later: Claude's hooks report a
        // prompt a second time once it has waited six seconds. So it counts
        // only where it is all there is.
        let told = terminal.status.as_ref().is_some_and(|status| status.state == "blocked");
        let since =
            if told { terminal.status_ms } else { terminal.labelled_state().map(|(at, _)| at) };
        let asked = if blocked { format!("{since:?} {}", terminal.turn) } else { String::new() };
        let instance = terminal.labels.get(labels::INSTANCE).cloned().unwrap_or_default();
        Fingerprint {
            run: run.to_owned(),
            typed,
            state: hash([
                terminal.address.as_str(),
                &terminal.created_ms.to_string(),
                &instance,
                if blocked { "asks" } else { "" },
                &asked,
            ]),
            strict: prompt || !trusted,
            whole: hash(all.iter().copied()),
            bottom: hash(all[start.min(all.len())..].iter().copied()),
        }
    }

    /// What the phone is given, and gives back.
    pub fn token(&self) -> String {
        let Fingerprint { run, typed, state, strict, whole, bottom } = self;
        let strict = u8::from(*strict);
        format!("{run}.{typed}.{state}.{strict}.{whole}.{bottom}")
    }

    fn parse(token: &str) -> Option<Fingerprint> {
        let parts: Vec<&str> = token.split('.').collect();
        let [run, typed, state, strict, whole, bottom] = parts[..] else {
            return None;
        };
        Some(Fingerprint {
            run: run.to_owned(),
            typed: typed.parse().ok()?,
            state: state.to_owned(),
            strict: strict != "0",
            whole: whole.to_owned(),
            bottom: bottom.to_owned(),
        })
    }

    /// Whether what is there now is still what the phone was shown.
    pub fn still_is(&self, token: &str) -> bool {
        let Some(shown) = Fingerprint::parse(token) else {
            return false;
        };
        shown.run == self.run
            && shown.typed == self.typed
            && shown.state == self.state
            && if shown.strict || self.strict {
                shown.whole == self.whole
            } else {
                shown.bottom == self.bottom
            }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RULE: &str = "────────────────────────────────────────";

    /// Claude 2.1.341 at a permission prompt, as herdr-core read it.
    fn claude_asks(dot: &str, command: &str, options: &str) -> String {
        format!(
            "❯ Run exactly this\n\n{dot} Creating alpha.txt and echo one\n  ⎿  $ touch alpha.txt\n\n\
             {RULE}\n Bash command\n Create alpha.txt\n\n╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌\n {command}\n\
             ╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌\n\n Do you want to proceed?\n{options}\n\n \
             tab to amend · ctrl+x r to report unwanted prompt · esc to cancel"
        )
    }
    const YES: &str = " ❯ 1. Yes\n   2. No";
    const NO: &str = "   1. Yes\n ❯ 2. No";

    fn claude_works(story: &str, seconds: u32, draft: &str) -> String {
        format!(
            "❯ Write a story\n\n⏺ {story}\n\n✻ Cogitating… ({seconds}s · ↑ 1.2k tokens)\n\n{RULE}\n\
             ❯ {draft}\n{RULE}\n  📁 ~/app  🌿 main\n  🧠 Context(r): 9{}%\n  -- INSERT -- manual mode on · esc to interrupt",
            seconds % 10
        )
    }

    fn at(state: &str, ms: u64, turn: u64) -> HcTerminal {
        HcTerminal {
            address: "t2".into(),
            state: "live".into(),
            created_ms: 5,
            status: Some(tempest_hc::Status { state: state.into(), ..Default::default() }),
            status_ms: Some(ms),
            turn,
            ..Default::default()
        }
    }

    fn mark(terminal: &HcTerminal, kind: &str, text: &str) -> Fingerprint {
        Fingerprint::of("e", 0, terminal, kind, text)
    }

    #[test]
    fn a_blinking_dot_is_not_a_change_and_another_command_is() {
        let asks = at("blocked", 100, 1);
        let shown = mark(&asks, "claude", &claude_asks("⏺", "rm one", YES)).token();
        let same =
            |terminal: &HcTerminal, text: &str| mark(terminal, "claude", text).still_is(&shown);
        assert!(same(&asks, &claude_asks("⏺", "rm one", YES)));
        assert!(same(&asks, &claude_asks(" ", "rm one", YES)));
        // Another command; a digit of it; another option highlighted.
        assert!(!same(&asks, &claude_asks("⏺", "rm two", YES)));
        assert!(!same(&asks, &claude_asks("⏺", "rm one1", YES)));
        assert!(!same(&asks, &claude_asks("⏺", "rm one", NO)));
        // The same question, asked again.
        assert!(!same(&at("blocked", 101, 1), &claude_asks("⏺", "rm one", YES)));
        assert!(!same(&at("blocked", 100, 2), &claude_asks("⏺", "rm one", YES)));
        // Reported again by the hook helper: the same one.
        let mut again = asks.clone();
        for (key, value) in [(labels::STATUS, "blocked:permission"), (labels::STATUS_AT, "106")] {
            again.labels.insert(key.into(), value.into());
        }
        assert!(same(&again, &claude_asks("⏺", "rm one", YES)));
        // No longer asking; another terminal.
        assert!(!same(&at("working", 100, 1), &claude_asks("⏺", "rm one", YES)));
        let mut other = asks.clone();
        other.created_ms = 6;
        assert!(!same(&other, &claude_asks("⏺", "rm one", YES)));
        // Typed into since, by a phone; another run of the daemon.
        let text = claude_asks("⏺", "rm one", YES);
        assert!(!Fingerprint::of("e", 1, &asks, "claude", &text).still_is(&shown));
        assert!(!Fingerprint::of("f", 0, &asks, "claude", &text).still_is(&shown));
        for junk in ["", "x", "e.0", "e.0.a.0.b.c.d", "e.x.a.0.b.c"] {
            assert!(!mark(&asks, "claude", &text).still_is(junk), "{junk}");
        }
    }

    #[test]
    fn output_scrolling_by_is_not_a_change_away_from_a_prompt() {
        let works = at("working", 100, 1);
        let shown = mark(&works, "claude", &claude_works("Once", 3, "")).token();
        let now = |terminal: &HcTerminal, kind: &str, text: &str| {
            mark(terminal, kind, text).still_is(&shown)
        };
        assert!(now(&works, "claude", &claude_works("Once upon a time", 14, "")));
        // Somebody's draft is a change: Enter would send it.
        assert!(!now(&works, "claude", &claude_works("Once", 3, "delete it all")));
        // A prompt that it has not reported yet.
        assert!(!now(&works, "claude", &claude_asks("⏺", "rm one", YES)));
        // One that cannot be trusted to say it asks: the whole screen.
        let pi = mark(&works, "pi", &claude_works("Once", 3, "")).token();
        assert!(mark(&works, "pi", &claude_works("Once", 14, "")).still_is(&pi));
        assert!(!mark(&works, "pi", &claude_works("Once upon", 3, "")).still_is(&pi));
    }

    #[test]
    fn text_an_agent_chose_hides_nothing() {
        // A command made to look like an input box, above a real menu.
        let sham = format!("Run this?\n{RULE}\n❯ note\n{RULE}\n❯ 1. Yes\n  2. No\n\nesc to cancel");
        assert!(looks_like_a_prompt(&sham));
        assert!(looks_like_a_prompt(&sham.replace("esc to cancel", "")));
        let hidden = format!("{RULE}\n❯ note\n{RULE}\n› !ls\n");
        assert!(in_shell_mode(&hidden));
        // A command made to look like a spinner.
        let asks = at("blocked", 100, 1);
        let with = |line: &str| claude_asks("⏺", line, YES);
        let shown = mark(&asks, "claude", &with("* rm one… (1s)")).token();
        assert!(mark(&asks, "claude", &with("* rm one… (2s)")).still_is(&shown));
        assert!(!mark(&asks, "claude", &with("* rm two… (1s)")).still_is(&shown));
        let shown = mark(&asks, "claude", &with("⎿ rm 1… (1s)")).token();
        assert!(!mark(&asks, "claude", &with("⎿ rm 2… (1s)")).still_is(&shown));
    }

    #[test]
    fn clocks_are_ignored_only_at_the_bottom() {
        assert_eq!(without_clock("  ~/app  12:34:56", false), "  ~/app  #:#");
        assert_eq!(without_clock("port 80:8080 1:2", false), "port 80:8080 1:2");
        let asks = at("blocked", 100, 1);
        let with = |time: &str| format!("Run `at {time} rm`?\n\n\n ❯ 1. Yes\n   2. No\n 9:41");
        let shown = mark(&asks, "claude", &with("10:30")).token();
        assert!(mark(&asks, "claude", &with("10:30").replace("9:41", "9:42")).still_is(&shown));
        assert!(!mark(&asks, "claude", &with("10:31")).still_is(&shown));
    }

    #[test]
    fn shell_mode_is_seen() {
        // Behind what an agent trims off, and as the wide `！`.
        assert!(in_shell_mode("> \u{feff}!ls"));
        assert!(in_shell_mode("> \u{200b} ！ls"));
        assert!(!in_shell_mode("> well done!"));
        // What can be seen before it makes it a message.
        assert!(!in_shell_mode("> 🎉!"));
        assert!(!in_shell_mode("> …!"));
        let idle = |first: &str, footer: &str| {
            format!("! ls\n  ⎿  a.txt\n\n{RULE}\n{first}\n{RULE}\n  ~/app\n  -- INSERT -- {footer}")
        };
        assert!(in_shell_mode(&idle("! ", "! for shell mode")));
        assert!(in_shell_mode(&idle("! rm -rf", "")));
        assert!(in_shell_mode(&idle("❯ ", "! for bash mode")));
        // What ran in that mode before is only history.
        assert!(!in_shell_mode(&idle("❯ ", "manual mode on")));
        assert!(!in_shell_mode(&idle("❯ hello!", "manual mode on")));
        // Codex, Pi and others, with no such box.
        assert!(in_shell_mode("some output\n\n› !ls\n\n  gpt · ~/app"));
        assert!(in_shell_mode("output\n│ ! ls          │\n"));
        assert!(!in_shell_mode("output\n\n› Ask anything\n\n  gpt · ~/app"));
        assert!(!in_shell_mode(""));
    }

    #[test]
    fn prompts_that_are_not_reported_are_recognised() {
        assert!(looks_like_a_prompt(&claude_asks("⏺", "rm", YES)));
        // Codex 0.174 asking to trust a folder.
        assert!(looks_like_a_prompt(
            "  Folder access\n  /tmp/x\n\n  Trust this folder?\n\n› 1. Trust and continue\n  \
             2. Back to Agent Command Center\n\n  enter continue · esc back · ⌃c quit"
        ));
        assert!(looks_like_a_prompt("Overwrite? (y/N)"));
        assert!(!looks_like_a_prompt(&claude_works("Once", 3, "")));
        // A message of the user's that is a list, above an input box.
        let list = format!("❯ 1. fix a\n  2. fix b\n\n{RULE}\n❯ \n{RULE}\n  ~/app");
        assert!(!looks_like_a_prompt(&list));
        assert!(!looks_like_a_prompt(
            "› 1. fix a\n  2. fix b\n\n• Done\n\n› Ask anything\n\n  gpt"
        ));
        assert!(!looks_like_a_prompt("› Ask anything\n\n  gpt · ~/app"));
        assert!(!looks_like_a_prompt(""));
    }
}

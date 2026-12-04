//! The `tempest` command line: turning arguments into a [`Command`].
//! Flags, defaults and messages match Tempest 2.

use tempest_core::agents::PermissionMode;
use tempest_core::schedule::{
    ScheduleCadence, ScheduledAgent, parse_calendar_interval, parse_hhmm, parse_weekly_spec,
};

use crate::types::{AgentKind, WaitTarget};

/// What the user asked for.
#[derive(Clone, Debug, PartialEq)]
pub enum Command {
    Help,
    /// The agent-readable manual.
    Skill,
    RepoList,
    WorktreeList {
        repo: Option<String>,
    },
    /// Give a worktree a title, or with none take it away.
    WorktreeTitle {
        title: Option<String>,
        worktree: Option<String>,
    },
    WorktreeCreate {
        name: String,
        title: Option<String>,
        repo: Option<String>,
        branch: Option<String>,
        use_existing_branch: bool,
        launch: Option<Launch>,
    },
    AgentLaunch {
        worktree: Option<String>,
        launch: Launch,
    },
    AgentList {
        worktree: Option<String>,
        all: bool,
    },
    AgentSend {
        target: String,
        /// `None` means read it from standard input.
        message: Option<String>,
        from: Option<String>,
        no_header: bool,
        raw: bool,
        now: bool,
        enter: bool,
    },
    AgentReply {
        message: Option<String>,
        from: Option<String>,
        no_header: bool,
        now: bool,
    },
    AgentRead {
        target: String,
        lines: usize,
        raw: bool,
    },
    AgentInbox {
        target: Option<String>,
        limit: Option<usize>,
        pending: bool,
    },
    AgentWait {
        target: String,
        /// Zero waits for ever.
        timeout_sec: f64,
        wait_for: WaitTarget,
    },
    AgentWhoami,
    SessionsList,
    SessionsStop {
        id: Option<String>,
        all: bool,
    },
    ScheduleList {
        repo: Option<String>,
        enabled: Option<bool>,
    },
    ScheduleAdd {
        name: String,
        repo: Option<String>,
        worktree: Option<String>,
        new_worktree: Option<String>,
        base_branch: Option<String>,
        agent: ScheduledAgent,
        model: Option<String>,
        effort: Option<String>,
        permission_mode: PermissionMode,
        prompt: Option<String>,
        prompt_file: Option<String>,
        cadence: ScheduleCadence,
        enabled: bool,
    },
    ScheduleEdit {
        target: String,
        name: Option<String>,
        repo: Option<String>,
        worktree: Option<String>,
        new_worktree: Option<String>,
        base_branch: Option<String>,
        agent: Option<ScheduledAgent>,
        model: Option<Option<String>>,
        effort: Option<Option<String>>,
        permission_mode: Option<PermissionMode>,
        prompt: Option<String>,
        prompt_file: Option<String>,
        cadence: Option<ScheduleCadence>,
        enabled: Option<bool>,
    },
    ScheduleRemove {
        target: String,
    },
    ScheduleEnable {
        target: String,
    },
    ScheduleDisable {
        target: String,
    },
    ScheduleRun {
        target: String,
        scheduled: bool,
        force: bool,
    },
    ScheduleHistory {
        target: Option<String>,
        limit: Option<usize>,
    },
}

/// The options shared by `agent launch` and `worktree create --agent`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Launch {
    pub agent: Option<AgentKind>,
    pub prompt: Option<String>,
    /// A file to read the prompt from; `-` is standard input.
    pub prompt_file: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub plan_mode: bool,
    pub label: Option<String>,
    pub from: Option<String>,
    pub no_header: bool,
    pub focus: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Parsed {
    pub command: Command,
    pub json: bool,
}

/// Arguments that make no sense. `json` says whether the error itself
/// should be printed as JSON, when `--json` was seen before the mistake.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct ArgError {
    pub message: String,
    pub json: bool,
}

/// A flag a command accepts: its name, a one-letter form, and whether it
/// takes a value.
#[derive(Clone, Copy)]
struct Flag(&'static str, Option<char>, bool);

const JSON: Flag = Flag("json", None, false);

/// A long option by its current name: `--workspace` is what `--worktree`
/// was called before worktrees were called that, and still works.
fn current_name(name: &str) -> &str {
    if name == "workspace" { "worktree" } else { name }
}

struct Flags {
    values: Vec<(&'static str, String)>,
    positionals: Vec<String>,
}

impl Flags {
    fn take(&mut self, name: &str) -> Option<String> {
        let index = self.values.iter().rposition(|(flag, _)| *flag == name)?;
        let value = self.values.remove(index).1;
        self.values.retain(|(flag, _)| *flag != name);
        Some(value)
    }

    fn take_all(&mut self, name: &str) -> Vec<String> {
        let mut out = Vec::new();
        self.values.retain(|(flag, value)| {
            if *flag == name {
                out.push(value.clone());
                false
            } else {
                true
            }
        });
        out
    }

    fn has(&mut self, name: &str) -> bool {
        self.take(name).is_some_and(|value| value == "true")
    }
}

/// Whether a word is `--`, a request for help, or an option the command has.
fn is_option(word: &str, spec: &[Flag]) -> bool {
    if matches!(word, "--" | "--help" | "-h" | "--skill") {
        return true;
    }
    if let Some(long) = word.strip_prefix("--") {
        let name = long.split_once('=').map_or(long, |(name, _)| name);
        return spec.iter().any(|flag| flag.0 == current_name(name));
    }
    let mut letters = word.strip_prefix('-').unwrap_or_default().chars();
    match (letters.next(), letters.next()) {
        (Some(letter), None) => spec.iter().any(|flag| flag.1 == Some(letter)),
        _ => false,
    }
}

fn parse_flags(args: &[String], spec: &[Flag]) -> Result<Flags, ArgError> {
    // `--json` anywhere decides how a mistake is reported.
    let json = args.iter().take_while(|arg| *arg != "--").any(|arg| arg == "--json");
    let fail = |message: String| Err(ArgError { message, json });
    let mut flags = Flags { values: Vec::new(), positionals: Vec::new() };
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        index += 1;
        if arg == "--" {
            flags.positionals.extend(args[index..].iter().cloned());
            break;
        }
        if arg == "-" || !arg.starts_with('-') {
            flags.positionals.push(arg.clone());
            continue;
        }
        let (name, inline) = match arg.strip_prefix("--") {
            Some(long) => match long.split_once('=') {
                Some((name, value)) => (name.to_owned(), Some(value.to_owned())),
                None => (long.to_owned(), None),
            },
            None => {
                let short = arg[1..].chars().next().filter(|_| arg.chars().count() == 2);
                match short.and_then(|c| spec.iter().find(|flag| flag.1 == Some(c))) {
                    Some(flag) => (flag.0.to_owned(), None),
                    None => {
                        return fail(format!(
                            "Unknown option: {arg} (to send text that starts with '-', put `--` before it or use --stdin)"
                        ));
                    }
                }
            }
        };
        let Some(flag) = spec.iter().find(|flag| flag.0 == current_name(&name)) else {
            return fail(format!("Unknown option: --{name}"));
        };
        let value = if flag.2 {
            match inline {
                Some(value) => value,
                // What follows is the value unless it is itself an option
                // of this command: `--prompt --json` is a missing prompt.
                // (`--prompt=--json` gives that text.)
                None if index < args.len() && !is_option(&args[index], spec) => {
                    index += 1;
                    args[index - 1].clone()
                }
                None => return fail(format!("Missing value for --{name}")),
            }
        } else {
            match inline.as_deref() {
                None | Some("true") => "true".to_owned(),
                Some("false") => "false".to_owned(),
                Some(other) => {
                    return fail(format!("Invalid boolean value for --{name}: {other}"));
                }
            }
        };
        flags.values.push((flag.0, value));
    }
    Ok(flags)
}

const ONE_PROMPT: &str =
    "Provide the prompt either positionally, via --prompt, or via --prompt-file (not multiple)";

const LAUNCH_FLAGS: [Flag; 9] = [
    Flag("prompt", Some('p'), true),
    Flag("prompt-file", None, true),
    Flag("model", Some('m'), true),
    Flag("effort", Some('e'), true),
    Flag("plan-mode", None, false),
    Flag("label", None, true),
    Flag("from", None, true),
    Flag("no-header", None, false),
    Flag("focus", None, false),
];

fn launch_options(flags: &mut Flags, json: bool) -> Result<Launch, ArgError> {
    let launch = Launch {
        agent: None,
        prompt: flags.take("prompt"),
        prompt_file: flags.take("prompt-file"),
        model: flags.take("model"),
        effort: flags.take("effort"),
        plan_mode: flags.has("plan-mode"),
        label: flags.take("label"),
        from: flags.take("from"),
        no_header: flags.has("no-header"),
        focus: flags.has("focus"),
    };
    if launch.prompt.is_some() && launch.prompt_file.is_some() {
        return Err(ArgError { message: ONE_PROMPT.to_owned(), json });
    }
    Ok(launch)
}

fn scheduled_agent_kind(text: &str, json: bool) -> Result<ScheduledAgent, ArgError> {
    ScheduledAgent::parse(text).ok_or_else(|| ArgError {
        message: format!(
            "Unsupported agent '{text}'. Expected one of: claude, codex, pi, antigravity"
        ),
        json,
    })
}

fn permission_mode_arg(text: &str, json: bool) -> Result<PermissionMode, ArgError> {
    PermissionMode::parse(text).ok_or_else(|| ArgError {
        message: format!(
            "Invalid --permission-mode '{text}'. Expected one of: default, plan, auto-edit, bypass"
        ),
        json,
    })
}

fn parse_cadence_flags(flags: &mut Flags, json: bool) -> Result<Option<ScheduleCadence>, ArgError> {
    let fail = |message: String| Err(ArgError { message, json });
    let hourly = flags.take("hourly");
    let daily = flags.take("daily");
    let weekdays = flags.take("weekdays");
    let weekly = flags.take("weekly");
    let calendars = flags.take_all("calendar");

    let count = usize::from(hourly.is_some())
        + usize::from(daily.is_some())
        + usize::from(weekdays.is_some())
        + usize::from(weekly.is_some())
        + usize::from(!calendars.is_empty());
    if count == 0 {
        return Ok(None);
    }
    if count > 1 {
        return fail(
            "Specify only one schedule cadence (--hourly, --daily, --weekdays, --weekly, or --calendar)."
                .into(),
        );
    }
    let cadence = if let Some(raw) = hourly {
        let minute =
            raw.trim().strip_prefix(':').unwrap_or(raw.trim()).parse::<u8>().map_err(|_| {
                ArgError {
                    message: format!("Invalid --hourly minute '{raw}': expected 0..=59"),
                    json,
                }
            })?;
        ScheduleCadence::Hourly { minute }
    } else if let Some(raw) = daily {
        let (hour, minute) = parse_hhmm(&raw).map_err(|message| ArgError { message, json })?;
        ScheduleCadence::Daily { hour, minute }
    } else if let Some(raw) = weekdays {
        let (hour, minute) = parse_hhmm(&raw).map_err(|message| ArgError { message, json })?;
        ScheduleCadence::Weekdays { hour, minute }
    } else if let Some(raw) = weekly {
        let (weekday, hour, minute) =
            parse_weekly_spec(&raw).map_err(|message| ArgError { message, json })?;
        ScheduleCadence::Weekly { weekday, hour, minute }
    } else {
        let mut intervals = Vec::with_capacity(calendars.len());
        for raw in calendars {
            intervals
                .push(parse_calendar_interval(&raw).map_err(|message| ArgError { message, json })?);
        }
        ScheduleCadence::Custom { intervals }
    };
    cadence.validate().map_err(|message| ArgError { message, json })?;
    Ok(Some(cadence))
}

const SCHEDULE_SPEC_FLAGS: [Flag; 17] = [
    Flag("repo", Some('r'), true),
    Flag("worktree", Some('w'), true),
    Flag("new-worktree", None, true),
    Flag("base-branch", Some('b'), true),
    Flag("agent", Some('a'), true),
    Flag("model", Some('m'), true),
    Flag("effort", Some('e'), true),
    Flag("permission-mode", None, true),
    Flag("prompt", Some('p'), true),
    Flag("prompt-file", None, true),
    Flag("hourly", None, true),
    Flag("daily", None, true),
    Flag("weekdays", None, true),
    Flag("weekly", None, true),
    Flag("calendar", None, true),
    Flag("paused", None, false),
    JSON,
];

fn agent_kind(text: &str, json: bool) -> Result<AgentKind, ArgError> {
    AgentKind::parse(text).ok_or_else(|| ArgError {
        message: format!(
            "Unsupported agent '{text}'. Expected one of: claude, codex, pi, antigravity"
        ),
        json,
    })
}

/// A message given as words, as `-` (standard input) or with `--stdin`.
/// `Ok(None)` means standard input.
fn message_from(
    parts: &[String],
    stdin: bool,
    usage: &str,
    json: bool,
) -> Result<Option<String>, ArgError> {
    let fail = |message: &str| Err(ArgError { message: message.to_owned(), json });
    match parts {
        [only] if only == "-" => Ok(None),
        [] if stdin => Ok(None),
        [] => fail(usage),
        _ if stdin => fail("Provide the message either positionally or via --stdin (not both)"),
        _ => Ok(Some(parts.join(" "))),
    }
}

fn no_extra(positionals: &[String], json: bool) -> Result<(), ArgError> {
    if positionals.is_empty() {
        return Ok(());
    }
    Err(ArgError { message: format!("Unexpected arguments: {}", positionals.join(" ")), json })
}

pub fn parse(args: &[String]) -> Result<Parsed, ArgError> {
    let json_hint = args.iter().any(|arg| arg == "--json");
    let fail = |message: String| Err(ArgError { message, json: json_hint });
    let done = |command, json| Ok(Parsed { command, json });
    let (first, verb, rest) = match args {
        [] => return done(Command::Help, false),
        [first] => (first.as_str(), None, &args[1..]),
        [first, verb, ..] => (first.as_str(), Some(verb.as_str()), &args[2..]),
    };
    match (first, verb) {
        ("--skill" | "manual", _) => done(Command::Skill, json_hint),
        ("--help" | "-h" | "help", _) => done(Command::Help, json_hint),

        ("repo", Some("list")) => {
            let mut flags = parse_flags(rest, &[JSON])?;
            let json = flags.has("json");
            no_extra(&flags.positionals, json)?;
            done(Command::RepoList, json)
        }
        ("repo", verb) => {
            fail(format!("Unknown repo command '{}'. Expected: list", verb.unwrap_or_default()))
        }

        ("worktree" | "workspace", Some("list")) => {
            let mut flags = parse_flags(rest, &[Flag("repo", Some('r'), true), JSON])?;
            let json = flags.has("json");
            no_extra(&flags.positionals, json)?;
            done(Command::WorktreeList { repo: flags.take("repo") }, json)
        }
        ("worktree" | "workspace", Some("create")) => {
            let mut spec = vec![
                Flag("repo", Some('r'), true),
                Flag("branch", Some('b'), true),
                Flag("use-existing-branch", None, false),
                Flag("title", None, true),
                Flag("agent", Some('a'), true),
                JSON,
            ];
            spec.extend(LAUNCH_FLAGS);
            let mut flags = parse_flags(rest, &spec)?;
            let json = flags.has("json");
            let Some(name) = flags.positionals.first().cloned() else {
                return Err(ArgError {
                    message: "Usage: tempest worktree create <name> [options]".into(),
                    json,
                });
            };
            no_extra(&flags.positionals[1..], json)?;
            let agent = flags.take("agent").map(|agent| agent_kind(&agent, json)).transpose()?;
            let options = launch_options(&mut flags, json)?;
            let wants_agent = options.prompt.is_some()
                || options.prompt_file.is_some()
                || options.model.is_some()
                || options.effort.is_some()
                || options.plan_mode
                || options.label.is_some();
            if agent.is_none() && wants_agent {
                return Err(ArgError {
                    message: "--prompt, --prompt-file, --model, --effort, --plan-mode and --label require --agent".into(),
                    json,
                });
            }
            done(
                Command::WorktreeCreate {
                    name,
                    title: flags.take("title"),
                    repo: flags.take("repo"),
                    branch: flags.take("branch"),
                    use_existing_branch: flags.has("use-existing-branch"),
                    launch: agent.map(|agent| Launch { agent: Some(agent), ..options }),
                },
                json,
            )
        }
        ("worktree" | "workspace", Some("title")) => {
            let mut flags = parse_flags(
                rest,
                &[Flag("worktree", Some('w'), true), Flag("clear", None, false), JSON],
            )?;
            let json = flags.has("json");
            let title = flags.positionals.first().cloned();
            if title.is_some() == flags.has("clear") {
                return Err(ArgError {
                    message: "Usage: tempest worktree title <title> | --clear [--worktree <id|name|path>]".into(),
                    json,
                });
            }
            no_extra(flags.positionals.get(1..).unwrap_or_default(), json)?;
            done(Command::WorktreeTitle { title, worktree: flags.take("worktree") }, json)
        }
        ("worktree" | "workspace", verb) => fail(format!(
            "Unknown worktree command '{}'. Expected: list, create, title",
            verb.unwrap_or_default()
        )),

        ("agent", Some("launch")) => {
            let mut spec = vec![Flag("worktree", Some('w'), true), JSON];
            spec.extend(LAUNCH_FLAGS);
            let mut flags = parse_flags(rest, &spec)?;
            let json = flags.has("json");
            let Some(agent) = flags.positionals.first() else {
                return Err(ArgError {
                    message:
                        "Usage: tempest agent launch <claude|codex|pi|antigravity> [prompt] [options]"
                            .into(),
                    json,
                });
            };
            let agent = agent_kind(agent, json)?;
            let mut launch = launch_options(&mut flags, json)?;
            launch.agent = Some(agent);
            let words = &flags.positionals[1..];
            if !words.is_empty() {
                if launch.prompt.is_some() || launch.prompt_file.is_some() {
                    return Err(ArgError { message: ONE_PROMPT.to_owned(), json });
                }
                if words.len() == 1 && words[0] == "-" {
                    launch.prompt_file = Some("-".to_owned());
                } else {
                    launch.prompt = Some(words.join(" "));
                }
            }
            done(Command::AgentLaunch { worktree: flags.take("worktree"), launch }, json)
        }
        ("agent", Some("list")) => {
            let mut flags = parse_flags(
                rest,
                &[Flag("worktree", Some('w'), true), Flag("all", None, false), JSON],
            )?;
            let json = flags.has("json");
            no_extra(&flags.positionals, json)?;
            done(
                Command::AgentList { worktree: flags.take("worktree"), all: flags.has("all") },
                json,
            )
        }
        ("agent", Some("whoami")) => {
            let mut flags = parse_flags(rest, &[JSON])?;
            let json = flags.has("json");
            no_extra(&flags.positionals, json)?;
            done(Command::AgentWhoami, json)
        }
        ("agent", Some("send")) => {
            let spec = [
                Flag("from", None, true),
                Flag("no-header", None, false),
                Flag("raw", None, false),
                Flag("now", None, false),
                Flag("no-enter", None, false),
                Flag("stdin", None, false),
                JSON,
            ];
            let mut flags = parse_flags(rest, &spec)?;
            let json = flags.has("json");
            let Some(target) = flags.positionals.first().cloned() else {
                return Err(ArgError {
                    message: "Usage: tempest agent send <id> [message] [options]".into(),
                    json,
                });
            };
            let stdin = flags.has("stdin");
            let message = message_from(
                &flags.positionals[1..],
                stdin,
                "Provide a message argument or pass --stdin (or `-`)",
                json,
            )?;
            done(
                Command::AgentSend {
                    target,
                    message,
                    from: flags.take("from"),
                    no_header: flags.has("no-header"),
                    raw: flags.has("raw"),
                    now: flags.has("now"),
                    enter: !flags.has("no-enter"),
                },
                json,
            )
        }
        ("agent", Some("reply")) => {
            let spec = [
                Flag("from", None, true),
                Flag("no-header", None, false),
                Flag("now", None, false),
                Flag("stdin", None, false),
                JSON,
            ];
            let mut flags = parse_flags(rest, &spec)?;
            let json = flags.has("json");
            let stdin = flags.has("stdin");
            let message = message_from(
                &flags.positionals,
                stdin,
                "Usage: tempest agent reply <message> (or pass --stdin / `-`)",
                json,
            )?;
            done(
                Command::AgentReply {
                    message,
                    from: flags.take("from"),
                    no_header: flags.has("no-header"),
                    now: flags.has("now"),
                },
                json,
            )
        }
        ("agent", Some("read")) => {
            let mut flags = parse_flags(
                rest,
                &[Flag("lines", Some('n'), true), Flag("raw", None, false), JSON],
            )?;
            let json = flags.has("json");
            let Some(target) = flags.positionals.first().cloned() else {
                return Err(ArgError {
                    message: "Usage: tempest agent read <id> [--lines <N>] [--raw] [--json]".into(),
                    json,
                });
            };
            no_extra(&flags.positionals[1..], json)?;
            let lines = match flags.take("lines") {
                None => 100,
                Some(text) => match text.parse::<usize>() {
                    Ok(lines) if lines > 0 => lines,
                    _ => {
                        return Err(ArgError {
                            message: format!(
                                "Invalid --lines value '{text}': expected positive integer"
                            ),
                            json,
                        });
                    }
                },
            };
            done(Command::AgentRead { target, lines, raw: flags.has("raw") }, json)
        }
        ("agent", Some("wait")) => {
            let mut flags = parse_flags(
                rest,
                &[Flag("timeout", Some('t'), true), Flag("for", None, true), JSON],
            )?;
            let json = flags.has("json");
            let Some(target) = flags.positionals.first().cloned() else {
                return Err(ArgError {
                    message: "Usage: tempest agent wait <id> [--timeout <sec>] [--for <any|idle|needs-input|exit|message>] [--json]".into(),
                    json,
                });
            };
            no_extra(&flags.positionals[1..], json)?;
            let timeout_sec = match flags.take("timeout") {
                None => 300.0,
                Some(text) => match text.parse::<f64>() {
                    Ok(seconds) if seconds.is_finite() && seconds >= 0.0 => seconds,
                    _ => {
                        return Err(ArgError {
                            message: format!(
                                "Invalid --timeout value '{text}': expected non-negative number of seconds"
                            ),
                            json,
                        });
                    }
                },
            };
            let wait_for = match flags.take("for") {
                None => WaitTarget::Any,
                Some(text) => WaitTarget::parse(&text).ok_or_else(|| ArgError {
                    message: format!(
                        "Invalid --for value '{text}': expected any, idle, needs-input, exit, or message"
                    ),
                    json,
                })?,
            };
            done(Command::AgentWait { target, timeout_sec, wait_for }, json)
        }
        ("agent", Some("inbox" | "messages")) => {
            let mut flags = parse_flags(
                rest,
                &[Flag("limit", Some('n'), true), Flag("pending", None, false), JSON],
            )?;
            let json = flags.has("json");
            no_extra(flags.positionals.get(1..).unwrap_or_default(), json)?;
            let limit = match flags.take("limit") {
                None => None,
                Some(text) => match text.parse::<usize>() {
                    Ok(limit) if limit > 0 => Some(limit),
                    _ => {
                        return Err(ArgError {
                            message: format!(
                                "Invalid --limit value '{text}': expected positive integer"
                            ),
                            json,
                        });
                    }
                },
            };
            done(
                Command::AgentInbox {
                    target: flags.positionals.first().cloned(),
                    limit,
                    pending: flags.has("pending"),
                },
                json,
            )
        }
        ("agent", verb) => fail(format!(
            "Unknown agent command '{}'. Expected: launch, list, send, reply, read, inbox, wait, whoami",
            verb.unwrap_or_default()
        )),

        ("schedule" | "schedules", Some("list") | None) if verb.is_some() || rest.is_empty() => {
            let mut flags = parse_flags(
                rest,
                &[
                    Flag("repo", Some('r'), true),
                    Flag("enabled", None, false),
                    Flag("paused", None, false),
                    JSON,
                ],
            )?;
            let json = flags.has("json");
            no_extra(&flags.positionals, json)?;
            let only_enabled = flags.has("enabled");
            let only_paused = flags.has("paused");
            if only_enabled && only_paused {
                return Err(ArgError {
                    message: "Cannot specify both --enabled and --paused".into(),
                    json,
                });
            }
            let enabled = if only_enabled {
                Some(true)
            } else if only_paused {
                Some(false)
            } else {
                None
            };
            done(Command::ScheduleList { repo: flags.take("repo"), enabled }, json)
        }
        ("schedule" | "schedules", Some("add")) => {
            let mut flags = parse_flags(rest, &SCHEDULE_SPEC_FLAGS)?;
            let json = flags.has("json");
            let Some(name) = flags.positionals.first().cloned() else {
                return Err(ArgError {
                    message: "Usage: tempest schedule add <name> --agent <claude|codex|pi|antigravity> --prompt <text> (--hourly <min>|--daily <HH:MM>|--weekdays <HH:MM>|--weekly <day@HH:MM>|--calendar <spec>) [options]".into(),
                    json,
                });
            };
            no_extra(&flags.positionals[1..], json)?;
            let worktree = flags.take("worktree");
            let new_worktree = flags.take("new-worktree");
            let base_branch = flags.take("base-branch");
            if worktree.is_some() && new_worktree.is_some() {
                return Err(ArgError {
                    message: "Specify either --worktree or --new-worktree, not both".into(),
                    json,
                });
            }
            if base_branch.is_some() && new_worktree.is_none() {
                return Err(ArgError {
                    message: "--base-branch requires --new-worktree".into(),
                    json,
                });
            }
            let Some(agent_raw) = flags.take("agent") else {
                return Err(ArgError {
                    message: "--agent <claude|codex|pi|antigravity> is required".into(),
                    json,
                });
            };
            let agent = scheduled_agent_kind(&agent_raw, json)?;
            let prompt = flags.take("prompt");
            let prompt_file = flags.take("prompt-file");
            if prompt.is_some() && prompt_file.is_some() {
                return Err(ArgError {
                    message: "Provide either --prompt or --prompt-file (not both)".into(),
                    json,
                });
            }
            if prompt.is_none() && prompt_file.is_none() {
                return Err(ArgError {
                    message: "--prompt <text> or --prompt-file <path|-> is required".into(),
                    json,
                });
            }
            let Some(cadence) = parse_cadence_flags(&mut flags, json)? else {
                return Err(ArgError {
                    message: "Specify when to run: --hourly <min>, --daily <HH:MM>, --weekdays <HH:MM>, --weekly <day@HH:MM>, or --calendar <spec>".into(),
                    json,
                });
            };
            let permission_mode = match flags.take("permission-mode") {
                Some(raw) => permission_mode_arg(&raw, json)?,
                None => PermissionMode::Default,
            };
            done(
                Command::ScheduleAdd {
                    name,
                    repo: flags.take("repo"),
                    worktree,
                    new_worktree,
                    base_branch,
                    agent,
                    model: flags.take("model"),
                    effort: flags.take("effort"),
                    permission_mode,
                    prompt,
                    prompt_file,
                    cadence,
                    enabled: !flags.has("paused"),
                },
                json,
            )
        }
        ("schedule" | "schedules", Some("edit")) => {
            let mut spec = SCHEDULE_SPEC_FLAGS.to_vec();
            spec.extend([
                Flag("name", None, true),
                Flag("enabled", None, false),
                Flag("clear-model", None, false),
                Flag("clear-effort", None, false),
            ]);
            let mut flags = parse_flags(rest, &spec)?;
            let json = flags.has("json");
            let Some(target) = flags.positionals.first().cloned() else {
                return Err(ArgError {
                    message: "Usage: tempest schedule edit <id|name> [options]".into(),
                    json,
                });
            };
            no_extra(&flags.positionals[1..], json)?;
            let worktree = flags.take("worktree");
            let new_worktree = flags.take("new-worktree");
            let base_branch = flags.take("base-branch");
            if worktree.is_some() && new_worktree.is_some() {
                return Err(ArgError {
                    message: "Specify either --worktree or --new-worktree, not both".into(),
                    json,
                });
            }
            let prompt = flags.take("prompt");
            let prompt_file = flags.take("prompt-file");
            if prompt.is_some() && prompt_file.is_some() {
                return Err(ArgError {
                    message: "Provide either --prompt or --prompt-file (not both)".into(),
                    json,
                });
            }
            let agent =
                flags.take("agent").map(|raw| scheduled_agent_kind(&raw, json)).transpose()?;
            let permission_mode = flags
                .take("permission-mode")
                .map(|raw| permission_mode_arg(&raw, json))
                .transpose()?;
            let cadence = parse_cadence_flags(&mut flags, json)?;
            let set_enabled = flags.has("enabled");
            let set_paused = flags.has("paused");
            if set_enabled && set_paused {
                return Err(ArgError {
                    message: "Cannot specify both --enabled and --paused".into(),
                    json,
                });
            }
            let enabled = if set_enabled {
                Some(true)
            } else if set_paused {
                Some(false)
            } else {
                None
            };
            let model =
                if flags.has("clear-model") { Some(None) } else { flags.take("model").map(Some) };
            let effort =
                if flags.has("clear-effort") { Some(None) } else { flags.take("effort").map(Some) };
            done(
                Command::ScheduleEdit {
                    target,
                    name: flags.take("name"),
                    repo: flags.take("repo"),
                    worktree,
                    new_worktree,
                    base_branch,
                    agent,
                    model,
                    effort,
                    permission_mode,
                    prompt,
                    prompt_file,
                    cadence,
                    enabled,
                },
                json,
            )
        }
        ("schedule" | "schedules", Some("remove" | "delete" | "rm")) => {
            let mut flags = parse_flags(rest, &[JSON])?;
            let json = flags.has("json");
            let Some(target) = flags.positionals.first().cloned() else {
                return Err(ArgError {
                    message: "Usage: tempest schedule remove <id|name> [--json]".into(),
                    json,
                });
            };
            no_extra(&flags.positionals[1..], json)?;
            done(Command::ScheduleRemove { target }, json)
        }
        ("schedule" | "schedules", Some("enable")) => {
            let mut flags = parse_flags(rest, &[JSON])?;
            let json = flags.has("json");
            let Some(target) = flags.positionals.first().cloned() else {
                return Err(ArgError {
                    message: "Usage: tempest schedule enable <id|name> [--json]".into(),
                    json,
                });
            };
            no_extra(&flags.positionals[1..], json)?;
            done(Command::ScheduleEnable { target }, json)
        }
        ("schedule" | "schedules", Some("disable" | "pause")) => {
            let mut flags = parse_flags(rest, &[JSON])?;
            let json = flags.has("json");
            let Some(target) = flags.positionals.first().cloned() else {
                return Err(ArgError {
                    message: "Usage: tempest schedule disable <id|name> [--json]".into(),
                    json,
                });
            };
            no_extra(&flags.positionals[1..], json)?;
            done(Command::ScheduleDisable { target }, json)
        }
        ("schedule" | "schedules", Some("run")) => {
            let mut flags = parse_flags(
                rest,
                &[Flag("scheduled", None, false), Flag("force", None, false), JSON],
            )?;
            let json = flags.has("json");
            let Some(target) = flags.positionals.first().cloned() else {
                return Err(ArgError {
                    message:
                        "Usage: tempest schedule run <id|name> [--scheduled] [--force] [--json]"
                            .into(),
                    json,
                });
            };
            no_extra(&flags.positionals[1..], json)?;
            done(
                Command::ScheduleRun {
                    target,
                    scheduled: flags.has("scheduled"),
                    force: flags.has("force"),
                },
                json,
            )
        }
        ("schedule" | "schedules", Some("history")) => {
            let mut flags = parse_flags(rest, &[Flag("limit", Some('n'), true), JSON])?;
            let json = flags.has("json");
            no_extra(flags.positionals.get(1..).unwrap_or_default(), json)?;
            let limit = match flags.take("limit") {
                None => None,
                Some(text) => match text.parse::<usize>() {
                    Ok(limit) if limit > 0 => Some(limit),
                    _ => {
                        return Err(ArgError {
                            message: format!(
                                "Invalid --limit value '{text}': expected positive integer"
                            ),
                            json,
                        });
                    }
                },
            };
            done(
                Command::ScheduleHistory { target: flags.positionals.first().cloned(), limit },
                json,
            )
        }
        ("schedule" | "schedules", verb) => fail(format!(
            "Unknown schedule command '{}'. Expected: list, add, edit, remove, enable, disable, run, history",
            verb.unwrap_or_default()
        )),

        ("sessions", verb) => {
            let words: Vec<&String> = args[1..].iter().filter(|arg| *arg != "--json").collect();
            match (verb.filter(|verb| *verb != "--json"), words.as_slice()) {
                (None | Some("list"), [] | [_]) => done(Command::SessionsList, json_hint),
                (Some("stop"), [_, rest @ ..]) => {
                    let all = rest.iter().any(|arg| *arg == "--all");
                    let id =
                        rest.iter().find(|arg| !arg.starts_with("--")).map(|id| id.to_string());
                    if !all && id.is_none() {
                        return fail("Usage: tempest sessions stop <id> | --all".into());
                    }
                    done(Command::SessionsStop { id, all }, json_hint)
                }
                _ => fail(
                    "Usage: tempest sessions [list] [--json] | tempest sessions stop <id> | --all"
                        .into(),
                ),
            }
        }

        (other, _) => fail(format!(
            "Unknown command '{other}'. Run `tempest --help` for usage or `tempest --skill` for the agent manual."
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(line: &str) -> Result<Parsed, ArgError> {
        let args: Vec<String> = line.split_whitespace().map(str::to_owned).collect();
        parse(&args)
    }

    fn command(line: &str) -> Command {
        run(line).unwrap_or_else(|error| panic!("{line}: {error}")).command
    }

    fn error(line: &str) -> String {
        run(line).unwrap_err().message
    }

    #[test]
    fn help_and_the_manual() {
        assert_eq!(command(""), Command::Help);
        assert_eq!(command("--help"), Command::Help);
        assert_eq!(command("help"), Command::Help);
        assert_eq!(command("--skill"), Command::Skill);
        assert_eq!(command("manual"), Command::Skill);
        assert!(error("frobnicate").starts_with("Unknown command 'frobnicate'"));
    }

    #[test]
    fn repos_and_worktrees() {
        assert_eq!(
            run("repo list --json").unwrap(),
            Parsed { command: Command::RepoList, json: true }
        );
        assert_eq!(error("repo"), "Unknown repo command ''. Expected: list");
        assert_eq!(error("repo list extra"), "Unexpected arguments: extra");
        assert_eq!(
            command("worktree list -r api"),
            Command::WorktreeList { repo: Some("api".into()) }
        );
        assert_eq!(
            command("worktree list --repo api"),
            Command::WorktreeList { repo: Some("api".into()) }
        );
        assert!(error("worktree list -r=api").starts_with("Unknown option: -r=api"));
    }

    #[test]
    fn the_names_from_before_worktrees_still_work() {
        assert_eq!(command("workspace list"), command("worktree list"));
        assert_eq!(command("workspace create x -r api"), command("worktree create x -r api"));
        assert_eq!(
            command("agent launch claude --workspace api"),
            command("agent launch claude --worktree api")
        );
        assert_eq!(command("agent list --workspace=api"), command("agent list -w api"));
        // `--workspace` is an option, not the value of `--prompt`.
        assert!(error("agent launch claude --prompt --workspace api").contains("--prompt"));
        // A mistake names the option as it was typed.
        assert_eq!(error("agent list --workspace"), "Missing value for --workspace");
    }

    #[test]
    fn creating_a_worktree_with_and_without_an_agent() {
        assert_eq!(
            command("worktree create fix-login --repo api -b main --use-existing-branch"),
            Command::WorktreeCreate {
                title: None,
                name: "fix-login".into(),
                repo: Some("api".into()),
                branch: Some("main".into()),
                use_existing_branch: true,
                launch: None,
            }
        );
        let Command::WorktreeCreate { launch: Some(launch), .. } =
            command("worktree create x --agent codex --prompt go --focus")
        else {
            panic!("expected an agent");
        };
        assert_eq!(launch.agent, Some(AgentKind::Codex));
        assert_eq!(launch.prompt.as_deref(), Some("go"));
        assert!(launch.focus);
        assert_eq!(error("worktree create"), "Usage: tempest worktree create <name> [options]");
        let Command::WorktreeCreate { title, .. } = command("worktree create x --title Login")
        else {
            panic!("not a create");
        };
        assert_eq!(title.as_deref(), Some("Login"));
    }

    #[test]
    fn giving_a_worktree_a_title_and_taking_it_away() {
        let words =
            |words: &[&str]| parse(&words.iter().map(|w| w.to_string()).collect::<Vec<_>>());
        assert_eq!(
            words(&["worktree", "title", "Fix login loop", "-w", "api"]).unwrap().command,
            Command::WorktreeTitle {
                title: Some("Fix login loop".into()),
                worktree: Some("api".into())
            }
        );
        assert_eq!(
            command("worktree title --clear"),
            Command::WorktreeTitle { title: None, worktree: None }
        );
        assert!(error("worktree title").starts_with("Usage: tempest worktree title"));
        assert!(error("worktree title x --clear").starts_with("Usage: tempest worktree title"));
        assert!(error("worktree create x --prompt go").ends_with("require --agent"));
        assert!(error("worktree create x --agent gpt").starts_with("Unsupported agent 'gpt'"));
    }

    #[test]
    fn launching_an_agent() {
        let Command::AgentLaunch { worktree, launch } = command(
            "agent launch claude review the diff -w api -m opus --effort=high --plan-mode --label Reviewer --no-header",
        ) else {
            panic!("expected a launch");
        };
        assert_eq!(worktree.as_deref(), Some("api"));
        assert_eq!(launch.prompt.as_deref(), Some("review the diff"));
        assert_eq!(
            (launch.model.as_deref(), launch.effort.as_deref()),
            (Some("opus"), Some("high"))
        );
        assert!(launch.plan_mode && launch.no_header && !launch.focus);
        assert_eq!(launch.label.as_deref(), Some("Reviewer"));

        let Command::AgentLaunch { launch, .. } = command("agent launch pi -") else { panic!() };
        assert_eq!(launch.prompt_file.as_deref(), Some("-"));
        assert_eq!(error("agent launch claude hello --prompt hi"), ONE_PROMPT);
        assert_eq!(error("agent launch claude --prompt hi --prompt-file f"), ONE_PROMPT);
        assert!(error("agent launch").starts_with("Usage: tempest agent launch"));
        assert!(error("agent launch gemini").starts_with("Unsupported agent 'gemini'"));
        assert_eq!(error("agent launch claude --model"), "Missing value for --model");
        // Another option is not a value; with `=` it is.
        assert_eq!(error("agent launch codex --prompt --json"), "Missing value for --prompt");
        assert_eq!(error("agent launch codex --prompt --"), "Missing value for --prompt");
        assert!(run("agent launch codex --prompt=--json").is_ok());
        assert!(run("agent launch codex --prompt -5").is_ok());
        assert_eq!(error("agent launch claude --speed 9"), "Unknown option: --speed");
    }

    #[test]
    fn sending_and_replying() {
        assert_eq!(
            command("agent send a1 keep going --from me --now"),
            Command::AgentSend {
                target: "a1".into(),
                message: Some("keep going".into()),
                from: Some("me".into()),
                no_header: false,
                raw: false,
                now: true,
                enter: true,
            }
        );
        let Command::AgentSend { message, raw, enter, .. } =
            command("agent send a1 --raw --no-enter -- -y --force")
        else {
            panic!()
        };
        assert_eq!(message.as_deref(), Some("-y --force"), "after -- everything is text");
        assert!(raw && !enter);
        assert!(matches!(command("agent send a1 -"), Command::AgentSend { message: None, .. }));
        assert!(matches!(
            command("agent send a1 --stdin"),
            Command::AgentSend { message: None, .. }
        ));
        assert_eq!(error("agent send a1"), "Provide a message argument or pass --stdin (or `-`)");
        assert_eq!(
            error("agent send a1 hi --stdin"),
            "Provide the message either positionally or via --stdin (not both)"
        );
        assert!(
            error("agent send a1 -y")
                .starts_with("Unknown option: -y (to send text that starts with '-'")
        );
        assert_eq!(error("agent send"), "Usage: tempest agent send <id> [message] [options]");

        assert_eq!(
            command("agent reply all done"),
            Command::AgentReply {
                message: Some("all done".into()),
                from: None,
                no_header: false,
                now: false
            }
        );
        assert!(error("agent reply").starts_with("Usage: tempest agent reply <message>"));
    }

    #[test]
    fn reading_waiting_and_the_inbox() {
        assert_eq!(
            command("agent read a1"),
            Command::AgentRead { target: "a1".into(), lines: 100, raw: false }
        );
        assert_eq!(
            command("agent read a1 --lines 20 --raw"),
            Command::AgentRead { target: "a1".into(), lines: 20, raw: true }
        );
        assert_eq!(
            error("agent read a1 --lines 0"),
            "Invalid --lines value '0': expected positive integer"
        );
        assert_eq!(
            command("agent wait a1"),
            Command::AgentWait {
                target: "a1".into(),
                timeout_sec: 300.0,
                wait_for: WaitTarget::Any
            }
        );
        assert_eq!(
            command("agent wait a1 --timeout 0 --for needs-input"),
            Command::AgentWait {
                target: "a1".into(),
                timeout_sec: 0.0,
                wait_for: WaitTarget::NeedsInput
            }
        );
        assert!(error("agent wait a1 --timeout -1").starts_with("Invalid --timeout value '-1'"));
        assert!(error("agent wait a1 --for soon").starts_with("Invalid --for value 'soon'"));
        assert_eq!(
            command("agent inbox"),
            Command::AgentInbox { target: None, limit: None, pending: false }
        );
        assert_eq!(
            command("agent messages a1 --limit 5 --pending"),
            Command::AgentInbox { target: Some("a1".into()), limit: Some(5), pending: true }
        );
        assert_eq!(command("agent whoami"), Command::AgentWhoami);
        assert_eq!(
            command("agent list --all -w api"),
            Command::AgentList { worktree: Some("api".into()), all: true }
        );
        assert!(error("agent dance").starts_with("Unknown agent command 'dance'"));
    }

    #[test]
    fn sessions() {
        assert_eq!(command("sessions"), Command::SessionsList);
        assert_eq!(
            run("sessions --json").unwrap(),
            Parsed { command: Command::SessionsList, json: true }
        );
        assert_eq!(command("sessions list"), Command::SessionsList);
        assert_eq!(
            command("sessions stop t1"),
            Command::SessionsStop { id: Some("t1".into()), all: false }
        );
        assert_eq!(command("sessions stop --all"), Command::SessionsStop { id: None, all: true });
        assert_eq!(error("sessions stop"), "Usage: tempest sessions stop <id> | --all");
        assert!(error("sessions purge").starts_with("Usage: tempest sessions [list]"));
    }

    #[test]
    fn json_errors_follow_the_json_flag() {
        assert!(run("agent read --json").unwrap_err().json);
        assert!(!run("agent read").unwrap_err().json);
        assert!(run("agent launch --json gemini").unwrap_err().json);
    }

    #[test]
    fn schedule_commands_parse_presets_custom_calendar_and_flags() {
        let added = run(
            "schedule add Nightly --agent claude --prompt Check --weekdays 09:00 --new-worktree nightly-{date} --base-branch main --model sonnet --effort high --permission-mode auto-edit --paused --json",
        )
        .unwrap();
        assert!(added.json);
        assert_eq!(
            added.command,
            Command::ScheduleAdd {
                name: "Nightly".into(),
                repo: None,
                worktree: None,
                new_worktree: Some("nightly-{date}".into()),
                base_branch: Some("main".into()),
                agent: ScheduledAgent::Claude,
                model: Some("sonnet".into()),
                effort: Some("high".into()),
                permission_mode: PermissionMode::AutoEdit,
                prompt: Some("Check".into()),
                prompt_file: None,
                cadence: ScheduleCadence::Weekdays { hour: 9, minute: 0 },
                enabled: false,
            }
        );

        let custom = run(
            "schedule add Monthly --agent codex --prompt Audit --calendar day=1,hour=8,minute=0 --calendar day=15,hour=8,minute=0",
        )
        .unwrap();
        match custom.command {
            Command::ScheduleAdd { cadence: ScheduleCadence::Custom { intervals }, .. } => {
                assert_eq!(intervals.len(), 2);
                assert_eq!(intervals[0].day, Some(1));
                assert_eq!(intervals[1].day, Some(15));
            }
            other => panic!("unexpected {other:?}"),
        }

        assert!(
            run("schedule add Bad --agent claude --prompt x --hourly 0 --daily 09:00").is_err()
        );
        assert!(
            run("schedule add Bad --agent claude --prompt x --daily 09:00 --worktree a --new-worktree b")
                .is_err()
        );
        assert!(
            run("schedule add Bad --agent claude --prompt x --daily 09:00 --base-branch main")
                .is_err()
        );

        assert_eq!(
            run("schedule run s-123 --scheduled --force").unwrap().command,
            Command::ScheduleRun { target: "s-123".into(), scheduled: true, force: true }
        );
        assert_eq!(
            run("schedule history s-123 --limit 10").unwrap().command,
            Command::ScheduleHistory { target: Some("s-123".into()), limit: Some(10) }
        );
        assert_eq!(
            run("schedule list --paused").unwrap().command,
            Command::ScheduleList { repo: None, enabled: Some(false) }
        );
    }
}

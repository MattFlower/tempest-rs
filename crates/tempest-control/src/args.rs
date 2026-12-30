//! The `tempest` command line: turning arguments into a [`Command`].
//! Flags, defaults and messages match Tempest 2.

use tempest_claude_cloud::SessionSource;
use tempest_core::agents::PermissionMode;
use tempest_core::browser::console::ConsoleFilter;
use tempest_core::browser::protocol::{CaptureRect, NavigateTarget};
use tempest_core::browser::snapshot::is_valid_ref;
use tempest_core::pr::understanding::ReviewAgentKind;
use tempest_core::schedule::{
    ScheduleCadence, ScheduledAgent, parse_calendar_interval, parse_hhmm, parse_weekly_spec,
};

use crate::types::{AgentKind, BaseSpec, ContestantSpec, WaitTarget};

/// What `tempest review stats` does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReviewStatsAction {
    Summary { redact: bool },
    Status,
    Export { output: Option<String>, redact: bool },
    Clear,
}

/// What `tempest review second-opinion` does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReviewSecondOpinionAction {
    Summary,
    Status,
    Clear,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ArchAction {
    Survivor {
        apply: bool,
        tree: String,
    },
    Garden {
        max_candidates: usize,
        dry_run: bool,
        runs_dir: Option<String>,
        html_out: Option<String>,
    },
    Init {
        deterministic: bool,
        dry_run: bool,
        no_freeze: bool,
        mermaid: Option<String>,
    },
    Scan {
        limit: Option<usize>,
        witness: bool,
    },
    Check {
        base: Option<String>,
        require_tight: bool,
    },
    Ratchet {
        freeze: bool,
    },
    Move {
        from: String,
        to: String,
        dry_run: bool,
    },
}

/// What the user asked for.
#[derive(Clone, Debug, PartialEq)]
pub enum Command {
    Help,
    /// The agent-readable manual.
    Skill,
    Arch {
        worktree: Option<String>,
        action: ArchAction,
    },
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
        from_pr: Option<String>,
        from_issue: Option<String>,
        /// `--place`: auto, here, or a host's name.
        place: Option<String>,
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
    /// Review the change in a worktree before a pull request.
    Review {
        base: Option<String>,
        worktree: Option<String>,
        request: Option<String>,
        request_file: Option<String>,
        agents: Vec<ReviewAgentKind>,
        /// Optional per-run override for the Change Review backend (`paid` or `local-omlx`).
        backend: Option<tempest_core::config::ChangeReviewBackend>,
        /// Also list what the review withheld.
        all: bool,
        /// Review the whole change, not only what was edited since the
        /// last review of it.
        full: bool,
    },
    /// Inspect or switch the persisted Change Review backend (`paid` or `local-omlx`).
    ReviewBackend {
        backend: Option<tempest_core::config::ChangeReviewBackend>,
        endpoint: Option<String>,
        clear_endpoint: bool,
        model: Option<String>,
        clear_model: bool,
    },
    /// Show a review that was run earlier.
    ReviewShow {
        id: String,
        all: bool,
    },
    /// Show a review's follow-up, or say what is to be done with it.
    ReviewFollowUp {
        id: String,
        finding: String,
        action: Option<String>,
        reference: Option<String>,
    },
    /// Inspect, export, or clear opt-in PR Review & Change Review statistics.
    ReviewStats {
        action: ReviewStatsAction,
    },
    /// Inspect status, summary, or clear local Change Review second-opinion shadow trial metrics.
    ReviewSecondOpinion {
        action: ReviewSecondOpinionAction,
    },
    RunFanOut {
        prompt: Option<String>,
        prompt_file: Option<String>,
        agents: Vec<ContestantSpec>,
        base: BaseSpec,
        name: Option<String>,
        repo: Option<String>,
        from: Option<String>,
        no_header: bool,
        /// `--place`: auto, here, or a host's name.
        place: Option<String>,
    },
    RunList {
        repo: Option<String>,
    },
    RunShow {
        id: String,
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
    BrowserList,
    BrowserOpen {
        url: String,
        focus: bool,
        ephemeral: bool,
    },
    BrowserNavigate {
        tab_id: String,
        target: NavigateTarget,
    },
    BrowserSnapshot {
        tab_id: String,
        selector: Option<String>,
        max_depth: Option<u32>,
        interactive_only: bool,
    },
    BrowserScreenshot {
        tab_id: String,
        element_ref: Option<String>,
        selector: Option<String>,
        rect: Option<CaptureRect>,
        save_path: Option<String>,
    },
    BrowserConsole {
        tab_id: String,
        level: ConsoleFilter,
        since: Option<u64>,
        clear: bool,
    },
    BrowserClick {
        tab_id: String,
        element_ref: Option<String>,
        selector: Option<String>,
        x: Option<f64>,
        y: Option<f64>,
    },
    BrowserType {
        tab_id: String,
        element_ref: Option<String>,
        selector: Option<String>,
        text: String,
        clear: bool,
        submit: bool,
    },
    BrowserPress {
        tab_id: String,
        key: String,
        element_ref: Option<String>,
    },
    BrowserWait {
        tab_id: String,
        selector: Option<String>,
        text: Option<String>,
        load: bool,
        network_idle: bool,
        timeout_ms: Option<u64>,
    },
    BrowserAskUser {
        tab_id: String,
        reason: String,
        url: Option<String>,
        timeout_secs: Option<u64>,
    },
    BrowserEval {
        tab_id: String,
        expression: String,
    },
    BrowserClose {
        tab_id: String,
    },
    BrowserForward {
        port: u16,
    },
    BrowserForwards,
    BrowserUnforward {
        port: u16,
    },
    CloudStatus,
    CloudList {
        source: Option<SessionSource>,
        archived: bool,
    },
    CloudShow {
        id: String,
        source: Option<SessionSource>,
    },
    CloudEvents {
        id: String,
        source: Option<SessionSource>,
    },
    CloudCreate {
        source: Option<SessionSource>,
        prompt: Option<String>,
        prompt_file: Option<String>,
        title: Option<String>,
        repo: Option<String>,
        branch: Option<String>,
        repo_token_env: Option<String>,
        model: Option<String>,
        agent_id: Option<String>,
        environment_id: Option<String>,
    },
    CloudSend {
        id: String,
        message: Option<String>,
        source: Option<SessionSource>,
    },
    CloudApprove {
        id: String,
        tool_use_id: String,
    },
    CloudDeny {
        id: String,
        tool_use_id: String,
        reason: Option<String>,
    },
    CloudInterrupt {
        id: String,
    },
    CloudArchive {
        id: String,
        source: Option<SessionSource>,
    },
    CloudAgents,
    CloudEnvironments {
        source: Option<SessionSource>,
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
    pub omlx: bool,
    pub label: Option<String>,
    pub from: Option<String>,
    pub no_header: bool,
    pub focus: bool,
    /// `Some(false)` when `--no-notify` is passed, `Some(true)` for `--no-notify=false`.
    pub notify_on_complete: Option<bool>,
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
        let mut taken = Vec::new();
        self.values.retain(|(flag, value)| {
            if *flag == name {
                taken.push(value.clone());
                false
            } else {
                true
            }
        });
        taken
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

const LAUNCH_FLAGS: [Flag; 11] = [
    Flag("prompt", Some('p'), true),
    Flag("prompt-file", None, true),
    Flag("model", Some('m'), true),
    Flag("effort", Some('e'), true),
    Flag("plan-mode", None, false),
    Flag("omlx", None, false),
    Flag("label", None, true),
    Flag("from", None, true),
    Flag("no-header", None, false),
    Flag("focus", None, false),
    Flag("no-notify", None, false),
];

fn launch_options(flags: &mut Flags, json: bool) -> Result<Launch, ArgError> {
    let launch = Launch {
        agent: None,
        prompt: flags.take("prompt"),
        prompt_file: flags.take("prompt-file"),
        model: flags.take("model"),
        effort: flags.take("effort"),
        plan_mode: flags.has("plan-mode"),
        omlx: flags.has("omlx"),
        label: flags.take("label"),
        from: flags.take("from"),
        no_header: flags.has("no-header"),
        focus: flags.has("focus"),
        notify_on_complete: flags.take("no-notify").map(|value| value != "true"),
    };
    if launch.prompt.is_some() && launch.prompt_file.is_some() {
        return Err(ArgError { message: ONE_PROMPT.to_owned(), json });
    }
    Ok(launch)
}

fn scheduled_agent_kind(text: &str, json: bool) -> Result<ScheduledAgent, ArgError> {
    ScheduledAgent::parse(text).ok_or_else(|| ArgError {
        message: format!(
            "Unsupported agent '{text}'. Expected one of: claude, codex, pi, antigravity, vibe"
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
    let normalized = match text.trim().to_ascii_lowercase().as_str() {
        "mistral-vibe" | "mistral_vibe" | "mistralvibe" | "mistral" => "vibe",
        _ => text,
    };
    AgentKind::parse(normalized).ok_or_else(|| ArgError {
        message: format!(
            "Unsupported agent '{text}'. Expected one of: claude, codex, pi, antigravity, vibe"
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
                Flag("from-pr", None, true),
                Flag("from-issue", None, true),
                Flag("title", None, true),
                Flag("place", None, true),
                Flag("agent", Some('a'), true),
                JSON,
            ];
            spec.extend(LAUNCH_FLAGS);
            let mut flags = parse_flags(rest, &spec)?;
            let json = flags.has("json");
            let from_pr = flags.take("from-pr").filter(|s| !s.trim().is_empty());
            let from_issue = flags.take("from-issue").filter(|s| !s.trim().is_empty());
            if from_pr.is_some() && from_issue.is_some() {
                return Err(ArgError {
                    message: "Pass either --from-pr or --from-issue, not both".into(),
                    json,
                });
            }
            let name = match flags.positionals.first().cloned() {
                Some(name) => {
                    no_extra(&flags.positionals[1..], json)?;
                    name
                }
                None if from_pr.is_some() || from_issue.is_some() => String::new(),
                None => {
                    return Err(ArgError {
                        message: "Usage: tempest worktree create <name> [options]".into(),
                        json,
                    });
                }
            };
            let branch = flags.take("branch");
            let use_existing_branch = flags.has("use-existing-branch");
            if from_pr.is_some() && (branch.is_some() || use_existing_branch) {
                return Err(ArgError {
                    message: "--from-pr cannot be combined with --branch or --use-existing-branch"
                        .into(),
                    json,
                });
            }
            if from_issue.is_some() && use_existing_branch {
                return Err(ArgError {
                    message: "--from-issue creates a new branch and cannot be combined with --use-existing-branch"
                        .into(),
                    json,
                });
            }
            let place = flags.take("place").filter(|place| !place.trim().is_empty());
            let agent = flags.take("agent").map(|agent| agent_kind(&agent, json)).transpose()?;
            let options = launch_options(&mut flags, json)?;
            let wants_agent = options.prompt.is_some()
                || options.prompt_file.is_some()
                || options.model.is_some()
                || options.effort.is_some()
                || options.plan_mode
                || options.omlx
                || options.label.is_some()
                || options.notify_on_complete.is_some();
            if agent.is_none() && wants_agent {
                return Err(ArgError {
                    message: "--prompt, --prompt-file, --model, --effort, --plan-mode, --omlx, --label and --no-notify require --agent".into(),
                    json,
                });
            }
            done(
                Command::WorktreeCreate {
                    name,
                    title: flags.take("title"),
                    repo: flags.take("repo"),
                    branch,
                    use_existing_branch,
                    from_pr,
                    from_issue,
                    place,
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
                        "Usage: tempest agent launch <claude|codex|pi|antigravity|vibe> [prompt] [options]"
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

        (
            "arch",
            Some(
                verb @ ("garden" | "apply" | "dismiss" | "init" | "scan" | "check" | "ratchet"
                | "move"),
            ),
        ) => {
            let mut spec = vec![Flag("worktree", None, true), JSON];
            match verb {
                "init" => spec.extend([
                    Flag("deterministic", None, false),
                    Flag("dry-run", None, false),
                    Flag("no-freeze", None, false),
                    Flag("mermaid", None, true),
                ]),
                "garden" => spec.extend([
                    Flag("max-candidates", None, true),
                    Flag("dry-run", None, false),
                    Flag("runs-dir", None, true),
                    Flag("html-out", None, true),
                ]),
                "scan" => spec.extend([Flag("limit", None, true), Flag("witness", None, false)]),
                "check" => {
                    spec.extend([Flag("base", None, true), Flag("require-tight", None, false)])
                }
                "ratchet" => {
                    spec.extend([Flag("freeze", None, false), Flag("tighten", None, false)])
                }
                "apply" | "dismiss" => (),
                _ => spec.push(Flag("dry-run", None, false)),
            }
            let optional_path: Vec<_> = rest
                .iter()
                .enumerate()
                .map(|(i, arg)| {
                    if verb == "init"
                        && arg == "--mermaid"
                        && rest.get(i + 1).is_none_or(|s| s.starts_with("--"))
                    {
                        "--mermaid=".to_owned()
                    } else {
                        arg.clone()
                    }
                })
                .collect();
            let mut flags = parse_flags(&optional_path, &spec)?;
            let json = flags.has("json");
            let action = match verb {
                "apply" | "dismiss" => {
                    let [tree] = flags.positionals.as_slice() else {
                        return fail(format!("Usage: tempest arch {verb} <gardener_worktree>"));
                    };
                    ArchAction::Survivor { apply: verb == "apply", tree: tree.clone() }
                }
                "init" => {
                    no_extra(&flags.positionals, json)?;
                    ArchAction::Init {
                        deterministic: flags.has("deterministic"),
                        dry_run: flags.has("dry-run"),
                        no_freeze: flags.has("no-freeze"),
                        mermaid: flags.take("mermaid"),
                    }
                }
                "garden" => {
                    no_extra(&flags.positionals, json)?;
                    let max_candidates = flags
                        .take("max-candidates")
                        .map(|n| n.parse())
                        .transpose()
                        .map_err(|_| ArgError {
                            message: "--max-candidates must be a nonnegative integer".into(),
                            json,
                        })?
                        .unwrap_or(1);
                    ArchAction::Garden {
                        max_candidates,
                        dry_run: flags.has("dry-run"),
                        runs_dir: flags.take("runs-dir"),
                        html_out: flags.take("html-out"),
                    }
                }
                "scan" => {
                    no_extra(&flags.positionals, json)?;
                    let limit =
                        flags.take("limit").map(|s| s.parse::<usize>()).transpose().map_err(
                            |_| ArgError {
                                message: "--limit must be a nonnegative integer".into(),
                                json,
                            },
                        )?;
                    ArchAction::Scan { limit, witness: flags.has("witness") }
                }
                "check" => {
                    no_extra(&flags.positionals, json)?;
                    ArchAction::Check {
                        base: flags.take("base"),
                        require_tight: flags.has("require-tight"),
                    }
                }
                "ratchet" => {
                    no_extra(&flags.positionals, json)?;
                    let freeze = flags.has("freeze");
                    if freeze == flags.has("tighten") {
                        return fail("Choose exactly one of --freeze and --tighten".into());
                    }
                    ArchAction::Ratchet { freeze }
                }
                _ => {
                    let [from, to] = flags.positionals.as_slice() else {
                        return fail("Usage: tempest arch move <from> <to> [--dry-run]".into());
                    };
                    ArchAction::Move {
                        from: from.clone(),
                        to: to.clone(),
                        dry_run: flags.has("dry-run"),
                    }
                }
            };
            done(Command::Arch { worktree: flags.take("worktree"), action }, json)
        }
        ("arch", _) => fail(
            "Expected tempest arch init, check, ratchet, move, scan, garden, apply or dismiss"
                .into(),
        ),
        ("review", Some("show")) => {
            let mut flags = parse_flags(rest, &[Flag("all", None, false), JSON])?;
            let json = flags.has("json");
            let Some(id) = flags.positionals.first().cloned() else {
                return Err(ArgError {
                    message: "Usage: tempest review show <review-id> [--all] [--json]".into(),
                    json,
                });
            };
            no_extra(&flags.positionals[1..], json)?;
            done(Command::ReviewShow { id, all: flags.has("all") }, json)
        }
        ("review", Some("follow-up")) => {
            let mut flags = parse_flags(rest, &[JSON])?;
            let json = flags.has("json");
            let mut given = flags.positionals.iter().cloned();
            let (Some(id), Some(finding)) = (given.next(), given.next()) else {
                return Err(ArgError {
                    message: "Usage: tempest review follow-up <review-id> <follow-up> [session|ticket|here|discard|undo] [<worktree, ticket or commit>] [--json]".into(),
                    json,
                });
            };
            let (action, reference) = (given.next(), given.next());
            no_extra(flags.positionals.get(4..).unwrap_or_default(), json)?;
            done(Command::ReviewFollowUp { id, finding, action, reference }, json)
        }
        ("review", Some("stats")) => {
            let sub = rest.first().map(String::as_str);
            match sub {
                Some("status") => {
                    let mut flags = parse_flags(&rest[1..], &[JSON])?;
                    let json = flags.has("json");
                    no_extra(&flags.positionals, json)?;
                    done(Command::ReviewStats { action: ReviewStatsAction::Status }, json)
                }
                Some("clear") => {
                    let mut flags = parse_flags(&rest[1..], &[JSON])?;
                    let json = flags.has("json");
                    no_extra(&flags.positionals, json)?;
                    done(Command::ReviewStats { action: ReviewStatsAction::Clear }, json)
                }
                Some("export") => {
                    let mut flags =
                        parse_flags(&rest[1..], &[Flag("unredacted", None, false), JSON])?;
                    let json = flags.has("json");
                    let output = flags.positionals.first().cloned();
                    if flags.positionals.len() > 1 {
                        no_extra(&flags.positionals[1..], json)?;
                    }
                    done(
                        Command::ReviewStats {
                            action: ReviewStatsAction::Export {
                                output,
                                redact: !flags.has("unredacted"),
                            },
                        },
                        json,
                    )
                }
                _ => {
                    let mut flags = parse_flags(rest, &[Flag("unredacted", None, false), JSON])?;
                    let json = flags.has("json");
                    no_extra(&flags.positionals, json)?;
                    done(
                        Command::ReviewStats {
                            action: ReviewStatsAction::Summary { redact: !flags.has("unredacted") },
                        },
                        json,
                    )
                }
            }
        }
        ("review", Some("second-opinion")) => {
            let sub = rest.first().map(String::as_str);
            match sub {
                Some("status") => {
                    let mut flags = parse_flags(&rest[1..], &[JSON])?;
                    let json = flags.has("json");
                    no_extra(&flags.positionals, json)?;
                    done(
                        Command::ReviewSecondOpinion { action: ReviewSecondOpinionAction::Status },
                        json,
                    )
                }
                Some("clear") => {
                    let mut flags = parse_flags(&rest[1..], &[JSON])?;
                    let json = flags.has("json");
                    no_extra(&flags.positionals, json)?;
                    done(
                        Command::ReviewSecondOpinion { action: ReviewSecondOpinionAction::Clear },
                        json,
                    )
                }
                _ => {
                    let mut flags = parse_flags(rest, &[JSON])?;
                    let json = flags.has("json");
                    no_extra(&flags.positionals, json)?;
                    done(
                        Command::ReviewSecondOpinion { action: ReviewSecondOpinionAction::Summary },
                        json,
                    )
                }
            }
        }
        ("review", Some("backend")) => {
            let spec = [
                Flag("endpoint", None, true),
                Flag("clear-endpoint", None, false),
                Flag("model", None, true),
                Flag("clear-model", None, false),
                JSON,
            ];
            let mut flags = parse_flags(rest, &spec)?;
            let json = flags.has("json");
            let backend = match flags.positionals.first() {
                None => None,
                Some(raw) => {
                    let Some(parsed) = tempest_core::config::ChangeReviewBackend::from_cli_key(raw)
                    else {
                        return Err(ArgError {
                            message: format!(
                                "'{raw}' is not a valid Change Review backend. Expected: paid, local-omlx"
                            ),
                            json,
                        });
                    };
                    Some(parsed)
                }
            };
            if flags.positionals.len() > 1 {
                no_extra(&flags.positionals[1..], json)?;
            }
            let endpoint = flags.take("endpoint");
            let clear_endpoint = flags.has("clear-endpoint");
            if endpoint.is_some() && clear_endpoint {
                return Err(ArgError {
                    message: "Use --endpoint or --clear-endpoint, not both.".into(),
                    json,
                });
            }
            let model = flags.take("model");
            let clear_model = flags.has("clear-model");
            if model.is_some() && clear_model {
                return Err(ArgError {
                    message: "Use --model or --clear-model, not both.".into(),
                    json,
                });
            }
            done(
                Command::ReviewBackend { backend, endpoint, clear_endpoint, model, clear_model },
                json,
            )
        }
        ("review", _) => {
            let spec = [
                Flag("base", Some('b'), true),
                Flag("worktree", Some('w'), true),
                Flag("request", None, true),
                Flag("request-file", None, true),
                Flag("agent", Some('a'), true),
                Flag("backend", None, true),
                Flag("all", None, false),
                Flag("full", None, false),
                JSON,
            ];
            // No verb: everything after `review` is an option.
            let mut flags = parse_flags(&args[1..], &spec)?;
            let json = flags.has("json");
            no_extra(&flags.positionals, json)?;
            let request = flags.take("request");
            let request_file = flags.take("request-file");
            if request.is_some() && request_file.is_some() {
                return Err(ArgError {
                    message: "Give the request with --request or --request-file, not both.".into(),
                    json,
                });
            }
            let backend = match flags.take("backend") {
                None => None,
                Some(raw) => {
                    let Some(parsed) =
                        tempest_core::config::ChangeReviewBackend::from_cli_key(&raw)
                    else {
                        return Err(ArgError {
                            message: format!(
                                "'{raw}' is not a valid Change Review backend. Expected: paid, local-omlx"
                            ),
                            json,
                        });
                    };
                    Some(parsed)
                }
            };
            let mut agents = Vec::new();
            for raw in flags.take_all("agent") {
                let name = raw.trim().to_ascii_lowercase();
                let Some(agent) = ReviewAgentKind::ALL.into_iter().find(|agent| {
                    agent.as_str() == name
                        || (name == "agy" && agent.as_str() == "antigravity")
                        || (matches!(
                            name.as_str(),
                            "mistral-vibe" | "mistral_vibe" | "mistralvibe" | "mistral"
                        ) && agent.as_str() == "vibe")
                }) else {
                    return Err(ArgError {
                        message: format!(
                            "'{raw}' cannot review. Expected: claude, codex, antigravity, vibe"
                        ),
                        json,
                    });
                };
                agents.push(agent);
            }
            if agents.len() > 2 {
                return Err(ArgError {
                    message: "A review has two reviewers: give --agent at most twice.".into(),
                    json,
                });
            }
            done(
                Command::Review {
                    base: flags.take("base"),
                    worktree: flags.take("worktree"),
                    request,
                    request_file,
                    agents,
                    backend,
                    all: flags.has("all"),
                    full: flags.has("full"),
                },
                json,
            )
        }

        ("run", Some("fan-out")) => {
            let spec = [
                Flag("prompt", Some('p'), true),
                Flag("prompt-file", None, true),
                Flag("agent", Some('a'), true),
                Flag("base", Some('b'), true),
                Flag("name", Some('n'), true),
                Flag("repo", Some('r'), true),
                Flag("from", None, true),
                Flag("no-header", None, false),
                Flag("place", None, true),
                JSON,
            ];
            let mut flags = parse_flags(rest, &spec)?;
            let json = flags.has("json");
            let mut prompt = flags.take("prompt");
            let mut prompt_file = flags.take("prompt-file");
            if prompt.is_some() && prompt_file.is_some() {
                return Err(ArgError { message: ONE_PROMPT.to_owned(), json });
            }
            if !flags.positionals.is_empty() {
                if prompt.is_some() || prompt_file.is_some() {
                    return Err(ArgError { message: ONE_PROMPT.to_owned(), json });
                }
                if flags.positionals.len() == 1 && flags.positionals[0] == "-" {
                    prompt_file = Some("-".to_owned());
                } else {
                    prompt = Some(flags.positionals.join(" "));
                }
            }
            if prompt.is_none() && prompt_file.is_none() {
                return Err(ArgError {
                    message: "Usage: tempest run fan-out --prompt <text> --agent <agent[:model[:effort]]> --agent <...> [--base <trunk|head|ref>] [--name <name>] [--repo <id|name>] [--place <auto|here|host>] [--json]".into(),
                    json,
                });
            }
            let raw_agents = flags.take_all("agent");
            let mut agents = Vec::with_capacity(raw_agents.len());
            for raw in raw_agents {
                let parsed =
                    ContestantSpec::parse(&raw).map_err(|message| ArgError { message, json })?;
                agents.push(parsed);
            }
            let base = match flags.take("base") {
                None => BaseSpec::Trunk,
                Some(raw) => {
                    BaseSpec::parse_cli(&raw).map_err(|message| ArgError { message, json })?
                }
            };
            done(
                Command::RunFanOut {
                    prompt,
                    prompt_file,
                    agents,
                    base,
                    name: flags.take("name"),
                    repo: flags.take("repo"),
                    from: flags.take("from"),
                    no_header: flags.has("no-header"),
                    place: flags.take("place").filter(|place| !place.trim().is_empty()),
                },
                json,
            )
        }
        ("run", Some("list")) => {
            let mut flags = parse_flags(rest, &[Flag("repo", Some('r'), true), JSON])?;
            let json = flags.has("json");
            no_extra(&flags.positionals, json)?;
            done(Command::RunList { repo: flags.take("repo") }, json)
        }
        ("run", Some("show")) => {
            let mut flags = parse_flags(rest, &[JSON])?;
            let json = flags.has("json");
            let Some(id) = flags.positionals.first().cloned() else {
                return Err(ArgError {
                    message: "Usage: tempest run show <run-id> [--json]".into(),
                    json,
                });
            };
            no_extra(&flags.positionals[1..], json)?;
            done(Command::RunShow { id }, json)
        }
        ("run", verb) => fail(format!(
            "Unknown run command '{}'. Expected: fan-out, list, show",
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
                    message: "Usage: tempest schedule add <name> --agent <claude|codex|pi|antigravity|vibe> --prompt <text> (--hourly <min>|--daily <HH:MM>|--weekdays <HH:MM>|--weekly <day@HH:MM>|--calendar <spec>) [options]".into(),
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
                    message: "--agent <claude|codex|pi|antigravity|vibe> is required".into(),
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

        ("browser", Some("list" | "tabs")) => {
            let mut flags = parse_flags(rest, &[JSON])?;
            let json = flags.has("json");
            no_extra(&flags.positionals, json)?;
            done(Command::BrowserList, json)
        }
        ("browser", Some("open")) => {
            let mut flags = parse_flags(
                rest,
                &[Flag("focus", None, false), Flag("ephemeral", None, false), JSON],
            )?;
            let json = flags.has("json");
            let Some(url) = flags.positionals.first().cloned() else {
                return Err(ArgError {
                    message: "Usage: tempest browser open <url> [--focus] [--ephemeral] [--json]"
                        .into(),
                    json,
                });
            };
            no_extra(&flags.positionals[1..], json)?;
            done(
                Command::BrowserOpen {
                    url,
                    focus: flags.has("focus"),
                    ephemeral: flags.has("ephemeral"),
                },
                json,
            )
        }
        ("browser", Some("navigate")) => {
            let mut flags = parse_flags(rest, &[JSON])?;
            let json = flags.has("json");
            let [tab_id, dest] = flags.positionals.as_slice() else {
                return Err(ArgError {
                    message: "Usage: tempest browser navigate <tab_id> <url|back|forward|reload> [--json]".into(),
                    json,
                });
            };
            let target = match dest.trim().to_ascii_lowercase().as_str() {
                "back" => NavigateTarget::Back,
                "forward" => NavigateTarget::Forward,
                "reload" => NavigateTarget::Reload,
                _ => NavigateTarget::Url { url: dest.clone() },
            };
            done(Command::BrowserNavigate { tab_id: tab_id.clone(), target }, json)
        }
        ("browser", Some("snapshot")) => {
            let mut flags = parse_flags(
                rest,
                &[
                    Flag("selector", None, true),
                    Flag("max-depth", None, true),
                    Flag("interactive-only", None, false),
                    JSON,
                ],
            )?;
            let json = flags.has("json");
            let Some(tab_id) = flags.positionals.first().cloned() else {
                return Err(ArgError {
                    message: "Usage: tempest browser snapshot <tab_id> [--selector <css>] [--max-depth <n>] [--interactive-only] [--json]".into(),
                    json,
                });
            };
            no_extra(&flags.positionals[1..], json)?;
            let max_depth = match flags.take("max-depth") {
                None => None,
                Some(raw) => match raw.parse::<u32>() {
                    Ok(n) if n > 0 => Some(n),
                    _ => {
                        return Err(ArgError {
                            message: format!(
                                "Invalid --max-depth '{raw}': expected positive integer"
                            ),
                            json,
                        });
                    }
                },
            };
            done(
                Command::BrowserSnapshot {
                    tab_id,
                    selector: flags.take("selector"),
                    max_depth,
                    interactive_only: flags.has("interactive-only"),
                },
                json,
            )
        }
        ("browser", Some("screenshot")) => {
            let mut flags = parse_flags(
                rest,
                &[
                    Flag("ref", None, true),
                    Flag("selector", None, true),
                    Flag("rect", None, true),
                    Flag("save", None, true),
                    JSON,
                ],
            )?;
            let json = flags.has("json");
            let Some(tab_id) = flags.positionals.first().cloned() else {
                return Err(ArgError {
                    message: "Usage: tempest browser screenshot <tab_id> [--ref <eN> | --selector <css> | --rect x,y,w,h] [--save <path>] [--json]".into(),
                    json,
                });
            };
            no_extra(&flags.positionals[1..], json)?;
            let element_ref = flags.take("ref");
            if let Some(ref r) = element_ref
                && !is_valid_ref(r)
            {
                return Err(ArgError {
                    message: format!("Invalid --ref '{r}': expected format like e1, e2"),
                    json,
                });
            }
            let rect = match flags.take("rect") {
                None => None,
                Some(raw) => Some(parse_rect_csv(&raw, json)?),
            };
            done(
                Command::BrowserScreenshot {
                    tab_id,
                    element_ref,
                    selector: flags.take("selector"),
                    rect,
                    save_path: flags.take("save"),
                },
                json,
            )
        }
        ("browser", Some("console")) => {
            let mut flags = parse_flags(
                rest,
                &[
                    Flag("level", None, true),
                    Flag("since", None, true),
                    Flag("clear", None, false),
                    JSON,
                ],
            )?;
            let json = flags.has("json");
            let Some(tab_id) = flags.positionals.first().cloned() else {
                return Err(ArgError {
                    message: "Usage: tempest browser console <tab_id> [--level error|warn|log|all] [--since <seq>] [--clear] [--json]".into(),
                    json,
                });
            };
            no_extra(&flags.positionals[1..], json)?;
            let level = match flags.take("level") {
                None => ConsoleFilter::All,
                Some(raw) => ConsoleFilter::parse(&raw).ok_or_else(|| ArgError {
                    message: format!("Invalid --level '{raw}': expected all, error, warn, or log"),
                    json,
                })?,
            };
            let since = match flags.take("since") {
                None => None,
                Some(raw) => Some(raw.parse::<u64>().map_err(|_| ArgError {
                    message: format!("Invalid --since '{raw}': expected non-negative integer"),
                    json,
                })?),
            };
            done(Command::BrowserConsole { tab_id, level, since, clear: flags.has("clear") }, json)
        }
        ("browser", Some("click")) => {
            let mut flags = parse_flags(
                rest,
                &[
                    Flag("ref", None, true),
                    Flag("selector", None, true),
                    Flag("x", None, true),
                    Flag("y", None, true),
                    JSON,
                ],
            )?;
            let json = flags.has("json");
            let Some(tab_id) = flags.positionals.first().cloned() else {
                return Err(ArgError {
                    message: "Usage: tempest browser click <tab_id> (--ref <eN> | --selector <css> | --x <x> --y <y>) [--json]".into(),
                    json,
                });
            };
            no_extra(&flags.positionals[1..], json)?;
            let element_ref = flags.take("ref");
            if let Some(ref r) = element_ref
                && !is_valid_ref(r)
            {
                return Err(ArgError {
                    message: format!("Invalid --ref '{r}': expected format like e1, e2"),
                    json,
                });
            }
            let selector = flags.take("selector");
            let x = parse_opt_f64(flags.take("x"), "--x", json)?;
            let y = parse_opt_f64(flags.take("y"), "--y", json)?;
            if x.is_some() != y.is_some() {
                return Err(ArgError {
                    message: "--x and --y must be passed together".into(),
                    json,
                });
            }
            if element_ref.is_none() && selector.is_none() && x.is_none() {
                return Err(ArgError {
                    message: "Specify one of --ref, --selector, or --x and --y".into(),
                    json,
                });
            }
            done(Command::BrowserClick { tab_id, element_ref, selector, x, y }, json)
        }
        ("browser", Some(sub @ ("type" | "fill"))) => {
            let mut flags = parse_flags(
                rest,
                &[
                    Flag("ref", None, true),
                    Flag("selector", None, true),
                    Flag("clear", None, false),
                    Flag("submit", None, false),
                    JSON,
                ],
            )?;
            let json = flags.has("json");
            if flags.positionals.len() < 2 {
                return Err(ArgError {
                    message: "Usage: tempest browser type <tab_id> (--ref <eN> | --selector <css>) <text> [--clear] [--submit] [--json]".into(),
                    json,
                });
            }
            let tab_id = flags.positionals[0].clone();
            let text = flags.positionals[1..].join(" ");
            let element_ref = flags.take("ref");
            if let Some(ref r) = element_ref
                && !is_valid_ref(r)
            {
                return Err(ArgError {
                    message: format!("Invalid --ref '{r}': expected format like e1, e2"),
                    json,
                });
            }
            let selector = flags.take("selector");
            if element_ref.is_none() && selector.is_none() {
                return Err(ArgError {
                    message: "Specify either --ref or --selector".into(),
                    json,
                });
            }
            done(
                Command::BrowserType {
                    tab_id,
                    element_ref,
                    selector,
                    text,
                    clear: sub == "fill" || flags.has("clear"),
                    submit: flags.has("submit"),
                },
                json,
            )
        }
        ("browser", Some("press")) => {
            let mut flags = parse_flags(rest, &[Flag("ref", None, true), JSON])?;
            let json = flags.has("json");
            let [tab_id, key] = flags.positionals.as_slice() else {
                return Err(ArgError {
                    message: "Usage: tempest browser press <tab_id> <key> [--ref <eN>] [--json]"
                        .into(),
                    json,
                });
            };
            let (tab_id, key) = (tab_id.clone(), key.clone());
            let element_ref = flags.take("ref");
            if let Some(ref r) = element_ref
                && !is_valid_ref(r)
            {
                return Err(ArgError {
                    message: format!("Invalid --ref '{r}': expected format like e1, e2"),
                    json,
                });
            }
            done(Command::BrowserPress { tab_id, key, element_ref }, json)
        }
        ("browser", Some("wait")) => {
            let mut flags = parse_flags(
                rest,
                &[
                    Flag("selector", None, true),
                    Flag("text", None, true),
                    Flag("load", None, false),
                    Flag("network-idle", None, false),
                    Flag("timeout", None, true),
                    JSON,
                ],
            )?;
            let json = flags.has("json");
            let Some(tab_id) = flags.positionals.first().cloned() else {
                return Err(ArgError {
                    message: "Usage: tempest browser wait <tab_id> [--selector <css>] [--text <str>] [--load] [--network-idle] [--timeout <ms>] [--json]".into(),
                    json,
                });
            };
            no_extra(&flags.positionals[1..], json)?;
            let selector = flags.take("selector");
            let text = flags.take("text");
            let load = flags.has("load");
            let network_idle = flags.has("network-idle");
            if selector.is_none() && text.is_none() && !load && !network_idle {
                return Err(ArgError {
                    message:
                        "Specify at least one of --selector, --text, --load, or --network-idle"
                            .into(),
                    json,
                });
            }
            let timeout_ms = match flags.take("timeout") {
                None => None,
                Some(raw) => Some(raw.parse::<u64>().map_err(|_| ArgError {
                    message: format!("Invalid --timeout '{raw}': expected milliseconds integer"),
                    json,
                })?),
            };
            done(
                Command::BrowserWait { tab_id, selector, text, load, network_idle, timeout_ms },
                json,
            )
        }
        ("browser", Some("ask-user")) => {
            let mut flags =
                parse_flags(rest, &[Flag("url", None, true), Flag("timeout", None, true), JSON])?;
            let json = flags.has("json");
            if flags.positionals.len() < 2 {
                return Err(ArgError {
                    message: "Usage: tempest browser ask-user <tab_id> <reason> [--url <url>] [--timeout <sec>] [--json]".into(),
                    json,
                });
            }
            let tab_id = flags.positionals[0].clone();
            let reason = flags.positionals[1..].join(" ");
            let timeout_secs = match flags.take("timeout") {
                None => None,
                Some(raw) => Some(raw.parse::<u64>().map_err(|_| ArgError {
                    message: format!("Invalid --timeout '{raw}': expected seconds integer"),
                    json,
                })?),
            };
            done(
                Command::BrowserAskUser { tab_id, reason, url: flags.take("url"), timeout_secs },
                json,
            )
        }
        ("browser", Some("eval")) => {
            let mut flags = parse_flags(rest, &[JSON])?;
            let json = flags.has("json");
            if flags.positionals.len() < 2 {
                return Err(ArgError {
                    message: "Usage: tempest browser eval <tab_id> <expression> [--json]".into(),
                    json,
                });
            }
            let tab_id = flags.positionals[0].clone();
            let expression = flags.positionals[1..].join(" ");
            done(Command::BrowserEval { tab_id, expression }, json)
        }
        ("browser", Some("close")) => {
            let mut flags = parse_flags(rest, &[JSON])?;
            let json = flags.has("json");
            let Some(tab_id) = flags.positionals.first().cloned() else {
                return Err(ArgError {
                    message: "Usage: tempest browser close <tab_id> [--json]".into(),
                    json,
                });
            };
            no_extra(&flags.positionals[1..], json)?;
            done(Command::BrowserClose { tab_id }, json)
        }
        ("browser", Some("forward")) => {
            let mut flags = parse_flags(rest, &[JSON])?;
            let json = flags.has("json");
            let Some(raw_port) = flags.positionals.first() else {
                return Err(ArgError {
                    message: "Usage: tempest browser forward <port> [--json]".into(),
                    json,
                });
            };
            no_extra(&flags.positionals[1..], json)?;
            let port = parse_port_arg(raw_port, json)?;
            done(Command::BrowserForward { port }, json)
        }
        ("browser", Some("forwards")) => {
            let mut flags = parse_flags(rest, &[JSON])?;
            let json = flags.has("json");
            no_extra(&flags.positionals, json)?;
            done(Command::BrowserForwards, json)
        }
        ("browser", Some("unforward")) => {
            let mut flags = parse_flags(rest, &[JSON])?;
            let json = flags.has("json");
            let Some(raw_port) = flags.positionals.first() else {
                return Err(ArgError {
                    message: "Usage: tempest browser unforward <port> [--json]".into(),
                    json,
                });
            };
            no_extra(&flags.positionals[1..], json)?;
            let port = parse_port_arg(raw_port, json)?;
            done(Command::BrowserUnforward { port }, json)
        }
        ("browser", verb) => fail(format!(
            "Unknown browser command '{}'. Expected: list, open, navigate, snapshot, screenshot, console, click, type, fill, press, wait, ask-user, eval, close, forward, forwards, unforward",
            verb.unwrap_or_default()
        )),

        ("cloud", Some("status")) => {
            let mut flags = parse_flags(rest, &[JSON])?;
            let json = flags.has("json");
            no_extra(&flags.positionals, json)?;
            done(Command::CloudStatus, json)
        }
        ("cloud", Some("list") | None) => {
            let mut flags = parse_flags(
                rest,
                &[Flag("source", Some('s'), true), Flag("archived", None, false), JSON],
            )?;
            let json = flags.has("json");
            no_extra(&flags.positionals, json)?;
            let source = parse_cloud_source(flags.take("source"), json)?;
            done(Command::CloudList { source, archived: flags.has("archived") }, json)
        }
        ("cloud", Some("show")) => {
            let mut flags = parse_flags(rest, &[Flag("source", Some('s'), true), JSON])?;
            let json = flags.has("json");
            let Some(id) = flags.positionals.first().cloned() else {
                return Err(ArgError {
                    message:
                        "Usage: tempest cloud show <session_id> [--source cloud|managed] [--json]"
                            .into(),
                    json,
                });
            };
            no_extra(&flags.positionals[1..], json)?;
            let source = parse_cloud_source(flags.take("source"), json)?;
            done(Command::CloudShow { id, source }, json)
        }
        ("cloud", Some("events")) => {
            let mut flags = parse_flags(rest, &[Flag("source", Some('s'), true), JSON])?;
            let json = flags.has("json");
            let Some(id) = flags.positionals.first().cloned() else {
                return Err(ArgError {
                    message:
                        "Usage: tempest cloud events <session_id> [--source cloud|managed] [--json]"
                            .into(),
                    json,
                });
            };
            no_extra(&flags.positionals[1..], json)?;
            let source = parse_cloud_source(flags.take("source"), json)?;
            done(Command::CloudEvents { id, source }, json)
        }
        ("cloud", Some("create")) => {
            let mut flags = parse_flags(
                rest,
                &[
                    Flag("source", Some('s'), true),
                    Flag("prompt", Some('p'), true),
                    Flag("prompt-file", None, true),
                    Flag("title", None, true),
                    Flag("repo", None, true),
                    Flag("branch", None, true),
                    Flag("repo-token-env", None, true),
                    Flag("model", Some('m'), true),
                    Flag("agent", None, true),
                    Flag("env", None, true),
                    Flag("environment", None, true),
                    JSON,
                ],
            )?;
            let json = flags.has("json");
            let source = parse_cloud_source(flags.take("source"), json)?;
            let mut prompt = flags.take("prompt");
            let prompt_file = flags.take("prompt-file");
            if prompt.is_some() && prompt_file.is_some() {
                return Err(ArgError { message: ONE_PROMPT.to_owned(), json });
            }
            if prompt.is_none() && prompt_file.is_none() && !flags.positionals.is_empty() {
                prompt = Some(flags.positionals.join(" "));
            } else if !flags.positionals.is_empty() {
                no_extra(&flags.positionals, json)?;
            }
            let environment_id = flags.take("env").or_else(|| flags.take("environment"));
            done(
                Command::CloudCreate {
                    source,
                    prompt,
                    prompt_file,
                    title: flags.take("title"),
                    repo: flags.take("repo"),
                    branch: flags.take("branch"),
                    repo_token_env: flags.take("repo-token-env"),
                    model: flags.take("model"),
                    agent_id: flags.take("agent"),
                    environment_id,
                },
                json,
            )
        }
        ("cloud", Some("send")) => {
            let mut flags = parse_flags(
                rest,
                &[Flag("source", Some('s'), true), Flag("stdin", None, false), JSON],
            )?;
            let json = flags.has("json");
            let Some(id) = flags.positionals.first().cloned() else {
                return Err(ArgError {
                    message: "Usage: tempest cloud send <session_id> [message] [--source cloud|managed] [--stdin] [--json]".into(),
                    json,
                });
            };
            let source = parse_cloud_source(flags.take("source"), json)?;
            let message = if flags.has("stdin") {
                no_extra(&flags.positionals[1..], json)?;
                None
            } else if flags.positionals.len() > 1 {
                Some(flags.positionals[1..].join(" "))
            } else {
                None
            };
            done(Command::CloudSend { id, message, source }, json)
        }
        ("cloud", Some("approve")) => {
            let mut flags = parse_flags(rest, &[JSON])?;
            let json = flags.has("json");
            if flags.positionals.len() != 2 {
                return Err(ArgError {
                    message: "Usage: tempest cloud approve <session_id> <tool_use_id> [--json]"
                        .into(),
                    json,
                });
            }
            done(
                Command::CloudApprove {
                    id: flags.positionals[0].clone(),
                    tool_use_id: flags.positionals[1].clone(),
                },
                json,
            )
        }
        ("cloud", Some("deny")) => {
            let mut flags = parse_flags(rest, &[Flag("reason", None, true), JSON])?;
            let json = flags.has("json");
            if flags.positionals.len() != 2 {
                return Err(ArgError {
                    message: "Usage: tempest cloud deny <session_id> <tool_use_id> [--reason <text>] [--json]".into(),
                    json,
                });
            }
            done(
                Command::CloudDeny {
                    id: flags.positionals[0].clone(),
                    tool_use_id: flags.positionals[1].clone(),
                    reason: flags.take("reason"),
                },
                json,
            )
        }
        ("cloud", Some("interrupt")) => {
            let mut flags = parse_flags(rest, &[JSON])?;
            let json = flags.has("json");
            let Some(id) = flags.positionals.first().cloned() else {
                return Err(ArgError {
                    message: "Usage: tempest cloud interrupt <session_id> [--json]".into(),
                    json,
                });
            };
            no_extra(&flags.positionals[1..], json)?;
            done(Command::CloudInterrupt { id }, json)
        }
        ("cloud", Some("archive")) => {
            let mut flags = parse_flags(rest, &[Flag("source", Some('s'), true), JSON])?;
            let json = flags.has("json");
            let Some(id) = flags.positionals.first().cloned() else {
                return Err(ArgError {
                    message: "Usage: tempest cloud archive <session_id> [--source cloud|managed] [--json]".into(),
                    json,
                });
            };
            no_extra(&flags.positionals[1..], json)?;
            let source = parse_cloud_source(flags.take("source"), json)?;
            done(Command::CloudArchive { id, source }, json)
        }
        ("cloud", Some("agents")) => {
            let mut flags = parse_flags(rest, &[JSON])?;
            let json = flags.has("json");
            no_extra(&flags.positionals, json)?;
            done(Command::CloudAgents, json)
        }
        ("cloud", Some("environments")) => {
            let mut flags = parse_flags(rest, &[Flag("source", Some('s'), true), JSON])?;
            let json = flags.has("json");
            no_extra(&flags.positionals, json)?;
            let source = parse_cloud_source(flags.take("source"), json)?;
            done(Command::CloudEnvironments { source }, json)
        }
        ("cloud", verb) => fail(format!(
            "Unknown cloud command '{}'. Expected: status, list, show, events, create, send, approve, deny, interrupt, archive, agents, environments",
            verb.unwrap_or_default()
        )),

        (other, _) => fail(format!(
            "Unknown command '{other}'. Run `tempest --help` for usage or `tempest --skill` for the agent manual."
        )),
    }
}

fn parse_cloud_source(raw: Option<String>, json: bool) -> Result<Option<SessionSource>, ArgError> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    SessionSource::parse(&raw).map(Some).ok_or_else(|| ArgError {
        message: format!("Invalid --source '{raw}'. Expected one of: cloud, managed"),
        json,
    })
}

fn parse_port_arg(raw: &str, json: bool) -> Result<u16, ArgError> {
    let trimmed = raw.trim();
    match trimmed.parse::<u16>() {
        Ok(port) if port > 0 => Ok(port),
        _ => Err(ArgError {
            message: format!("Invalid port '{raw}': expected integer 1..=65535"),
            json,
        }),
    }
}

fn parse_opt_f64(raw: Option<String>, flag: &str, json: bool) -> Result<Option<f64>, ArgError> {
    match raw {
        None => Ok(None),
        Some(text) => match text.parse::<f64>() {
            Ok(v) if v.is_finite() => Ok(Some(v)),
            _ => {
                Err(ArgError { message: format!("Invalid {flag} '{text}': expected number"), json })
            }
        },
    }
}

fn parse_rect_csv(raw: &str, json: bool) -> Result<CaptureRect, ArgError> {
    let parts: Vec<&str> = raw.split(',').collect();
    if parts.len() != 4 {
        return Err(ArgError {
            message: format!("Invalid --rect '{raw}': expected x,y,w,h"),
            json,
        });
    }
    let nums: Result<Vec<f64>, _> = parts.iter().map(|p| p.trim().parse::<f64>()).collect();
    let Ok(nums) = nums else {
        return Err(ArgError {
            message: format!("Invalid --rect '{raw}': expected four finite numbers x,y,w,h"),
            json,
        });
    };
    if nums.iter().any(|n| !n.is_finite()) || nums[2] <= 0.0 || nums[3] <= 0.0 {
        return Err(ArgError {
            message: format!("Invalid --rect '{raw}': width and height must be positive"),
            json,
        });
    }
    Ok(CaptureRect { x: nums[0], y: nums[1], width: nums[2], height: nums[3] })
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
    fn architecture_previews_mermaid_and_scanner_options() {
        let parsed =
            run("arch init --mermaid --dry-run --no-freeze --deterministic --json").unwrap();
        assert!(parsed.json);
        assert_eq!(
            parsed.command,
            Command::Arch {
                worktree: None,
                action: ArchAction::Init {
                    deterministic: true,
                    dry_run: true,
                    no_freeze: true,
                    mermaid: Some(String::new()),
                },
            }
        );
        assert!(matches!(command("arch init --mermaid map.html"), Command::Arch {
            action: ArchAction::Init { mermaid:Some(path), .. }, ..
        } if path=="map.html"));
        assert_eq!(
            command("arch scan --worktree repo --witness --limit 3"),
            Command::Arch {
                worktree: Some("repo".into()),
                action: ArchAction::Scan { limit: Some(3), witness: true },
            }
        );
        assert!(error("arch scan --limit -2").contains("--limit"));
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
                from_pr: None,
                from_issue: None,
                place: None,
                launch: None,
            }
        );
        assert_eq!(
            command("worktree create --from-pr 42 --repo api"),
            Command::WorktreeCreate {
                name: String::new(),
                title: None,
                repo: Some("api".into()),
                branch: None,
                use_existing_branch: false,
                from_pr: Some("42".into()),
                from_issue: None,
                place: None,
                launch: None,
            }
        );
        assert_eq!(
            command("workspace create custom --from-issue owner/repo#9 --agent claude"),
            Command::WorktreeCreate {
                name: "custom".into(),
                title: None,
                repo: None,
                branch: None,
                use_existing_branch: false,
                from_pr: None,
                from_issue: Some("owner/repo#9".into()),
                place: None,
                launch: Some(Launch { agent: Some(AgentKind::Claude), ..Default::default() }),
            }
        );
        assert!(error("worktree create --from-pr 1 --from-issue 2").contains("not both"));
        assert!(error("worktree create --from-pr 1 --branch x").contains("cannot be combined"));
        assert!(
            error("worktree create --from-issue 2 --use-existing-branch")
                .contains("cannot be combined")
        );
        let Command::WorktreeCreate { launch: Some(launch), .. } =
            command("worktree create x --agent codex --prompt go --focus")
        else {
            panic!("expected an agent");
        };
        assert_eq!(launch.agent, Some(AgentKind::Codex));
        assert_eq!(launch.prompt.as_deref(), Some("go"));
        assert!(launch.focus);
        let Command::WorktreeCreate { place, .. } = command("worktree create x --place box") else {
            panic!("expected a worktree");
        };
        assert_eq!(place.as_deref(), Some("box"));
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
        assert_eq!(launch.notify_on_complete, None);
        assert_eq!(launch.label.as_deref(), Some("Reviewer"));

        let Command::AgentLaunch { launch, .. } = command("agent launch codex review --no-notify")
        else {
            panic!("expected a launch");
        };
        assert_eq!(launch.notify_on_complete, Some(false));

        let Command::AgentLaunch { launch, .. } =
            command("agent launch codex review --no-notify=false")
        else {
            panic!("expected a launch");
        };
        assert_eq!(launch.notify_on_complete, Some(true));

        let Command::WorktreeCreate { launch: Some(launch), .. } =
            command("worktree create rev --agent codex --no-notify")
        else {
            panic!("expected worktree create with launch");
        };
        assert_eq!(launch.notify_on_complete, Some(false));
        assert!(error("worktree create x --no-notify").ends_with("require --agent"));

        let Command::AgentLaunch { launch, .. } =
            command("agent launch claude --omlx --model qwen3.5 fix tests")
        else {
            panic!("expected omlx launch");
        };
        assert!(launch.omlx);
        assert_eq!(launch.model.as_deref(), Some("qwen3.5"));
        assert_eq!(launch.prompt.as_deref(), Some("fix tests"));

        let Command::WorktreeCreate { launch: Some(launch), .. } =
            command("worktree create local-run --agent vibe --omlx")
        else {
            panic!("expected worktree create with omlx launch");
        };
        assert!(launch.omlx);
        assert!(error("worktree create x --omlx").ends_with("require --agent"));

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
    fn review_commands() {
        assert_eq!(
            command("review"),
            Command::Review {
                base: None,
                worktree: None,
                request: None,
                request_file: None,
                agents: vec![],
                backend: None,
                all: false,
                full: false,
            }
        );
        assert_eq!(
            command(
                "review --base develop -w /repo --request-file - --agent codex -a agy --backend local-omlx --all --full"
            ),
            Command::Review {
                base: Some("develop".into()),
                worktree: Some("/repo".into()),
                request: None,
                request_file: Some("-".into()),
                agents: vec![ReviewAgentKind::Codex, ReviewAgentKind::Antigravity],
                backend: Some(tempest_core::config::ChangeReviewBackend::LocalOmlx),
                all: true,
                full: true,
            }
        );
        assert_eq!(
            command("review --agent vibe -a mistral-vibe"),
            Command::Review {
                base: None,
                worktree: None,
                request: None,
                request_file: None,
                agents: vec![ReviewAgentKind::Vibe, ReviewAgentKind::Vibe],
                backend: None,
                all: false,
                full: false,
            }
        );
        assert_eq!(
            command("review backend"),
            Command::ReviewBackend {
                backend: None,
                endpoint: None,
                clear_endpoint: false,
                model: None,
                clear_model: false,
            }
        );
        assert_eq!(
            command(
                "review backend local-omlx --endpoint http://127.0.0.1:9000 --model Qwen4-35B-A3B-8bit --json"
            ),
            Command::ReviewBackend {
                backend: Some(tempest_core::config::ChangeReviewBackend::LocalOmlx),
                endpoint: Some("http://127.0.0.1:9000".into()),
                clear_endpoint: false,
                model: Some("Qwen4-35B-A3B-8bit".into()),
                clear_model: false,
            }
        );
        assert_eq!(
            command("review backend paid --clear-endpoint --clear-model"),
            Command::ReviewBackend {
                backend: Some(tempest_core::config::ChangeReviewBackend::Paid),
                endpoint: None,
                clear_endpoint: true,
                model: None,
                clear_model: true,
            }
        );
        assert_eq!(
            command("review show cr-1 --all"),
            Command::ReviewShow { id: "cr-1".into(), all: true }
        );
        assert_eq!(
            command("review follow-up cr-1 F2 ticket TEM-9"),
            Command::ReviewFollowUp {
                id: "cr-1".into(),
                finding: "F2".into(),
                action: Some("ticket".into()),
                reference: Some("TEM-9".into()),
            }
        );
        assert_eq!(
            command("review stats"),
            Command::ReviewStats { action: ReviewStatsAction::Summary { redact: true } }
        );
        assert_eq!(
            command("review stats --unredacted --json"),
            Command::ReviewStats { action: ReviewStatsAction::Summary { redact: false } }
        );
        assert_eq!(
            command("review stats status --json"),
            Command::ReviewStats { action: ReviewStatsAction::Status }
        );
        assert_eq!(
            command("review stats export /tmp/out.json"),
            Command::ReviewStats {
                action: ReviewStatsAction::Export {
                    output: Some("/tmp/out.json".into()),
                    redact: true,
                }
            }
        );
        assert_eq!(
            command("review stats export --unredacted"),
            Command::ReviewStats {
                action: ReviewStatsAction::Export { output: None, redact: false }
            }
        );
        assert_eq!(
            command("review stats clear"),
            Command::ReviewStats { action: ReviewStatsAction::Clear }
        );
        assert_eq!(
            command("review second-opinion"),
            Command::ReviewSecondOpinion { action: ReviewSecondOpinionAction::Summary }
        );
        assert_eq!(
            command("review second-opinion --json"),
            Command::ReviewSecondOpinion { action: ReviewSecondOpinionAction::Summary }
        );
        assert_eq!(
            command("review second-opinion status --json"),
            Command::ReviewSecondOpinion { action: ReviewSecondOpinionAction::Status }
        );
        assert_eq!(
            command("review second-opinion clear"),
            Command::ReviewSecondOpinion { action: ReviewSecondOpinionAction::Clear }
        );
        for bad in [
            "review --agent pi",
            "review -a claude -a codex -a claude",
            "review --request a --request-file b",
            "review everything",
            "review show",
            "review stats export a.json b.json",
            "review stats status extra",
            "review second-opinion extra",
            "review second-opinion status extra",
        ] {
            assert!(run(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn run_fan_out_and_inspection_commands() {
        let parsed = run(
            "run fan-out --prompt Fix --agent claude:opus:high --agent codex:gpt-5 --base head --name try1 --json",
        )
        .unwrap();
        assert!(parsed.json);
        assert_eq!(
            parsed.command,
            Command::RunFanOut {
                prompt: Some("Fix".into()),
                prompt_file: None,
                agents: vec![
                    ContestantSpec::new(
                        AgentKind::Claude,
                        Some("opus".into()),
                        Some("high".into())
                    ),
                    ContestantSpec::new(AgentKind::Codex, Some("gpt-5".into()), None),
                ],
                base: BaseSpec::CurrentHead,
                name: Some("try1".into()),
                repo: None,
                from: None,
                no_header: false,
                place: None,
            }
        );
        let Command::RunFanOut { place, .. } =
            command("run fan-out hi --agent claude --agent codex --place box")
        else {
            panic!()
        };
        assert_eq!(place.as_deref(), Some("box"));
        let blank: Vec<String> = ["run", "fan-out", "hi", "--agent", "claude", "--agent", "codex"]
            .into_iter()
            .chain(["--place", " "])
            .map(str::to_owned)
            .collect();
        let Command::RunFanOut { place, .. } = parse(&blank).unwrap().command else { panic!() };
        assert_eq!(place, None);
        assert_eq!(command("run list --repo demo"), Command::RunList { repo: Some("demo".into()) });
        assert_eq!(command("run show run-1"), Command::RunShow { id: "run-1".into() });
        assert!(
            error("run fan-out --agent claude --agent codex")
                .starts_with("Usage: tempest run fan-out")
        );
        assert!(error("run fan-out --prompt hi --agent nope").contains("Unsupported agent"));
        assert!(error("run dance").contains("Unknown run command"));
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

    #[test]
    fn browser_subcommands_parse_and_validate() {
        assert_eq!(command("browser list"), Command::BrowserList);
        assert_eq!(command("browser tabs"), Command::BrowserList);
        assert_eq!(
            command("browser open http://localhost:3000 --focus --ephemeral"),
            Command::BrowserOpen {
                url: "http://localhost:3000".into(),
                focus: true,
                ephemeral: true,
            }
        );
        assert_eq!(
            command("browser navigate t1 reload"),
            Command::BrowserNavigate { tab_id: "t1".into(), target: NavigateTarget::Reload }
        );
        assert_eq!(
            command("browser navigate t1 http://localhost:5173/home"),
            Command::BrowserNavigate {
                tab_id: "t1".into(),
                target: NavigateTarget::Url { url: "http://localhost:5173/home".into() },
            }
        );
        assert_eq!(
            command("browser snapshot t1 --selector main --max-depth 8 --interactive-only"),
            Command::BrowserSnapshot {
                tab_id: "t1".into(),
                selector: Some("main".into()),
                max_depth: Some(8),
                interactive_only: true,
            }
        );
        assert_eq!(
            command("browser screenshot t1 --rect 10,20,300,200 --save /tmp/a.png"),
            Command::BrowserScreenshot {
                tab_id: "t1".into(),
                element_ref: None,
                selector: None,
                rect: Some(CaptureRect { x: 10.0, y: 20.0, width: 300.0, height: 200.0 }),
                save_path: Some("/tmp/a.png".into()),
            }
        );
        assert_eq!(
            command("browser console t1 --level error --since 12 --clear"),
            Command::BrowserConsole {
                tab_id: "t1".into(),
                level: ConsoleFilter::Error,
                since: Some(12),
                clear: true,
            }
        );
        assert_eq!(
            command("browser click t1 --ref e4"),
            Command::BrowserClick {
                tab_id: "t1".into(),
                element_ref: Some("e4".into()),
                selector: None,
                x: None,
                y: None,
            }
        );
        assert_eq!(
            command("browser fill t1 --ref e2 hello world --submit"),
            Command::BrowserType {
                tab_id: "t1".into(),
                element_ref: Some("e2".into()),
                selector: None,
                text: "hello world".into(),
                clear: true,
                submit: true,
            }
        );
        assert_eq!(
            command("browser press t1 Enter --ref e2"),
            Command::BrowserPress {
                tab_id: "t1".into(),
                key: "Enter".into(),
                element_ref: Some("e2".into()),
            }
        );
        assert_eq!(
            command("browser wait t1 --selector .toast --timeout 5000"),
            Command::BrowserWait {
                tab_id: "t1".into(),
                selector: Some(".toast".into()),
                text: None,
                load: false,
                network_idle: false,
                timeout_ms: Some(5000),
            }
        );
        assert_eq!(
            command(
                "browser ask-user t1 please sign in --url https://staging.example.com --timeout 120"
            ),
            Command::BrowserAskUser {
                tab_id: "t1".into(),
                reason: "please sign in".into(),
                url: Some("https://staging.example.com".into()),
                timeout_secs: Some(120),
            }
        );
        assert_eq!(
            command("browser eval t1 document.title"),
            Command::BrowserEval { tab_id: "t1".into(), expression: "document.title".into() }
        );
        assert_eq!(command("browser close t1"), Command::BrowserClose { tab_id: "t1".into() });
        assert_eq!(command("browser forward 3000"), Command::BrowserForward { port: 3000 });
        assert_eq!(command("browser forwards"), Command::BrowserForwards);
        assert_eq!(command("browser unforward 3000"), Command::BrowserUnforward { port: 3000 });
        assert!(parse(&["browser".into(), "forward".into(), "0".into()]).is_err());
        assert!(parse(&["browser".into(), "forward".into(), "99999".into()]).is_err());

        // Validation errors.
        assert!(error("browser click t1 --ref bad").contains("Invalid --ref"));
        assert!(error("browser click t1 --x 10").contains("--x and --y"));
        assert!(error("browser screenshot t1 --rect 1,2,0,4").contains("width and height"));
        assert!(error("browser wait t1").contains("Specify at least one"));
    }
}

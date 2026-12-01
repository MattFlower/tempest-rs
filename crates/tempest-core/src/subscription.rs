//! Subscription quotas: how much of each plan's allowance is used.
//!
//! Where the numbers come from:
//!   - Claude: its OAuth token (`CLAUDE_CODE_OAUTH_TOKEN`, then
//!     `~/.claude/.credentials.json`, then the macOS Keychain item Claude
//!     Code keeps) → `GET https://api.anthropic.com/api/oauth/usage`
//!   - Codex: `codex app-server`, asked `account/read` and
//!     `account/rateLimits/read`
//!   - Antigravity: `agy --print "/usage" --output-format json`
//!
//! Every probe blocks, so all of this runs off the main thread. [`Service`]
//! holds what was last learnt, decides when to ask again, backs off when
//! told to, and keeps the last good answer on disk in the file and shape
//! tempest2 uses.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock, mpsc};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::config::{PathResolver, home_dir, resolved_path, write_atomic};

/// How long an answer is good for.
pub const CACHE_TTL_MS: u64 = 5 * 60 * 1000;
/// The least time to stay away after Anthropic says "too many requests".
const CLAUDE_RATE_LIMIT_BACKOFF_MS: u64 = 10 * 60 * 1000;
/// The most time any backoff may last.
pub const MAX_BACKOFF_MS: u64 = 60 * 60 * 1000;
/// How long a last good answer may be shown as stale.
pub const MAX_STALE_LAST_GOOD_MS: u64 = 24 * 60 * 60 * 1000;
const KEYCHAIN_BACKGROUND_TIMEOUT: Duration = Duration::from_secs(5);
const KEYCHAIN_MANUAL_TIMEOUT: Duration = Duration::from_secs(60);
const LOGIN_SHELL_ENV_TIMEOUT: Duration = Duration::from_secs(3);
const CLAUDE_HTTP_TIMEOUT_SECS: u64 = 10;
const CODEX_PROBE_TIMEOUT: Duration = Duration::from_secs(15);
const ANTIGRAVITY_PROBE_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_ERROR_MESSAGE_LEN: usize = 180;
/// A reset time before this is a zero or a mistake, not a time.
const MIN_VALID_RESET_MS: f64 = 86_400_000.;

const KEYCHAIN_BLOCKED: &str = "Claude Keychain access timed out or was denied — click Refresh to retry or set CLAUDE_CODE_OAUTH_TOKEN";

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProviderId {
    Claude,
    Codex,
    Antigravity,
}

impl ProviderId {
    pub const ALL: [ProviderId; 3] =
        [ProviderId::Claude, ProviderId::Codex, ProviderId::Antigravity];

    /// The name in the detail view.
    pub fn display_name(self) -> &'static str {
        match self {
            ProviderId::Claude => "Claude",
            ProviderId::Codex => "Codex",
            ProviderId::Antigravity => "Antigravity",
        }
    }

    /// The name where room is short.
    pub fn short_name(self) -> &'static str {
        match self {
            ProviderId::Antigravity => "Agy",
            other => other.display_name(),
        }
    }

    fn key(self) -> &'static str {
        match self {
            ProviderId::Claude => "claude",
            ProviderId::Codex => "codex",
            ProviderId::Antigravity => "antigravity",
        }
    }
}

/// One allowance: a period, or a model's share of one.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Window {
    /// Stable, e.g. `five_hour`, `seven_day`.
    pub id: String,
    /// Short, e.g. "5h", "Weekly", "Opus · Weekly".
    pub label: String,
    /// A heading for providers with several buckets, e.g. "Models".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    /// 0 to 100.
    pub used_percent: u32,
    /// Milliseconds since the epoch, when known.
    pub resets_at: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Ok,
    Loading,
    Unavailable,
    Error,
}

/// What is known of one provider's plan.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Quota {
    pub provider: ProviderId,
    pub display_name: String,
    pub short_name: String,
    pub status: Status,
    /// The plan, when it is known: "Max 20x", "Pro".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan_label: Option<String>,
    pub windows: Vec<Window>,
    /// The window whose percentage stands for the provider.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub primary_window_id: Option<String>,
    /// Credits or extra spending, in words.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extra_note: Option<String>,
    /// Why there is nothing, or why what there is may be old.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub fetched_at: Option<u64>,
    /// Shown from an earlier answer after a failure or once it has aged.
    pub is_stale: bool,
}

impl Quota {
    fn new(provider: ProviderId, status: Status) -> Quota {
        Quota {
            provider,
            display_name: provider.display_name().to_owned(),
            short_name: provider.short_name().to_owned(),
            status,
            plan_label: None,
            windows: Vec::new(),
            primary_window_id: None,
            extra_note: None,
            error: None,
            fetched_at: None,
            is_stale: false,
        }
    }

    fn failed(provider: ProviderId, status: Status, error: impl Into<String>) -> Quota {
        Quota { error: Some(error.into()), ..Quota::new(provider, status) }
    }

    fn with_plan(mut self, plan: Option<String>) -> Quota {
        self.plan_label = plan;
        self
    }

    /// The window that stands for the provider in little room.
    pub fn headline(&self) -> Option<&Window> {
        let primary = self.primary_window_id.as_deref();
        self.windows
            .iter()
            .find(|window| Some(window.id.as_str()) == primary)
            .or(self.windows.first())
    }
}

/// Everything the footer shows.
#[derive(Clone, Debug, PartialEq)]
pub struct Response {
    pub providers: Vec<Quota>,
    pub fetched_at: Option<u64>,
    pub is_refreshing: bool,
}

/// What a probe learnt, and what it asks of the next one.
#[derive(Clone, Debug, PartialEq)]
pub struct Outcome {
    pub quota: Quota,
    /// Stay away for this long.
    pub backoff_ms: Option<u64>,
    /// Do not ask again until the user does.
    pub pause_auto_refresh: bool,
}

impl From<Quota> for Outcome {
    fn from(quota: Quota) -> Outcome {
        Outcome { quota, backoff_ms: None, pause_auto_refresh: false }
    }
}

// --- Shared helpers ---

/// A message on one line and not too long to show.
pub fn truncate_error(message: &str) -> String {
    let collapsed = message.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= MAX_ERROR_MESSAGE_LEN {
        return collapsed;
    }
    let kept: String = collapsed.chars().take(MAX_ERROR_MESSAGE_LEN - 1).collect();
    format!("{}…", kept.trim_end())
}

fn clamp_percent(value: f64) -> u32 {
    if value.is_finite() { value.round().clamp(0., 100.) as u32 } else { 0 }
}

fn parse_iso_reset_ms(value: Option<&Value>) -> Option<u64> {
    let text = value?.as_str().filter(|text| !text.trim().is_empty())?;
    let ms = crate::time::parse_iso8601(text)? as f64;
    (ms > MIN_VALID_RESET_MS).then_some(ms as u64)
}

fn parse_unix_reset_ms(value: Option<&Value>) -> Option<u64> {
    let number = value?.as_f64().filter(|number| number.is_finite())?;
    let ms = if number > 1e12 { number } else { number * 1000. };
    (ms > MIN_VALID_RESET_MS).then_some(ms as u64)
}

fn highest_percent(windows: &[Window]) -> Option<String> {
    let mut best: Option<&Window> = None;
    for window in windows {
        if best.is_none_or(|best| window.used_percent > best.used_percent) {
            best = Some(window);
        }
    }
    best.map(|window| window.id.clone())
}

fn text_of<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Value::as_str)
}

fn number_of(value: &Value, key: &str) -> Option<f64> {
    value.get(key).and_then(Value::as_f64)
}

pub use crate::process::{Ran, run_with_timeout};

/// Read `env -0` output, between the markers the probe prints around it
/// so that anything a shell's start-up files print is left out.
pub fn parse_null_delimited_env(output: &str) -> BTreeMap<String, String> {
    let mut slice = output;
    if let Some((_, after)) = slice.split_once("__TEMPEST_ENV_START__\0") {
        slice = after;
    }
    if let Some((before, _)) = slice.split_once("__TEMPEST_ENV_END__\0") {
        slice = before;
    }
    slice
        .split('\0')
        .filter_map(|entry| entry.split_once('='))
        .filter(|(name, _)| !name.is_empty())
        .map(|(name, value)| (name.to_owned(), value.to_owned()))
        .collect()
}

/// The environment of the user's login shell, where a token or a config
/// directory may be set that an app started from the Dock never sees.
/// Asked once; a failure is tried again a minute later.
/// The login shell's environment once known, and when asking last failed.
type LoginEnv = (Option<BTreeMap<String, String>>, Option<Instant>);

fn login_shell_env() -> BTreeMap<String, String> {
    static CACHE: OnceLock<Mutex<LoginEnv>> = OnceLock::new();
    let mut cache =
        CACHE.get_or_init(Default::default).lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(env) = &cache.0 {
        return env.clone();
    }
    if !cfg!(target_os = "macos") {
        cache.0 = Some(BTreeMap::new());
        return BTreeMap::new();
    }
    if cache.1.is_some_and(|failed| failed.elapsed() < Duration::from_secs(60)) {
        return BTreeMap::new();
    }
    let command = [
        "/bin/zsh",
        "-l",
        "-i",
        "-c",
        "printf '__TEMPEST_ENV_START__\\0'; env -0; printf '__TEMPEST_ENV_END__\\0'",
    ]
    .map(str::to_owned);
    match run_with_timeout(&command, None, None, None, LOGIN_SHELL_ENV_TIMEOUT) {
        Some(ran) if !ran.timed_out && ran.exit_code == Some(0) => {
            let env = parse_null_delimited_env(&ran.stdout);
            cache.0 = Some(env.clone());
            env
        }
        _ => {
            cache.1 = Some(Instant::now());
            BTreeMap::new()
        }
    }
}

/// The environment a probe runs in: the login shell's, then this
/// process's over it, then `extra` over both.
pub fn build_probe_env(
    extra: &BTreeMap<String, String>,
    base: Option<&BTreeMap<String, String>>,
    login: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    let mut merged = login.clone();
    match base {
        Some(base) => merged.extend(base.clone()),
        None => {
            merged.extend(std::env::vars());
            merged.insert("PATH".to_owned(), resolved_path().to_owned());
        }
    }
    merged.extend(extra.clone());
    merged
}

fn probe_env(extra: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    build_probe_env(extra, None, &login_shell_env())
}

// --- Claude ---

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClaudeCredentials {
    pub access_token: String,
    pub subscription_type: Option<String>,
    pub rate_limit_tier: Option<String>,
    pub expires_at: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CredentialSource {
    Env,
    File,
    Keychain,
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct CredentialLookup {
    pub credentials: Option<(ClaudeCredentials, CredentialSource)>,
    /// The Keychain did not answer, or said no.
    pub keychain_blocked: bool,
}

/// The Keychain item Claude Code keeps its credentials in: one name for
/// the default `~/.claude`, and that name with the first eight hex digits
/// of the directory's SHA-256 when `CLAUDE_CONFIG_DIR` points elsewhere.
pub fn claude_keychain_service_name(config_dir: Option<&str>) -> String {
    const DEFAULT: &str = "Claude Code-credentials";
    let Some(dir) = config_dir.map(str::trim).filter(|dir| !dir.is_empty()) else {
        return DEFAULT.to_owned();
    };
    let resolved = std::path::absolute(dir).unwrap_or_else(|_| PathBuf::from(dir));
    let resolved = normalized(&resolved);
    if resolved == normalized(&home_dir().join(".claude")) {
        return DEFAULT.to_owned();
    }
    let digest = Sha256::digest(resolved.to_string_lossy().as_bytes());
    let hex: String = digest.iter().take(4).map(|byte| format!("{byte:02x}")).collect();
    format!("{DEFAULT}-{hex}")
}

/// A path without `.`, `..` or a trailing slash, as Node's `resolve` leaves it.
fn normalized(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

/// Credentials as the environment variable holds them (a bare token) or
/// as Claude Code stores them (JSON, perhaps under `claudeAiOauth`).
pub fn parse_claude_credentials(raw: &str) -> Option<ClaudeCredentials> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if !trimmed.starts_with('{') {
        return Some(ClaudeCredentials {
            access_token: trimmed.to_owned(),
            subscription_type: None,
            rate_limit_tier: None,
            expires_at: None,
        });
    }
    let parsed: Value = serde_json::from_str(trimmed).ok()?;
    let oauth = parsed.get("claudeAiOauth").filter(|inner| inner.is_object()).unwrap_or(&parsed);
    let token = text_of(oauth, "accessToken").map(str::trim).filter(|token| !token.is_empty())?;
    Some(ClaudeCredentials {
        access_token: token.to_owned(),
        subscription_type: text_of(oauth, "subscriptionType").map(str::to_owned),
        rate_limit_tier: text_of(oauth, "rateLimitTier").map(str::to_owned),
        expires_at: number_of(oauth, "expiresAt").map(|at| at as u64),
    })
}

/// The plan's name from what the credentials say of it.
pub fn format_claude_plan_label(
    subscription_type: Option<&str>,
    rate_limit_tier: Option<&str>,
) -> Option<String> {
    if let Some(tier) = rate_limit_tier.filter(|tier| !tier.is_empty()) {
        let tier = tier.to_lowercase();
        // "max_20x", "max-5x", "max20x"
        if let Some(at) = tier.find("max") {
            let rest = tier[at + 3..].trim_start_matches(['_', '-']);
            let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
            if !digits.is_empty() && rest[digits.len()..].starts_with('x') {
                return Some(format!("Max {digits}x"));
            }
            return Some("Max".to_owned());
        }
        for (word, label) in [("pro", "Pro"), ("team", "Team"), ("enterprise", "Enterprise")] {
            if tier.contains(word) {
                return Some(label.to_owned());
            }
        }
    }
    let plan = subscription_type?.trim().to_lowercase();
    let mut letters = plan.chars();
    letters.next().map(|first| first.to_uppercase().chain(letters).collect())
}

fn claude_limit_group(group: &str) -> String {
    match group.to_lowercase().as_str() {
        "" => "Limit".to_owned(),
        "five_hour" | "5h" | "session" => "5h".to_owned(),
        "weekly" | "seven_day" | "7d" => "Weekly".to_owned(),
        "daily" => "Daily".to_owned(),
        _ => {
            let mut letters = group.chars();
            letters
                .next()
                .map(|first| first.to_uppercase().chain(letters).collect())
                .unwrap_or_default()
        }
    }
}

fn currency_amount(minor: f64, exponent: f64, currency: Option<&str>) -> String {
    let value = minor / 10f64.powf(exponent);
    let symbol = match currency {
        Some(code) if !code.is_empty() && !code.eq_ignore_ascii_case("USD") => format!("{code} "),
        _ => "$".to_owned(),
    };
    if exponent > 0. { format!("{symbol}{value:.2}") } else { format!("{symbol}{value:.0}") }
}

/// Read Anthropic's usage answer into windows: the account's first, then
/// each model's.
pub fn parse_claude_usage_response(
    json: &Value,
    plan_label: Option<String>,
    fetched_at: u64,
) -> Quota {
    if !json.is_object() {
        return Quota::failed(
            ProviderId::Claude,
            Status::Error,
            "Unexpected response from Claude usage API",
        )
        .with_plan(plan_label);
    }
    let utilization = |key: &str| json.get(key).and_then(|entry| number_of(entry, "utilization"));
    let window = |id: &str, label: &str, group: Option<&str>, key: &str| {
        utilization(key).map(|used| Window {
            id: id.to_owned(),
            label: label.to_owned(),
            group: group.map(str::to_owned),
            used_percent: clamp_percent(used),
            resets_at: parse_iso_reset_ms(json.get(key).and_then(|entry| entry.get("resets_at"))),
        })
    };
    let mut account: Vec<Window> = Vec::new();
    let mut models: Vec<Window> = Vec::new();
    account.extend(window("five_hour", "5h", None, "five_hour"));
    account.extend(window("seven_day", "Weekly", None, "seven_day"));
    let mut seen: Vec<String> = Vec::new();
    if let Some(opus) = window("seven_day_opus", "Opus · Weekly", Some("Models"), "seven_day_opus")
    {
        seen.push("opus:weekly".to_owned());
        models.push(opus);
    }
    if let Some(sonnet) =
        window("seven_day_sonnet", "Sonnet · Weekly", Some("Models"), "seven_day_sonnet")
    {
        seen.push("sonnet:weekly".to_owned());
        models.push(sonnet);
    }

    // Newer answers also list limits, among them ones for models that
    // have no field of their own.
    for item in json.get("limits").and_then(Value::as_array).into_iter().flatten() {
        let Some(percent) = number_of(item, "percent") else {
            continue;
        };
        let kind = text_of(item, "kind").unwrap_or_default();
        let group = text_of(item, "group").unwrap_or_default();
        let group_label = claude_limit_group(if group.is_empty() { kind } else { group });
        let resets_at = parse_iso_reset_ms(item.get("resets_at"));
        let model = item
            .get("scope")
            .and_then(|scope| scope.get("model"))
            .and_then(|model| text_of(model, "display_name"))
            .map(str::trim)
            .filter(|name| !name.is_empty());
        if let Some(model) = model {
            let key = format!("{}:{}", model.to_lowercase(), group_label.to_lowercase());
            if seen.contains(&key) {
                continue;
            }
            models.push(Window {
                id: format!("limit_{key}"),
                label: format!("{model} · {group_label}"),
                group: Some("Models".to_owned()),
                used_percent: clamp_percent(percent),
                resets_at,
            });
            seen.push(key);
        } else if kind == "five_hour" || group == "five_hour" {
            if !account.iter().any(|window| window.id == "five_hour") {
                account.insert(
                    0,
                    Window {
                        id: "five_hour".to_owned(),
                        label: "5h".to_owned(),
                        group: None,
                        used_percent: clamp_percent(percent),
                        resets_at,
                    },
                );
            }
        } else if (kind == "weekly_all" || group == "weekly")
            && !account.iter().any(|window| window.id == "seven_day")
        {
            account.push(Window {
                id: "seven_day".to_owned(),
                label: "Weekly".to_owned(),
                group: None,
                used_percent: clamp_percent(percent),
                resets_at,
            });
        }
    }

    let primary = highest_percent(&account);
    let windows: Vec<Window> = account.into_iter().chain(models).collect();
    if windows.is_empty() {
        return Quota::failed(
            ProviderId::Claude,
            Status::Unavailable,
            "No subscription quota windows reported for this account",
        )
        .with_plan(plan_label);
    }

    let mut extra_note = None;
    let extra =
        json.get("extra_usage").filter(|extra| extra.get("is_enabled") == Some(&Value::Bool(true)));
    let spend = json.get("spend").filter(|spend| spend.get("enabled") == Some(&Value::Bool(true)));
    if let Some(extra) = extra {
        let exponent = number_of(extra, "decimal_places").unwrap_or(2.);
        let currency = text_of(extra, "currency");
        extra_note =
            Some(match (number_of(extra, "used_credits"), number_of(extra, "monthly_limit")) {
                (Some(used), Some(limit)) => format!(
                    "Extra usage: {} / {}",
                    currency_amount(used, exponent, currency),
                    currency_amount(limit, exponent, currency)
                ),
                _ => match number_of(extra, "utilization") {
                    Some(used) => format!("Extra usage: {}%", clamp_percent(used)),
                    None => "Extra usage enabled".to_owned(),
                },
            });
    } else if let Some(used) = spend.and_then(|spend| spend.get("used"))
        && let Some(amount) = number_of(used, "amount_minor")
    {
        let exponent = number_of(used, "exponent").unwrap_or(2.);
        let spent = currency_amount(amount, exponent, text_of(used, "currency"));
        let limit = spend.and_then(|spend| spend.get("limit"));
        extra_note =
            Some(match limit.and_then(|limit| Some((limit, number_of(limit, "amount_minor")?))) {
                Some((limit, amount)) => format!(
                    "Extra spend: {spent} / {}",
                    currency_amount(amount, exponent, text_of(limit, "currency"))
                ),
                None => format!("Extra spend: {spent}"),
            });
    }

    Quota {
        plan_label,
        primary_window_id: primary.or_else(|| highest_percent(&windows)),
        windows,
        extra_note,
        fetched_at: Some(fetched_at),
        ..Quota::new(ProviderId::Claude, Status::Ok)
    }
}

/// What a Keychain lookup came to.
pub struct KeychainLookup {
    pub stdout: String,
    pub exit_code: Option<i32>,
    pub timed_out: bool,
}

impl KeychainLookup {
    /// `security` exits with the low byte of the OSStatus: 36 is "no
    /// interaction allowed", 51 "authorisation failed", 128 "cancelled".
    fn blocked(&self) -> bool {
        self.timed_out || matches!(self.exit_code, Some(36 | 51 | 128))
    }
}

fn keychain_lookup(service: &str, timeout: Duration) -> KeychainLookup {
    let none = KeychainLookup { stdout: String::new(), exit_code: Some(44), timed_out: false };
    if !cfg!(target_os = "macos") {
        return none;
    }
    let command =
        ["/usr/bin/security", "find-generic-password", "-s", service, "-w"].map(str::to_owned);
    match run_with_timeout(&command, None, None, None, timeout) {
        Some(ran) => KeychainLookup {
            stdout: ran.stdout,
            exit_code: ran.exit_code,
            timed_out: ran.timed_out,
        },
        None => none,
    }
}

/// Where to look for Claude's credentials, and with what.
pub struct CredentialOptions<'a> {
    pub env: &'a BTreeMap<String, String>,
    /// Instead of `<config dir>/.credentials.json`.
    pub credentials_file: Option<PathBuf>,
    pub skip_env: bool,
    pub skip_file: bool,
    /// `None` leaves the Keychain alone.
    pub read_keychain: Option<&'a dyn Fn(&str) -> KeychainLookup>,
    pub now_ms: u64,
}

/// Claude's credentials: from the environment, then the file (so that
/// someone with a good file is never asked about the Keychain), then the
/// Keychain.
pub fn read_claude_credentials(options: &CredentialOptions) -> CredentialLookup {
    let env = options.env;
    if !options.skip_env
        && let Some(found) =
            env.get("CLAUDE_CODE_OAUTH_TOKEN").and_then(|token| parse_claude_credentials(token))
    {
        return CredentialLookup {
            credentials: Some((found, CredentialSource::Env)),
            keychain_blocked: false,
        };
    }
    let config_dir =
        env.get("CLAUDE_CONFIG_DIR").map(|dir| dir.trim()).filter(|dir| !dir.is_empty());
    let file = options.credentials_file.clone().unwrap_or_else(|| {
        config_dir
            .map(PathBuf::from)
            .unwrap_or_else(|| home_dir().join(".claude"))
            .join(".credentials.json")
    });
    if !options.skip_file
        && let Some(found) =
            std::fs::read_to_string(&file).ok().and_then(|raw| parse_claude_credentials(&raw))
        && found.expires_at.is_none_or(|expires| expires > options.now_ms)
    {
        return CredentialLookup {
            credentials: Some((found, CredentialSource::File)),
            keychain_blocked: false,
        };
    }
    if let Some(read) = options.read_keychain {
        let primary = claude_keychain_service_name(config_dir);
        let mut services = vec![primary.clone()];
        if primary != "Claude Code-credentials" {
            services.push("Claude Code-credentials".to_owned());
        }
        for service in services {
            let lookup = read(&service);
            if lookup.exit_code == Some(0)
                && !lookup.timed_out
                && let Some(found) = parse_claude_credentials(&lookup.stdout)
            {
                return CredentialLookup {
                    credentials: Some((found, CredentialSource::Keychain)),
                    keychain_blocked: false,
                };
            }
            if lookup.blocked() {
                return CredentialLookup { credentials: None, keychain_blocked: true };
            }
        }
    }
    CredentialLookup::default()
}

/// A `Retry-After` header: seconds, or a date.
pub fn parse_retry_after_ms(header: Option<&str>, now_ms: u64) -> Option<u64> {
    let trimmed = header?.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(seconds) = trimmed.parse::<f64>() {
        return (seconds.is_finite() && seconds > 0.).then(|| (seconds * 1000.).ceil() as u64);
    }
    // A date: as HTTP writes one, or ISO 8601.
    let date = parse_http_date(trimmed)
        .or_else(|| u64::try_from(crate::time::parse_iso8601(trimmed)?).ok())?;
    (date > now_ms).then(|| date - now_ms)
}

/// A date as HTTP headers write it, "Wed, 21 Oct 2015 07:28:00 GMT", in
/// milliseconds since the epoch.
pub fn parse_http_date(text: &str) -> Option<u64> {
    let mut parts = text.split_whitespace();
    let _weekday = parts.next()?.strip_suffix(',')?;
    let day: i64 = parts.next()?.parse().ok()?;
    let month = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"]
        .iter()
        .position(|name| name.eq_ignore_ascii_case(parts.clone().next().unwrap_or_default()))?
        as i64
        + 1;
    parts.next()?;
    let year: i64 = parts.next()?.parse().ok()?;
    let mut clock = parts.next()?.split(':').map(|part| part.parse::<i64>().ok());
    let (hour, minute, second) = (clock.next()??, clock.next()??, clock.next()??);
    if parts.next() != Some("GMT") || !(1..=31).contains(&day) || year < 1970 {
        return None;
    }
    // Days since the epoch, counting years from March so that the leap
    // day comes last.
    let (y, m) = if month <= 2 { (year - 1, month + 9) } else { (year, month - 3) };
    let era = y.div_euclid(400);
    let year_of_era = y.rem_euclid(400);
    let day_of_year = (153 * m + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    let days = era * 146_097 + day_of_era - 719_468;
    u64::try_from(((days * 24 + hour) * 60 + minute) * 60 + second)
        .ok()
        .map(|seconds| seconds * 1000)
}

/// An HTTP answer, as much of it as matters here.
pub struct HttpAnswer {
    pub status: u16,
    pub retry_after: Option<String>,
    pub body: String,
}

/// Why an HTTP request gave no answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HttpFailure {
    TimedOut,
    Unreachable,
}

/// Ask Anthropic for the usage of the account a token belongs to. The
/// token goes to `curl` on its standard input, never on its command line,
/// where other programs could read it.
pub fn query_claude_usage(token: &str) -> Result<HttpAnswer, HttpFailure> {
    // The token becomes a line of curl's configuration. One holding a
    // line break or another control character could add lines of its own.
    if token.chars().any(char::is_control) {
        return Err(HttpFailure::Unreachable);
    }
    let quoted = |text: &str| text.replace('\\', "\\\\").replace('"', "\\\"");
    let config = format!(
        "url = \"https://api.anthropic.com/api/oauth/usage\"\n\
         header = \"Authorization: Bearer {}\"\n\
         header = \"anthropic-beta: oauth-2025-04-20\"\n\
         header = \"Content-Type: application/json\"\n\
         user-agent = \"Tempest\"\n",
        quoted(token)
    );
    // `--disable` first: a `.curlrc` of the user's (a trace, a proxy, a
    // log) must have no say in a request that carries their token.
    let command = [
        "/usr/bin/curl",
        "--disable",
        "--silent",
        "--include",
        "--max-time",
        &CLAUDE_HTTP_TIMEOUT_SECS.to_string(),
        "--config",
        "-",
    ]
    .map(str::to_owned);
    let ran = run_with_timeout(
        &command,
        None,
        None,
        Some(&config),
        Duration::from_secs(CLAUDE_HTTP_TIMEOUT_SECS + 5),
    )
    .ok_or(HttpFailure::Unreachable)?;
    // curl exits 28 when its own time limit passes.
    if ran.timed_out || ran.exit_code == Some(28) {
        return Err(HttpFailure::TimedOut);
    }
    if ran.exit_code != Some(0) {
        return Err(HttpFailure::Unreachable);
    }
    parse_http_answer(&ran.stdout).ok_or(HttpFailure::Unreachable)
}

/// Split `curl --include` output into status, the one header wanted, and
/// body. A proxy's or a "100 Continue" answer may come first; the last
/// head is the one that counts.
pub fn parse_http_answer(raw: &str) -> Option<HttpAnswer> {
    let mut rest = raw;
    let mut answer = None;
    while rest.starts_with("HTTP/") {
        let (head, body) = rest.split_once("\r\n\r\n").or_else(|| rest.split_once("\n\n"))?;
        let mut lines = head.lines();
        let status = lines.next()?.split_whitespace().nth(1)?.parse().ok()?;
        let retry_after = lines
            .filter_map(|line| line.split_once(':'))
            .find(|(name, _)| name.trim().eq_ignore_ascii_case("retry-after"))
            .map(|(_, value)| value.trim().to_owned());
        answer = Some(HttpAnswer { status, retry_after, body: body.to_owned() });
        rest = body;
    }
    answer
}

/// Learn Claude's quota. `read` finds credentials and `ask` puts the
/// question, so that tests need neither a Keychain nor a network.
pub fn fetch_claude(
    read: &dyn Fn(bool, bool) -> CredentialLookup,
    ask: &dyn Fn(&str) -> Result<HttpAnswer, HttpFailure>,
    now_ms: u64,
) -> Outcome {
    let blocked = |plan: Option<String>| Outcome {
        quota: Quota::failed(ProviderId::Claude, Status::Error, KEYCHAIN_BLOCKED).with_plan(plan),
        backoff_ms: None,
        pause_auto_refresh: true,
    };
    let mut lookup = read(false, false);
    let Some((mut credentials, mut source)) = lookup.credentials.clone() else {
        if lookup.keychain_blocked {
            return blocked(None);
        }
        return Quota::failed(
            ProviderId::Claude,
            Status::Unavailable,
            "Not signed in to Claude Code",
        )
        .into();
    };
    let plan_of = |credentials: &ClaudeCredentials| {
        format_claude_plan_label(
            credentials.subscription_type.as_deref(),
            credentials.rate_limit_tier.as_deref(),
        )
    };
    let mut plan = plan_of(&credentials);
    let failed = |plan: Option<String>, message: &str| -> Outcome {
        Quota::failed(ProviderId::Claude, Status::Error, message).with_plan(plan).into()
    };
    let failure = |plan: Option<String>, failure: HttpFailure| {
        failed(
            plan,
            match failure {
                HttpFailure::TimedOut => "Claude usage request timed out",
                HttpFailure::Unreachable => "Failed to reach Claude usage API",
            },
        )
    };
    let mut tried = vec![credentials.access_token.clone()];
    let mut answer = match ask(&credentials.access_token) {
        Ok(answer) => answer,
        Err(why) => return failure(plan, why),
    };
    // A token from the environment or the file may be refused (a setup
    // token without the usage scope, a stale file): try what comes after.
    while matches!(answer.status, 401 | 403) && source != CredentialSource::Keychain {
        lookup = read(true, source == CredentialSource::File);
        if lookup.keychain_blocked {
            return blocked(plan);
        }
        let Some((next, next_source)) = lookup.credentials.clone() else {
            break;
        };
        source = next_source;
        if tried.contains(&next.access_token) {
            continue;
        }
        tried.push(next.access_token.clone());
        credentials = next;
        plan = plan_of(&credentials);
        answer = match ask(&credentials.access_token) {
            Ok(answer) => answer,
            Err(why) => return failure(plan, why),
        };
    }
    match answer.status {
        429 => {
            let asked = parse_retry_after_ms(answer.retry_after.as_deref(), now_ms).unwrap_or(0);
            Outcome {
                quota: Quota::failed(
                    ProviderId::Claude,
                    Status::Error,
                    "Rate limited by Anthropic usage API — retrying later",
                )
                .with_plan(plan),
                backoff_ms: Some(asked.clamp(CLAUDE_RATE_LIMIT_BACKOFF_MS, MAX_BACKOFF_MS)),
                pause_auto_refresh: false,
            }
        }
        401 | 403 => failed(plan, "Claude OAuth token expired — open Claude Code to refresh"),
        status if !(200..300).contains(&status) => {
            failed(plan, &format!("Claude usage API returned HTTP {status}"))
        }
        _ => match serde_json::from_str::<Value>(&answer.body) {
            Ok(json) => parse_claude_usage_response(&json, plan, now_ms).into(),
            Err(_) => failed(plan, "Failed to reach Claude usage API"),
        },
    }
}

/// [`fetch_claude`] with the real Keychain and the real network. A
/// refresh the user asked for waits longer for the Keychain, since they
/// may be answering its dialog.
pub fn fetch_claude_subscription(manual: bool) -> Outcome {
    let env = probe_env(&BTreeMap::new());
    let timeout = if manual { KEYCHAIN_MANUAL_TIMEOUT } else { KEYCHAIN_BACKGROUND_TIMEOUT };
    let keychain = |service: &str| keychain_lookup(service, timeout);
    let now = crate::time::now_ms();
    let read = |skip_env: bool, skip_file: bool| {
        read_claude_credentials(&CredentialOptions {
            env: &env,
            credentials_file: None,
            skip_env,
            skip_file,
            read_keychain: Some(&keychain),
            now_ms: now,
        })
    };
    fetch_claude(&read, &query_claude_usage, now)
}

// --- Codex ---

/// The plan's name from Codex's word for it.
pub fn format_codex_plan_label(plan_type: Option<&str>) -> Option<String> {
    let key = plan_type?.trim().to_lowercase();
    if key.is_empty() || key == "unknown" {
        return None;
    }
    let known = match key.as_str() {
        "free" => "Free",
        "go" => "Go",
        "plus" => "Plus",
        "pro" => "Pro",
        "prolite" => "Pro Lite",
        "promax" => "Pro Max",
        "team" => "Team",
        "business" => "Business",
        "enterprise" => "Enterprise",
        "edu" => "Edu",
        "edu_plus" => "Edu Plus",
        "edu_pro" => "Edu Pro",
        _ => "",
    };
    if !known.is_empty() {
        return Some(known.to_owned());
    }
    let words: Vec<String> = key
        .split('_')
        .map(|part| {
            let mut letters = part.chars();
            letters
                .next()
                .map(|first| first.to_uppercase().chain(letters).collect())
                .unwrap_or_default()
        })
        .collect();
    Some(words.join(" "))
}

/// A window's name from how many minutes it lasts.
pub fn format_duration_window_label(minutes: Option<f64>, fallback: &str) -> String {
    let Some(minutes) = minutes.filter(|minutes| minutes.is_finite() && *minutes > 0.) else {
        return fallback.to_owned();
    };
    let whole = minutes as u64;
    match whole {
        10080 => "Weekly".to_owned(),
        1440 => "Daily".to_owned(),
        _ if minutes.fract() == 0. && whole.is_multiple_of(1440) => format!("{}d", whole / 1440),
        _ if minutes.fract() == 0. && whole.is_multiple_of(60) => format!("{}h", whole / 60),
        _ => format!("{minutes}m"),
    }
}

/// A snapshot's two windows, the shorter first (5h before Weekly).
fn codex_bucket_windows(snapshot: &Value, id_prefix: &str, group: Option<&str>) -> Vec<Window> {
    let mut found: Vec<(f64, Window)> = Vec::new();
    for (slot, fallback) in [("primary", "Primary"), ("secondary", "Secondary")] {
        let Some(window) = snapshot.get(slot).filter(|window| window.is_object()) else {
            continue;
        };
        let Some(used) = number_of(window, "usedPercent") else {
            continue;
        };
        let minutes = number_of(window, "windowDurationMins").filter(|minutes| minutes.is_finite());
        found.push((
            minutes.unwrap_or(f64::MAX),
            Window {
                id: format!("{id_prefix}_{slot}"),
                label: format_duration_window_label(minutes, fallback),
                group: group.map(str::to_owned),
                used_percent: clamp_percent(used),
                resets_at: parse_unix_reset_ms(window.get("resetsAt")),
            },
        ));
    }
    found.sort_by(|a, b| a.0.total_cmp(&b.0));
    found.into_iter().map(|(_, window)| window).collect()
}

/// Read Codex's answers to `account/rateLimits/read` and `account/read`.
pub fn parse_codex_rate_limits_response(
    rate_limits: Option<&Value>,
    account_message: Option<&Value>,
    fetched_at: u64,
) -> Quota {
    let unavailable =
        |message: &str| Quota::failed(ProviderId::Codex, Status::Unavailable, message);
    let account_result = account_message.map(|message| message.get("result").unwrap_or(message));
    let account = account_result
        .and_then(|result| result.get("account"))
        .filter(|account| !account.is_null());
    let account_plan =
        format_codex_plan_label(account.and_then(|account| text_of(account, "planType")));
    let uses_api_key = account.and_then(|account| text_of(account, "type")) == Some("apiKey");
    const API_KEY: &str = "Using OpenAI API key (no ChatGPT subscription limits)";

    if let Some(error) =
        rate_limits.and_then(|message| message.get("error")).filter(|error| !error.is_null())
    {
        if uses_api_key {
            return unavailable(API_KEY);
        }
        let needs_auth = account_result
            .and_then(|result| result.get("requiresOpenaiAuth"))
            .is_some_and(|needs| needs.as_bool() == Some(true));
        if account.is_none() && needs_auth {
            return unavailable("Not signed in to Codex");
        }
        let message =
            text_of(error, "message").map(str::trim).filter(|message| !message.is_empty());
        return Quota::failed(
            ProviderId::Codex,
            Status::Error,
            message.map_or_else(|| "Codex rate-limit query failed".to_owned(), truncate_error),
        )
        .with_plan(account_plan);
    }
    let result = rate_limits.map(|message| message.get("result").unwrap_or(message));
    let Some(result) = result.filter(|result| result.is_object()) else {
        if uses_api_key {
            return unavailable(API_KEY);
        }
        return Quota::failed(
            ProviderId::Codex,
            Status::Error,
            "Unexpected response from Codex app-server",
        )
        .with_plan(account_plan);
    };

    let primary = result.get("rateLimits").filter(|limits| limits.is_object());
    let plan = format_codex_plan_label(primary.and_then(|limits| text_of(limits, "planType")))
        .or(account_plan);
    let main_id = primary.and_then(|limits| text_of(limits, "limitId")).unwrap_or("codex");
    let main =
        primary.map(|limits| codex_bucket_windows(limits, main_id, None)).unwrap_or_default();
    let mut windows = main.clone();
    for (limit_id, bucket) in
        result.get("rateLimitsByLimitId").and_then(Value::as_object).into_iter().flatten()
    {
        if limit_id == main_id || !bucket.is_object() {
            continue;
        }
        let named = |key: &str| text_of(bucket, key).map(str::trim).filter(|name| !name.is_empty());
        let group = named("limitName").or(named("normalModelSlug")).unwrap_or(limit_id);
        windows.extend(codex_bucket_windows(bucket, limit_id, Some(group)));
    }
    if windows.is_empty() {
        if uses_api_key {
            return unavailable(API_KEY);
        }
        if account.is_none() {
            return unavailable("Not signed in to Codex");
        }
        return unavailable("No subscription quota windows reported by Codex").with_plan(plan);
    }

    let credits = primary.and_then(|limits| limits.get("credits"));
    let flag = |key: &str| {
        credits.and_then(|credits| credits.get(key)).and_then(Value::as_bool) == Some(true)
    };
    let balance = credits.and_then(|credits| text_of(credits, "balance"));
    let reset_credits = result
        .get("rateLimitResetCredits")
        .and_then(|credits| number_of(credits, "availableCount"))
        .filter(|count| *count > 0.);
    let extra_note = if flag("unlimited") {
        Some("Unlimited credits".to_owned())
    } else if let Some(balance) = balance.filter(|balance| flag("hasCredits") && *balance != "0") {
        Some(format!("Credits: {balance}"))
    } else {
        reset_credits.map(|count| {
            format!("{count} reset credit{} available", if count == 1. { "" } else { "s" })
        })
    };

    Quota {
        plan_label: plan,
        primary_window_id: highest_percent(&main).or_else(|| highest_percent(&windows)),
        windows,
        extra_note,
        fetched_at: Some(fetched_at),
        ..Quota::new(ProviderId::Codex, Status::Ok)
    }
}

/// Ask a running `codex app-server` (or a stand-in) for the account and
/// its rate limits, over its standard input and output.
pub fn fetch_codex_with(
    command: &[String],
    env: &BTreeMap<String, String>,
    timeout: Duration,
) -> Outcome {
    let failed = |message: &str| -> Outcome {
        Quota::failed(ProviderId::Codex, Status::Error, message).into()
    };
    let Some((program, arguments)) = command.split_first() else {
        return failed("Failed to query Codex app-server");
    };
    let spawned = Command::new(program)
        .args(arguments)
        .env_clear()
        .envs(env)
        .current_dir(std::env::temp_dir())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn();
    let Ok(mut child) = spawned else {
        return failed("Failed to query Codex app-server");
    };
    let (Some(mut stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
        let _ = child.kill();
        return failed("Failed to query Codex app-server");
    };
    let messages = [
        serde_json::json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": { "clientInfo": { "name": "tempest", "version": "0" } } }),
        serde_json::json!({ "jsonrpc": "2.0", "method": "initialized" }),
        serde_json::json!({ "jsonrpc": "2.0", "id": 2, "method": "account/read", "params": {} }),
        serde_json::json!({ "jsonrpc": "2.0", "id": 3, "method": "account/rateLimits/read", "params": {} }),
    ];
    for message in &messages {
        if writeln!(stdin, "{message}").and_then(|()| stdin.flush()).is_err() {
            break;
        }
    }
    // Lines are read on another thread, so that the wait can end.
    let (lines, heard) = mpsc::channel::<Value>();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if let Ok(message) = serde_json::from_str::<Value>(&line)
                && lines.send(message).is_err()
            {
                break;
            }
        }
    });
    let deadline = Instant::now() + timeout;
    let (mut account, mut rate_limits) = (None, None);
    let mut timed_out = false;
    while account.is_none() || rate_limits.is_none() {
        let left = deadline.saturating_duration_since(Instant::now());
        match heard.recv_timeout(left) {
            Ok(message) => match message.get("id").and_then(Value::as_u64) {
                Some(2) => account = Some(message),
                Some(3) => rate_limits = Some(message),
                _ => {}
            },
            Err(mpsc::RecvTimeoutError::Timeout) => {
                timed_out = true;
                break;
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    drop(stdin);
    let _ = child.kill();
    let _ = child.wait();
    if timed_out {
        return failed("Codex quota query timed out");
    }
    if account.is_none() && rate_limits.is_none() {
        return failed("Codex app-server returned no data");
    }
    parse_codex_rate_limits_response(rate_limits.as_ref(), account.as_ref(), crate::time::now_ms())
        .into()
}

/// Codex's quota, from the installed `codex`. `extra_env` is what the
/// user keeps in the Keychain for Codex.
pub fn fetch_codex_subscription(
    configured_path: Option<&str>,
    extra_env: &BTreeMap<String, String>,
) -> Outcome {
    let Ok(codex) = PathResolver::default().resolve("codex", configured_path) else {
        return Quota::failed(ProviderId::Codex, Status::Unavailable, "Codex CLI not found").into();
    };
    let command = [codex.to_string_lossy().into_owned(), "app-server".to_owned()];
    fetch_codex_with(&command, &probe_env(extra_env), CODEX_PROBE_TIMEOUT)
}

// --- Antigravity ---

fn agy_window_order(window: &str) -> u8 {
    match window.to_lowercase().as_str() {
        "5h" | "session" => 0,
        "daily" => 1,
        "weekly" => 2,
        _ => 3,
    }
}

/// `text` without `suffix` at its end, whatever the case of either.
fn strip_suffix_ignoring_case<'a>(text: &'a str, suffix: &str) -> Option<&'a str> {
    let mut rest = text.char_indices().rev();
    let mut start = text.len();
    for wanted in suffix.chars().rev() {
        let (at, found) = rest.next()?;
        if !found.to_lowercase().eq(wanted.to_lowercase()) {
            return None;
        }
        start = at;
    }
    Some(&text[..start])
}

fn agy_window_label(bucket: &Value) -> String {
    let window = text_of(bucket, "window").unwrap_or_default();
    match window.to_lowercase().as_str() {
        "5h" => return "5h".to_owned(),
        "weekly" => return "Weekly".to_owned(),
        "daily" => return "Daily".to_owned(),
        _ => {}
    }
    if !window.trim().is_empty() {
        return window.trim().to_owned();
    }
    if let Some(name) = text_of(bucket, "name").map(str::trim).filter(|name| !name.is_empty()) {
        // "Fable limit remaining" is about Fable. The words are looked
        // for from the end, a character at a time: lower case can be a
        // different length, so offsets into it would not fit the name.
        let short = strip_suffix_ignoring_case(name, "remaining")
            .map(str::trim_end)
            .and_then(|rest| strip_suffix_ignoring_case(rest, "limit"))
            .map(str::trim)
            .unwrap_or(name);
        return if short.is_empty() { name.to_owned() } else { short.to_owned() };
    }
    text_of(bucket, "id").unwrap_or("Quota").to_owned()
}

/// Read what `agy --print "/usage" --output-format json` printed.
pub fn parse_antigravity_usage_response(raw: &str, fetched_at: u64) -> Quota {
    let failed =
        |status: Status, message: &str| Quota::failed(ProviderId::Antigravity, status, message);
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return failed(Status::Error, "Antigravity returned empty usage output");
    }
    // Something may be printed before the JSON.
    let json = serde_json::from_str::<Value>(trimmed).ok().or_else(|| {
        trimmed.find('{').and_then(|brace| serde_json::from_str::<Value>(&trimmed[brace..]).ok())
    });
    let Some(json) = json.filter(|json| json.is_object()) else {
        return failed(Status::Error, "Failed to parse Antigravity usage output");
    };
    if let Some(status) = text_of(&json, "status").filter(|status| *status != "SUCCESS") {
        let said = |key: &str| text_of(&json, key).map(str::trim).filter(|text| !text.is_empty());
        let message = said("error")
            .or(said("response"))
            .map_or_else(|| format!("Antigravity usage returned status {status}"), truncate_error);
        return failed(Status::Error, &message);
    }
    let groups = json
        .get("command")
        .and_then(|command| command.get("data"))
        .and_then(|data| data.get("groups"))
        .and_then(Value::as_array)
        .filter(|groups| !groups.is_empty());
    let Some(groups) = groups else {
        return failed(Status::Unavailable, "No quota groups reported by Antigravity");
    };
    let mut windows = Vec::new();
    let mut seen: BTreeMap<String, u32> = BTreeMap::new();
    for group in groups.iter().filter(|group| group.is_object()) {
        let group_name = text_of(group, "name").map(str::trim).filter(|name| !name.is_empty());
        let mut in_group: Vec<(u8, Window)> = Vec::new();
        for bucket in group.get("buckets").and_then(Value::as_array).into_iter().flatten() {
            let remaining =
                number_of(bucket, "remaining_fraction").or(number_of(bucket, "remainingFraction"));
            let Some(remaining) = remaining.filter(|remaining| remaining.is_finite()) else {
                continue;
            };
            let window = text_of(bucket, "window");
            let base = match text_of(bucket, "id").map(str::trim).filter(|id| !id.is_empty()) {
                Some(id) => id.to_owned(),
                None => format!(
                    "{}-{}",
                    group_name.unwrap_or("agy"),
                    window.map_or_else(|| in_group.len().to_string(), str::to_owned)
                ),
            };
            // The same id twice gets a number.
            let count = seen.entry(base.clone()).or_insert(0);
            *count += 1;
            let id = if *count == 1 { base } else { format!("{base}-{count}") };
            in_group.push((
                agy_window_order(window.unwrap_or_default()),
                Window {
                    id,
                    label: agy_window_label(bucket),
                    group: group_name.map(str::to_owned),
                    used_percent: clamp_percent((1. - remaining) * 100.),
                    resets_at: parse_iso_reset_ms(
                        bucket.get("reset_time").or(bucket.get("resetTime")),
                    ),
                },
            ));
        }
        in_group.sort_by_key(|(order, _)| *order);
        windows.extend(in_group.into_iter().map(|(_, window)| window));
    }
    if windows.is_empty() {
        return failed(Status::Unavailable, "No quota buckets reported by Antigravity");
    }
    Quota {
        primary_window_id: highest_percent(&windows),
        windows,
        fetched_at: Some(fetched_at),
        ..Quota::new(ProviderId::Antigravity, Status::Ok)
    }
}

/// Antigravity's quota, from a command that prints it (`agy`, or a stand-in).
pub fn fetch_antigravity_with(
    command: &[String],
    env: &BTreeMap<String, String>,
    timeout: Duration,
) -> Outcome {
    let failed = |status: Status, message: &str| -> Outcome {
        Quota::failed(ProviderId::Antigravity, status, message).into()
    };
    let Some(ran) =
        run_with_timeout(command, Some(env), Some(&std::env::temp_dir()), None, timeout)
    else {
        return failed(Status::Error, "Failed to run agy");
    };
    if ran.timed_out {
        return failed(Status::Error, "Antigravity usage query timed out");
    }
    if ran.exit_code != Some(0) {
        let said = format!("{}\n{}", ran.stderr, ran.stdout).to_lowercase();
        let signed_out = [
            "not authenticated",
            "unauthenticated",
            "not logged in",
            "not signed in",
            "please sign in",
            "please log in",
            "authentication required",
        ]
        .iter()
        .any(|phrase| said.contains(phrase));
        if signed_out {
            return failed(Status::Unavailable, "Not signed in to Antigravity");
        }
        return failed(
            Status::Error,
            &format!("agy exited with code {}", ran.exit_code.unwrap_or(-1)),
        );
    }
    parse_antigravity_usage_response(&ran.stdout, crate::time::now_ms()).into()
}

pub fn fetch_antigravity_subscription(
    configured_path: Option<&str>,
    extra_env: &BTreeMap<String, String>,
) -> Outcome {
    let Ok(agy) = PathResolver::default().resolve("agy", configured_path) else {
        return Quota::failed(
            ProviderId::Antigravity,
            Status::Unavailable,
            "Antigravity CLI (agy) not found",
        )
        .into();
    };
    let command = [&*agy.to_string_lossy(), "--print", "/usage", "--output-format", "json"]
        .map(str::to_owned);
    fetch_antigravity_with(&command, &probe_env(extra_env), ANTIGRAVITY_PROBE_TIMEOUT)
}

// --- What is shown ---

/// How worrying a percentage is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Level {
    Fine,
    High,
    Critical,
}

pub fn usage_level(used_percent: u32) -> Level {
    match used_percent {
        85.. => Level::Critical,
        60.. => Level::High,
        _ => Level::Fine,
    }
}

/// When a window resets, from now: "in 42m", "in 3h 5m", "in 2d 4h".
pub fn format_reset_countdown(resets_at: Option<u64>, now_ms: u64) -> Option<String> {
    let resets_at = resets_at?;
    if resets_at <= now_ms {
        return Some("resetting soon".to_owned());
    }
    let minutes = (resets_at - now_ms).div_ceil(60_000);
    if minutes < 60 {
        return Some(format!("in {minutes}m"));
    }
    let (hours, left) = (minutes / 60, minutes % 60);
    if hours < 24 {
        return Some(if left > 0 {
            format!("in {hours}h {left}m")
        } else {
            format!("in {hours}h")
        });
    }
    let (days, left) = (hours / 24, hours % 24);
    Some(if left > 0 { format!("in {days}d {left}h") } else { format!("in {days}d") })
}

/// How long ago something was: "just now", "12m ago", "3h ago".
pub fn format_relative_age(from_ms: u64, now_ms: u64) -> String {
    let seconds = now_ms.saturating_sub(from_ms) / 1000;
    match seconds {
        0..60 => "just now".to_owned(),
        60..3600 => format!("{}m ago", seconds / 60),
        _ => format!("{}h ago", seconds / 3600),
    }
}

// --- Keeping and refreshing ---

struct ProviderState {
    current: Quota,
    last_good: Option<Quota>,
    last_attempt_at: u64,
    backoff_until: u64,
    auto_refresh_paused: bool,
    in_flight: bool,
}

fn backoff_error(backoff_until: u64, now_ms: u64) -> String {
    let left = backoff_until.saturating_sub(now_ms);
    if left < 60_000 {
        "Rate limited — retrying in <1m".to_owned()
    } else {
        format!("Rate limited — retrying in {}m", left.div_ceil(60_000))
    }
}

/// Whether a last good answer is too old to show: past the limit, or
/// about windows that have all reset since.
fn last_good_expired(quota: &Quota, now_ms: u64) -> bool {
    let Some(fetched_at) = quota.fetched_at else {
        return true;
    };
    if now_ms.saturating_sub(fetched_at) > MAX_STALE_LAST_GOOD_MS {
        return true;
    }
    let mut resets = quota.windows.iter().filter_map(|window| window.resets_at).peekable();
    resets.peek().is_some() && resets.all(|at| at <= now_ms)
}

/// Check a quota read back from disk, and mark it stale if it has aged.
fn restored_quota(provider: ProviderId, saved: &Value, now_ms: u64) -> Option<Quota> {
    let mut quota: Quota = serde_json::from_value(saved.clone()).ok()?;
    let sound = quota.provider == provider
        && quota.status == Status::Ok
        && !quota.windows.is_empty()
        && quota.windows.iter().all(|window| {
            !window.id.trim().is_empty()
                && !window.label.trim().is_empty()
                && window.used_percent <= 100
        });
    let fetched_at = quota.fetched_at.filter(|_| sound)?;
    quota.display_name = provider.display_name().to_owned();
    quota.short_name = provider.short_name().to_owned();
    quota.error = None;
    quota.is_stale = now_ms.saturating_sub(fetched_at) >= CACHE_TTL_MS;
    (!last_good_expired(&quota, now_ms)).then_some(quota)
}

/// What is known of every provider, and when each should be asked again.
/// It asks nothing itself: the caller runs the probes ([`Service::begin`]
/// says which) and hands back what they found ([`Service::finish`]).
pub struct Service {
    states: BTreeMap<ProviderId, ProviderState>,
    cache_file: Option<PathBuf>,
}

impl Service {
    /// Start from the cache file, if there is one and it is still good.
    pub fn load(cache_file: Option<&Path>, now_ms: u64) -> Service {
        let mut states: BTreeMap<ProviderId, ProviderState> = ProviderId::ALL
            .into_iter()
            .map(|provider| {
                let state = ProviderState {
                    current: Quota::new(provider, Status::Loading),
                    last_good: None,
                    last_attempt_at: 0,
                    backoff_until: 0,
                    auto_refresh_paused: false,
                    in_flight: false,
                };
                (provider, state)
            })
            .collect();
        let saved = cache_file
            .and_then(|file| std::fs::read(file).ok())
            .and_then(|raw| serde_json::from_slice::<Value>(&raw).ok());
        for (provider, state) in &mut states {
            let Some(saved) = &saved else {
                break;
            };
            let restored = saved
                .get("providers")
                .and_then(|providers| providers.get(provider.key()))
                .and_then(|quota| restored_quota(*provider, quota, now_ms));
            if let Some(restored) = restored {
                state.last_attempt_at = restored.fetched_at.unwrap_or(0);
                state.current = restored.clone();
                state.last_good = Some(restored);
            }
            let backoff = saved
                .get("backoffUntil")
                .and_then(|backoffs| number_of(backoffs, provider.key()))
                .filter(|until| until.is_finite() && *until > now_ms as f64);
            if let Some(backoff) = backoff {
                let until = (backoff as u64).min(now_ms + MAX_BACKOFF_MS);
                state.backoff_until = until;
                state.current = match &state.last_good {
                    Some(good) => Quota {
                        is_stale: true,
                        error: Some(backoff_error(until, now_ms)),
                        ..good.clone()
                    },
                    None => Quota::failed(*provider, Status::Error, backoff_error(until, now_ms)),
                };
            }
        }
        Service { states, cache_file: cache_file.map(Path::to_owned) }
    }

    fn persist(&self, now_ms: u64) {
        let Some(file) = &self.cache_file else {
            return;
        };
        let mut providers = serde_json::Map::new();
        let mut backoffs = serde_json::Map::new();
        for (provider, state) in &self.states {
            if let Some(good) =
                state.last_good.as_ref().filter(|good| !last_good_expired(good, now_ms))
                && let Ok(value) = serde_json::to_value(good)
            {
                providers.insert(provider.key().to_owned(), value);
            }
            if state.backoff_until > now_ms {
                let until = state.backoff_until.min(now_ms + MAX_BACKOFF_MS);
                backoffs.insert(provider.key().to_owned(), until.into());
            }
        }
        let mut payload =
            serde_json::Map::from_iter([("providers".to_owned(), Value::Object(providers))]);
        if !backoffs.is_empty() {
            payload.insert("backoffUntil".to_owned(), Value::Object(backoffs));
        }
        if let Ok(text) = serde_json::to_string_pretty(&Value::Object(payload)) {
            let _ = write_atomic(file, text.as_bytes());
        }
    }

    /// The providers to ask now, each marked as being asked. A provider
    /// that is backing off is never asked, even when the user asks: going
    /// back early to an endpoint that said "too many" can prolong it.
    pub fn begin(&mut self, force: bool, now_ms: u64) -> Vec<ProviderId> {
        let mut due = Vec::new();
        for (provider, state) in &mut self.states {
            let expired = state.last_attempt_at == 0
                || now_ms.saturating_sub(state.last_attempt_at) >= CACHE_TTL_MS;
            let wanted = force || (expired && !state.auto_refresh_paused);
            if state.in_flight || now_ms < state.backoff_until || !wanted {
                continue;
            }
            // From when the asking starts, not when a slow probe ends, so
            // that five minutes do not become ten.
            state.last_attempt_at = now_ms;
            state.in_flight = true;
            due.push(*provider);
        }
        due
    }

    /// Take what a probe found. A failure keeps the last good answer on
    /// show, marked stale, while it is recent enough to mean something.
    pub fn finish(&mut self, provider: ProviderId, outcome: Outcome, now_ms: u64) {
        let Some(state) = self.states.get_mut(&provider) else {
            return;
        };
        state.in_flight = false;
        let previous_backoff = state.backoff_until;
        state.backoff_until = match outcome.backoff_ms.filter(|ms| *ms > 0) {
            Some(ms) => now_ms + ms.min(MAX_BACKOFF_MS),
            None => 0,
        };
        state.auto_refresh_paused = outcome.pause_auto_refresh;
        let backoff_changed = state.backoff_until != previous_backoff;
        let quota = outcome.quota;
        let persist = match quota.status {
            Status::Ok => {
                let fresh = Quota {
                    fetched_at: quota.fetched_at.or(Some(now_ms)),
                    is_stale: false,
                    error: None,
                    ..quota
                };
                state.current = fresh.clone();
                state.last_good = Some(fresh);
                true
            }
            Status::Unavailable => {
                state.current = quota;
                state.last_good = None;
                true
            }
            _ => {
                let had_good = state.last_good.is_some();
                match state.last_good.clone().filter(|good| !last_good_expired(good, now_ms)) {
                    Some(good) => {
                        state.current = Quota { is_stale: true, error: quota.error, ..good }
                    }
                    None => {
                        state.last_good = None;
                        state.current = quota;
                    }
                }
                backoff_changed || (had_good && state.last_good.is_none())
            }
        };
        if persist {
            self.persist(now_ms);
        }
    }

    /// A probe that never answered.
    pub fn fail(&mut self, provider: ProviderId, message: &str, now_ms: u64) {
        let outcome = Outcome::from(Quota::failed(provider, Status::Error, message));
        let backoff = self.states.get(&provider).map_or(0, |state| state.backoff_until);
        self.finish(provider, outcome, now_ms);
        // A probe that died says nothing about backing off.
        if let Some(state) = self.states.get_mut(&provider) {
            state.backoff_until = backoff;
        }
    }

    /// What to show now.
    pub fn response(&mut self, now_ms: u64) -> Response {
        let mut newest = None;
        let mut is_refreshing = false;
        let mut providers = Vec::new();
        for provider in ProviderId::ALL {
            let Some(state) = self.states.get_mut(&provider) else {
                continue;
            };
            is_refreshing |= state.in_flight;
            // An old answer is dropped once it means nothing.
            if state.current.status == Status::Ok && last_good_expired(&state.current, now_ms) {
                state.last_good = None;
                let error = state.current.error.clone();
                state.current = Quota::failed(
                    provider,
                    Status::Error,
                    error.unwrap_or_else(|| "Cached subscription quota has expired".to_owned()),
                )
                .with_plan(state.current.plan_label.clone());
            }
            let mut quota = state.current.clone();
            newest = newest.max(quota.fetched_at);
            if now_ms < state.backoff_until {
                quota.is_stale |= quota.status == Status::Ok;
                quota.error = Some(backoff_error(state.backoff_until, now_ms));
            } else if quota.status == Status::Ok
                && quota.fetched_at.is_some_and(|at| now_ms.saturating_sub(at) >= CACHE_TTL_MS)
            {
                quota.is_stale = true;
            }
            providers.push(quota);
        }
        Response { providers, fetched_at: newest, is_refreshing }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const NOW: u64 = 1_800_000_000_000;

    fn env(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs.iter().map(|(name, value)| ((*name).to_owned(), (*value).to_owned())).collect()
    }

    #[test]
    fn claudes_keychain_item_is_named_for_its_config_directory() {
        assert_eq!(claude_keychain_service_name(None), "Claude Code-credentials");
        assert_eq!(claude_keychain_service_name(Some("  ")), "Claude Code-credentials");
        let default = home_dir().join(".claude");
        assert_eq!(
            claude_keychain_service_name(Some(&format!("{}/", default.display()))),
            "Claude Code-credentials"
        );
        let custom = claude_keychain_service_name(Some("/tmp/other-claude"));
        assert!(
            custom.starts_with("Claude Code-credentials-")
                && custom.len() == "Claude Code-credentials-".len() + 8
        );
        // The same directory written another way is the same item.
        assert_eq!(custom, claude_keychain_service_name(Some("/tmp/x/../other-claude/")));
    }

    #[test]
    fn credentials_are_read_bare_or_as_claude_stores_them() {
        assert_eq!(parse_claude_credentials("  sk-token \n").unwrap().access_token, "sk-token");
        let stored = json!({ "claudeAiOauth": { "accessToken": " abc ", "subscriptionType": "max", "rateLimitTier": "default_claude_max_20x", "expiresAt": 123 } });
        let read = parse_claude_credentials(&stored.to_string()).unwrap();
        assert_eq!(read.access_token, "abc");
        assert_eq!(read.expires_at, Some(123));
        assert_eq!(
            format_claude_plan_label(
                read.subscription_type.as_deref(),
                read.rate_limit_tier.as_deref()
            ),
            Some("Max 20x".to_owned())
        );
        assert_eq!(
            parse_claude_credentials(r#"{"accessToken":"flat"}"#).unwrap().access_token,
            "flat"
        );
        assert_eq!(parse_claude_credentials(r#"{"claudeAiOauth":{"accessToken":" "}}"#), None);
        assert_eq!(parse_claude_credentials("{not json"), None);
        assert_eq!(parse_claude_credentials(""), None);
    }

    #[test]
    fn plans_are_named() {
        let plan = |sub: Option<&str>, tier: Option<&str>| format_claude_plan_label(sub, tier);
        assert_eq!(plan(None, Some("max-5x")).as_deref(), Some("Max 5x"));
        assert_eq!(plan(None, Some("claude_max")).as_deref(), Some("Max"));
        assert_eq!(plan(Some("x"), Some("default_claude_pro")).as_deref(), Some("Pro"));
        assert_eq!(plan(Some("team"), Some("something_else")).as_deref(), Some("Team"));
        assert_eq!(plan(Some("  "), None), None);
        assert_eq!(plan(None, None), None);
        assert_eq!(format_codex_plan_label(Some("prolite")).as_deref(), Some("Pro Lite"));
        assert_eq!(
            format_codex_plan_label(Some("self_serve_business")).as_deref(),
            Some("Self Serve Business")
        );
        assert_eq!(format_codex_plan_label(Some("unknown")), None);
        assert_eq!(format_codex_plan_label(None), None);
    }

    #[test]
    fn claudes_answer_becomes_windows() {
        let answer = json!({
            "five_hour": { "utilization": 41.6, "resets_at": "2027-01-15T10:00:00Z" },
            "seven_day": { "utilization": 87, "resets_at": "2027-01-20T00:00:00+00:00" },
            "seven_day_opus": { "utilization": 12, "resets_at": null },
            "limits": [
                { "kind": "model", "group": "weekly", "percent": 55, "scope": { "model": { "display_name": "Fable" } }, "resets_at": "2027-01-20T00:00:00Z" },
                { "kind": "model", "group": "weekly", "percent": 99, "scope": { "model": { "display_name": "Opus" } } },
                { "kind": "five_hour", "percent": 1 },
                { "kind": "weekly_all", "percent": 2 },
                { "kind": "model" }
            ],
            "extra_usage": { "is_enabled": true, "used_credits": 1234, "monthly_limit": 5000, "decimal_places": 2 }
        });
        let quota = parse_claude_usage_response(&answer, Some("Max 20x".to_owned()), NOW);
        assert_eq!(quota.status, Status::Ok);
        let shown: Vec<(&str, u32)> =
            quota.windows.iter().map(|w| (w.label.as_str(), w.used_percent)).collect();
        // The account's windows as given, the listed ones only filling gaps;
        // Opus is not listed twice.
        assert_eq!(
            shown,
            [("5h", 42), ("Weekly", 87), ("Opus · Weekly", 12), ("Fable · Weekly", 55)]
        );
        assert_eq!(quota.windows[3].group.as_deref(), Some("Models"));
        assert!(quota.windows[0].resets_at.is_some() && quota.windows[2].resets_at.is_none());
        // The headline is the account's fullest window, not a model's.
        assert_eq!(quota.primary_window_id.as_deref(), Some("seven_day"));
        assert_eq!(quota.headline().unwrap().used_percent, 87);
        assert_eq!(quota.extra_note.as_deref(), Some("Extra usage: $12.34 / $50.00"));
        assert_eq!(quota.plan_label.as_deref(), Some("Max 20x"));
    }

    #[test]
    fn claudes_answer_without_windows_or_shape() {
        let only_limits = json!({ "limits": [{ "kind": "weekly_all", "percent": 30 }, { "group": "five_hour", "percent": 130 }],
            "spend": { "enabled": true, "used": { "amount_minor": 250, "exponent": 2, "currency": "EUR" }, "limit": { "amount_minor": 1000, "currency": "EUR" } } });
        let quota = parse_claude_usage_response(&only_limits, None, NOW);
        let shown: Vec<(&str, u32)> =
            quota.windows.iter().map(|w| (w.id.as_str(), w.used_percent)).collect();
        assert_eq!(shown, [("five_hour", 100), ("seven_day", 30)]);
        assert_eq!(quota.extra_note.as_deref(), Some("Extra spend: EUR 2.50 / EUR 10.00"));

        let empty = parse_claude_usage_response(&json!({}), Some("Pro".to_owned()), NOW);
        assert_eq!((empty.status, empty.plan_label.as_deref()), (Status::Unavailable, Some("Pro")));
        assert_eq!(parse_claude_usage_response(&json!("no"), None, NOW).status, Status::Error);
        let percent = json!({ "five_hour": { "utilization": 5 }, "extra_usage": { "is_enabled": true, "utilization": 12.4 } });
        assert_eq!(
            parse_claude_usage_response(&percent, None, NOW).extra_note.as_deref(),
            Some("Extra usage: 12%")
        );
    }

    #[test]
    fn credentials_come_from_the_environment_the_file_then_the_keychain() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(".credentials.json");
        let asked = std::cell::RefCell::new(Vec::<String>::new());
        let keychain = |service: &str| {
            asked.borrow_mut().push(service.to_owned());
            KeychainLookup {
                stdout: r#"{"claudeAiOauth":{"accessToken":"from-keychain"}}"#.to_owned(),
                exit_code: Some(0),
                timed_out: false,
            }
        };
        let look = |env: &BTreeMap<String, String>, skip_env, skip_file| {
            read_claude_credentials(&CredentialOptions {
                env,
                credentials_file: Some(file.clone()),
                skip_env,
                skip_file,
                read_keychain: Some(&keychain),
                now_ms: NOW,
            })
        };
        let token =
            |found: CredentialLookup| found.credentials.map(|(c, source)| (c.access_token, source));

        let with_token = env(&[("CLAUDE_CODE_OAUTH_TOKEN", "from-env")]);
        assert_eq!(
            token(look(&with_token, false, false)),
            Some(("from-env".to_owned(), CredentialSource::Env))
        );
        // No file yet: the Keychain is asked.
        assert_eq!(
            token(look(&with_token, true, false)),
            Some(("from-keychain".to_owned(), CredentialSource::Keychain))
        );

        std::fs::write(
            &file,
            json!({ "claudeAiOauth": { "accessToken": "from-file", "expiresAt": NOW + 1 } })
                .to_string(),
        )
        .unwrap();
        asked.borrow_mut().clear();
        assert_eq!(
            token(look(&env(&[]), false, false)),
            Some(("from-file".to_owned(), CredentialSource::File))
        );
        // A good file means the Keychain is never troubled.
        assert!(asked.borrow().is_empty());
        // An expired file is passed over.
        std::fs::write(
            &file,
            json!({ "claudeAiOauth": { "accessToken": "old", "expiresAt": NOW - 1 } }).to_string(),
        )
        .unwrap();
        assert_eq!(token(look(&env(&[]), false, false)).unwrap().1, CredentialSource::Keychain);

        // A custom directory's item is tried first, then the default one.
        asked.borrow_mut().clear();
        let nothing = |_: &str| KeychainLookup {
            stdout: String::new(),
            exit_code: Some(44),
            timed_out: false,
        };
        let custom = env(&[("CLAUDE_CONFIG_DIR", "/tmp/other-claude")]);
        let found = read_claude_credentials(&CredentialOptions {
            env: &custom,
            credentials_file: Some(dir.path().join("none")),
            skip_env: false,
            skip_file: false,
            read_keychain: Some(&|service| {
                asked.borrow_mut().push(service.to_owned());
                nothing(service)
            }),
            now_ms: NOW,
        });
        assert_eq!(found, CredentialLookup::default());
        assert_eq!(asked.borrow().len(), 2);
        assert_eq!(asked.borrow()[1], "Claude Code-credentials");

        // A Keychain that will not answer is reported as such.
        for (exit_code, timed_out) in
            [(Some(36), false), (Some(51), false), (Some(128), false), (None, true)]
        {
            let blocked = read_claude_credentials(&CredentialOptions {
                env: &env(&[]),
                credentials_file: Some(dir.path().join("none")),
                skip_env: false,
                skip_file: false,
                read_keychain: Some(&|_| KeychainLookup {
                    stdout: String::new(),
                    exit_code,
                    timed_out,
                }),
                now_ms: NOW,
            });
            assert!(blocked.keychain_blocked && blocked.credentials.is_none());
        }
    }

    fn credentials(token: &str, source: CredentialSource) -> CredentialLookup {
        CredentialLookup {
            credentials: Some((parse_claude_credentials(token).unwrap(), source)),
            keychain_blocked: false,
        }
    }

    fn answer(status: u16, body: &str) -> Result<HttpAnswer, HttpFailure> {
        Ok(HttpAnswer { status, retry_after: None, body: body.to_owned() })
    }

    #[test]
    fn claude_is_asked_and_its_refusals_are_explained() {
        let good = json!({ "five_hour": { "utilization": 10 } }).to_string();
        let from_keychain = |_: bool, _: bool| credentials("kc", CredentialSource::Keychain);

        let ok = fetch_claude(&from_keychain, &|_| answer(200, &good), NOW);
        assert_eq!((ok.quota.status, ok.quota.fetched_at), (Status::Ok, Some(NOW)));

        let nobody =
            fetch_claude(&|_, _| CredentialLookup::default(), &|_| answer(200, &good), NOW);
        assert_eq!(nobody.quota.status, Status::Unavailable);
        assert_eq!(nobody.quota.error.as_deref(), Some("Not signed in to Claude Code"));

        let blocked = fetch_claude(
            &|_, _| CredentialLookup { credentials: None, keychain_blocked: true },
            &|_| answer(200, &good),
            NOW,
        );
        assert!(blocked.pause_auto_refresh && blocked.quota.status == Status::Error);

        let limited = fetch_claude(
            &from_keychain,
            &|_| {
                Ok(HttpAnswer {
                    status: 429,
                    retry_after: Some("30".to_owned()),
                    body: String::new(),
                })
            },
            NOW,
        );
        // Never sooner than ten minutes, never later than an hour.
        assert_eq!(limited.backoff_ms, Some(CLAUDE_RATE_LIMIT_BACKOFF_MS));
        let long = fetch_claude(
            &from_keychain,
            &|_| {
                Ok(HttpAnswer {
                    status: 429,
                    retry_after: Some("999999".to_owned()),
                    body: String::new(),
                })
            },
            NOW,
        );
        assert_eq!(long.backoff_ms, Some(MAX_BACKOFF_MS));

        let expired = fetch_claude(&from_keychain, &|_| answer(401, ""), NOW);
        assert!(expired.quota.error.unwrap().contains("expired"));
        let broken = fetch_claude(&from_keychain, &|_| answer(503, ""), NOW);
        assert_eq!(broken.quota.error.as_deref(), Some("Claude usage API returned HTTP 503"));
        let slow = fetch_claude(&from_keychain, &|_| Err(HttpFailure::TimedOut), NOW);
        assert_eq!(slow.quota.error.as_deref(), Some("Claude usage request timed out"));
        let away = fetch_claude(&from_keychain, &|_| Err(HttpFailure::Unreachable), NOW);
        assert_eq!(away.quota.error.as_deref(), Some("Failed to reach Claude usage API"));
    }

    #[test]
    fn a_refused_token_gives_way_to_the_next_source() {
        let good = json!({ "five_hour": { "utilization": 10 } }).to_string();
        let tried = std::cell::RefCell::new(Vec::<String>::new());
        // The environment's token is refused, the file's too; the Keychain's works.
        let read = |skip_env: bool, skip_file: bool| match (skip_env, skip_file) {
            (false, _) => credentials("env-token", CredentialSource::Env),
            (true, false) => credentials("file-token", CredentialSource::File),
            (true, true) => credentials(
                r#"{"accessToken":"kc-token","subscriptionType":"pro"}"#,
                CredentialSource::Keychain,
            ),
        };
        let ask = |token: &str| {
            tried.borrow_mut().push(token.to_owned());
            if token == "kc-token" { answer(200, &good) } else { answer(401, "") }
        };
        let outcome = fetch_claude(&read, &ask, NOW);
        assert_eq!(*tried.borrow(), ["env-token", "file-token", "kc-token"]);
        assert_eq!(
            (outcome.quota.status, outcome.quota.plan_label.as_deref()),
            (Status::Ok, Some("Pro"))
        );

        // If the Keychain then blocks, that is what is said.
        let blocked = fetch_claude(
            &|skip_env, _| match skip_env {
                false => credentials("env-token", CredentialSource::Env),
                true => CredentialLookup { credentials: None, keychain_blocked: true },
            },
            &|_| answer(403, ""),
            NOW,
        );
        assert!(blocked.pause_auto_refresh);
    }

    #[test]
    fn http_answers_and_retry_after_are_read() {
        let raw = "HTTP/1.1 200 Connection established\r\n\r\nHTTP/2 429 \r\ncontent-type: application/json\r\nRetry-After: 120\r\n\r\n{\"a\":1}";
        let read = parse_http_answer(raw).unwrap();
        assert_eq!(
            (read.status, read.retry_after.as_deref(), read.body.as_str()),
            (429, Some("120"), "{\"a\":1}")
        );
        assert!(parse_http_answer("not http").is_none());
        assert_eq!(parse_retry_after_ms(Some("120"), NOW), Some(120_000));
        assert_eq!(parse_retry_after_ms(Some("1.5"), NOW), Some(1_500));
        assert_eq!(parse_retry_after_ms(Some("0"), NOW), None);
        assert_eq!(parse_retry_after_ms(Some(" "), NOW), None);
        assert_eq!(parse_retry_after_ms(None, NOW), None);
        let later = crate::time::iso8601(NOW + 90_000);
        assert_eq!(parse_retry_after_ms(Some(&later), NOW), Some(90_000));
        assert_eq!(parse_retry_after_ms(Some(&crate::time::iso8601(NOW - 1)), NOW), None);
        // As HTTP writes a date.
        assert_eq!(parse_http_date("Thu, 01 Jan 1970 00:00:00 GMT"), Some(0));
        assert_eq!(parse_http_date("Wed, 21 Oct 2015 07:28:00 GMT"), Some(1_445_412_480_000));
        assert_eq!(parse_http_date("Tue, 29 Feb 2028 23:59:59 GMT"), Some(1_835_481_599_000));
        assert_eq!(parse_http_date("Wed, 21 Oct 2015 07:28:00 PST"), None);
        assert_eq!(parse_http_date("soon"), None);
        let now = 1_445_412_480_000 - 30 * 60_000;
        assert_eq!(
            parse_retry_after_ms(Some("Wed, 21 Oct 2015 07:28:00 GMT"), now),
            Some(30 * 60_000)
        );
        // A token that could write lines of its own into curl's configuration is not sent.
        assert_eq!(
            query_claude_usage("abc\nurl = \"https://elsewhere.test\"").err(),
            Some(HttpFailure::Unreachable)
        );
    }

    #[test]
    fn codexs_answer_becomes_windows() {
        let limits = json!({ "id": 3, "result": {
            "rateLimits": { "limitId": "codex", "planType": "pro",
                "secondary": { "usedPercent": 64.4, "windowDurationMins": 10080, "resetsAt": 1_800_000_000 },
                "primary": { "usedPercent": 12, "windowDurationMins": 300, "resetsAt": 1_800_000_000_000u64 },
                "credits": { "hasCredits": true, "balance": "42" } },
            "rateLimitsByLimitId": {
                "codex": { "primary": { "usedPercent": 99 } },
                "spark": { "limitName": "Spark", "primary": { "usedPercent": 5, "windowDurationMins": 1440 }, "secondary": { "usedPercent": 6 } }
            } } });
        let account =
            json!({ "id": 2, "result": { "account": { "type": "chatgpt", "planType": "plus" } } });
        let quota = parse_codex_rate_limits_response(Some(&limits), Some(&account), NOW);
        let shown: Vec<(&str, &str, u32)> = quota
            .windows
            .iter()
            .map(|w| (w.id.as_str(), w.label.as_str(), w.used_percent))
            .collect();
        // The shorter window first; the main bucket is not repeated.
        assert_eq!(
            shown,
            [
                ("codex_primary", "5h", 12),
                ("codex_secondary", "Weekly", 64),
                ("spark_primary", "Daily", 5),
                ("spark_secondary", "Secondary", 6)
            ]
        );
        assert_eq!(quota.windows[2].group.as_deref(), Some("Spark"));
        // Seconds and milliseconds are both understood.
        assert_eq!(quota.windows[0].resets_at, quota.windows[1].resets_at);
        assert_eq!(quota.primary_window_id.as_deref(), Some("codex_secondary"));
        assert_eq!(quota.plan_label.as_deref(), Some("Pro"));
        assert_eq!(quota.extra_note.as_deref(), Some("Credits: 42"));
    }

    #[test]
    fn codexs_refusals_are_explained() {
        let error = json!({ "id": 3, "error": { "message": "  rate   limits\nunavailable " } });
        let api_key = json!({ "result": { "account": { "type": "apiKey" } } });
        let signed_out = json!({ "result": { "account": null, "requiresOpenaiAuth": true } });
        let chatgpt = json!({ "result": { "account": { "type": "chatgpt", "planType": "team" } } });
        let said = |limits: Option<&Value>, account: Option<&Value>| {
            let quota = parse_codex_rate_limits_response(limits, account, NOW);
            (quota.status, quota.error.unwrap_or_default())
        };
        assert_eq!(said(Some(&error), Some(&api_key)).0, Status::Unavailable);
        assert_eq!(
            said(Some(&error), Some(&signed_out)),
            (Status::Unavailable, "Not signed in to Codex".to_owned())
        );
        assert_eq!(
            said(Some(&error), Some(&chatgpt)),
            (Status::Error, "rate limits unavailable".to_owned())
        );
        assert_eq!(said(None, Some(&chatgpt)).1, "Unexpected response from Codex app-server");
        assert_eq!(said(None, Some(&api_key)).0, Status::Unavailable);
        let empty = json!({ "result": { "rateLimits": {} } });
        assert_eq!(said(Some(&empty), Some(&signed_out)).1, "Not signed in to Codex");
        assert_eq!(
            said(Some(&empty), Some(&chatgpt)).1,
            "No subscription quota windows reported by Codex"
        );
        let resets = json!({ "result": { "rateLimits": { "primary": { "usedPercent": 1 } }, "rateLimitResetCredits": { "availableCount": 1 } } });
        let quota = parse_codex_rate_limits_response(Some(&resets), Some(&chatgpt), NOW);
        assert_eq!(quota.extra_note.as_deref(), Some("1 reset credit available"));
        assert_eq!(quota.plan_label.as_deref(), Some("Team"));
    }

    #[test]
    fn windows_are_named_by_their_length() {
        let label = |minutes: Option<f64>| format_duration_window_label(minutes, "Limit");
        assert_eq!(label(Some(10080.)), "Weekly");
        assert_eq!(label(Some(1440.)), "Daily");
        assert_eq!(label(Some(4320.)), "3d");
        assert_eq!(label(Some(300.)), "5h");
        assert_eq!(label(Some(45.)), "45m");
        assert_eq!(label(Some(0.)), "Limit");
        assert_eq!(label(None), "Limit");
    }

    /// A shell script standing in for a provider's command.
    fn script(dir: &Path, name: &str, body: &str) -> Vec<String> {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        vec![path.to_string_lossy().into_owned()]
    }

    fn path_env() -> BTreeMap<String, String> {
        env(&[("PATH", "/usr/bin:/bin")])
    }

    #[test]
    fn codex_is_asked_over_its_standard_streams() {
        let dir = tempfile::tempdir().unwrap();
        // Answers once it has been asked for the rate limits.
        let server = script(
            dir.path(),
            "codex",
            r#"while read line; do
  case "$line" in
    *account/rateLimits/read*) echo 'noise'; echo '{"id":2,"result":{"account":{"type":"chatgpt","planType":"plus"}}}'; echo '{"id":3,"result":{"rateLimits":{"primary":{"usedPercent":7,"windowDurationMins":300}}}}';;
  esac
done"#,
        );
        let outcome = fetch_codex_with(&server, &path_env(), Duration::from_secs(10));
        assert_eq!(outcome.quota.status, Status::Ok, "{:?}", outcome.quota.error);
        assert_eq!(outcome.quota.headline().unwrap().used_percent, 7);
        assert_eq!(outcome.quota.plan_label.as_deref(), Some("Plus"));

        let silent = script(dir.path(), "silent", "sleep 30");
        let outcome = fetch_codex_with(&silent, &path_env(), Duration::from_millis(300));
        assert_eq!(outcome.quota.error.as_deref(), Some("Codex quota query timed out"));
        let gone = script(dir.path(), "gone", "exit 0");
        let outcome = fetch_codex_with(&gone, &path_env(), Duration::from_secs(5));
        assert_eq!(outcome.quota.error.as_deref(), Some("Codex app-server returned no data"));
        let missing = vec![dir.path().join("nothing").to_string_lossy().into_owned()];
        let outcome = fetch_codex_with(&missing, &path_env(), Duration::from_secs(1));
        assert_eq!(outcome.quota.error.as_deref(), Some("Failed to query Codex app-server"));
    }

    #[test]
    fn antigravitys_answer_becomes_windows() {
        let raw = format!(
            "warming up\n{}",
            json!({ "status": "SUCCESS", "command": { "data": { "groups": [
                { "name": "Gemini Models", "buckets": [
                    { "id": "g", "window": "weekly", "remaining_fraction": 0.25, "reset_time": "2027-01-20T00:00:00Z" },
                    { "id": "g", "window": "5h", "remainingFraction": 0.9 },
                    { "window": "monthly", "remaining_fraction": 1.5 },
                    { "name": "Fable limit remaining", "remaining_fraction": 0.5 },
                    { "id": "skipped" }
                ] },
                "nonsense",
                { "buckets": [{ "id": "x", "window": "daily", "remaining_fraction": 0 }] }
            ] } } })
        );
        let quota = parse_antigravity_usage_response(&raw, NOW);
        let shown: Vec<(&str, &str, u32)> = quota
            .windows
            .iter()
            .map(|w| (w.id.as_str(), w.label.as_str(), w.used_percent))
            .collect();
        assert_eq!(
            shown,
            [
                ("g-2", "5h", 10),
                ("g", "Weekly", 75),
                ("Gemini Models-monthly", "monthly", 0),
                ("Gemini Models-3", "Fable", 50),
                ("x", "Daily", 100)
            ]
        );
        assert_eq!(quota.windows[0].group.as_deref(), Some("Gemini Models"));
        assert_eq!(quota.windows[4].group, None);
        assert_eq!(quota.primary_window_id.as_deref(), Some("x"));

        let said = |raw: &str| {
            let quota = parse_antigravity_usage_response(raw, NOW);
            (quota.status, quota.error.unwrap_or_default())
        };
        // A name whose lower case is a different length is still cut where it should be.
        let kelvin = r#"{"command":{"data":{"groups":[{"buckets":[
            {"name":"\u212a LIMIT Remaining","remaining_fraction":1},
            {"name":"limit remaining","remaining_fraction":1,"id":"bare"}]}]}}}"#;
        let labels: Vec<String> = parse_antigravity_usage_response(kelvin, NOW)
            .windows
            .into_iter()
            .map(|w| w.label)
            .collect();
        assert_eq!(labels, ["\u{212a}", "limit remaining"]);
        assert_eq!(said("  ").1, "Antigravity returned empty usage output");
        assert_eq!(said("nothing here").1, "Failed to parse Antigravity usage output");
        assert_eq!(
            said(r#"{"status":"ERROR","error":" quota   service down "}"#).1,
            "quota service down"
        );
        assert_eq!(said(r#"{"status":"FAILED"}"#).1, "Antigravity usage returned status FAILED");
        assert_eq!(
            said(r#"{"status":"SUCCESS"}"#),
            (Status::Unavailable, "No quota groups reported by Antigravity".to_owned())
        );
        assert_eq!(
            said(r#"{"command":{"data":{"groups":[{"buckets":[{"id":"a"}]}]}}}"#).1,
            "No quota buckets reported by Antigravity"
        );
    }

    #[test]
    fn antigravity_is_run_and_its_failures_are_explained() {
        let dir = tempfile::tempdir().unwrap();
        let good = script(
            dir.path(),
            "agy",
            r#"echo '{"status":"SUCCESS","command":{"data":{"groups":[{"buckets":[{"id":"a","window":"5h","remaining_fraction":0.4}]}]}}}'"#,
        );
        let outcome = fetch_antigravity_with(&good, &path_env(), Duration::from_secs(10));
        assert_eq!(outcome.quota.headline().map(|w| w.used_percent), Some(60));
        let signed_out = script(dir.path(), "out", "echo 'Error: Not logged in' >&2; exit 1");
        let outcome = fetch_antigravity_with(&signed_out, &path_env(), Duration::from_secs(10));
        assert_eq!(outcome.quota.status, Status::Unavailable);
        let broken = script(dir.path(), "broken", "exit 3");
        let outcome = fetch_antigravity_with(&broken, &path_env(), Duration::from_secs(10));
        assert_eq!(outcome.quota.error.as_deref(), Some("agy exited with code 3"));
        let slow = script(dir.path(), "slow", "sleep 30");
        let outcome = fetch_antigravity_with(&slow, &path_env(), Duration::from_millis(200));
        assert_eq!(outcome.quota.error.as_deref(), Some("Antigravity usage query timed out"));
    }

    #[test]
    fn the_probe_environment_is_layered() {
        let login = env(&[("A", "login"), ("B", "login"), ("C", "login")]);
        let base = env(&[("B", "base"), ("C", "base")]);
        let merged = build_probe_env(&env(&[("C", "extra")]), Some(&base), &login);
        assert_eq!(merged, env(&[("A", "login"), ("B", "base"), ("C", "extra")]));
        let printed =
            "motd\n__TEMPEST_ENV_START__\0A=1\0B=x=y\0=bad\0plain\0__TEMPEST_ENV_END__\0trailing";
        assert_eq!(parse_null_delimited_env(printed), env(&[("A", "1"), ("B", "x=y")]));
        assert_eq!(parse_null_delimited_env("A=1\0"), env(&[("A", "1")]));
    }

    #[test]
    fn errors_are_kept_short_and_times_are_said_plainly() {
        assert_eq!(truncate_error("  a\n  b  "), "a b");
        let long = truncate_error(&"word ".repeat(100));
        assert!(long.chars().count() <= MAX_ERROR_MESSAGE_LEN && long.ends_with('…'));
        assert_eq!(usage_level(59), Level::Fine);
        assert_eq!(usage_level(60), Level::High);
        assert_eq!(usage_level(85), Level::Critical);
        let countdown = |ms: u64| format_reset_countdown(Some(NOW + ms), NOW).unwrap();
        assert_eq!(countdown(1), "in 1m");
        assert_eq!(countdown(59 * 60_000), "in 59m");
        assert_eq!(countdown(60 * 60_000), "in 1h");
        assert_eq!(countdown(185 * 60_000), "in 3h 5m");
        assert_eq!(countdown(24 * 3_600_000), "in 1d");
        assert_eq!(countdown(52 * 3_600_000), "in 2d 4h");
        assert_eq!(format_reset_countdown(Some(NOW), NOW).as_deref(), Some("resetting soon"));
        assert_eq!(format_reset_countdown(None, NOW), None);
        assert_eq!(format_relative_age(NOW - 59_000, NOW), "just now");
        assert_eq!(format_relative_age(NOW - 12 * 60_000, NOW), "12m ago");
        assert_eq!(format_relative_age(NOW - 3 * 3_600_000, NOW), "3h ago");
        assert_eq!(format_relative_age(NOW + 5, NOW), "just now");
    }

    fn good(provider: ProviderId, percent: u32, now: u64) -> Outcome {
        Quota {
            windows: vec![Window {
                id: "five_hour".to_owned(),
                label: "5h".to_owned(),
                group: None,
                used_percent: percent,
                resets_at: Some(now + 3_600_000),
            }],
            primary_window_id: Some("five_hour".to_owned()),
            fetched_at: Some(now),
            ..Quota::new(provider, Status::Ok)
        }
        .into()
    }

    fn shown(service: &mut Service, provider: ProviderId, now: u64) -> Quota {
        service
            .response(now)
            .providers
            .into_iter()
            .find(|quota| quota.provider == provider)
            .unwrap()
    }

    #[test]
    fn providers_are_asked_when_due_and_not_twice_at_once() {
        let mut service = Service::load(None, NOW);
        assert!(
            service.response(NOW).providers.iter().all(|quota| quota.status == Status::Loading)
        );
        assert_eq!(service.begin(false, NOW), ProviderId::ALL);
        // Already being asked.
        assert!(service.begin(true, NOW + 1).is_empty());
        assert!(service.response(NOW).is_refreshing);
        for provider in ProviderId::ALL {
            service.finish(provider, good(provider, 20, NOW + 2_000), NOW + 2_000);
        }
        let response = service.response(NOW + 2_000);
        assert!(!response.is_refreshing && response.fetched_at == Some(NOW + 2_000));
        // Five minutes run from when the asking began.
        assert!(service.begin(false, NOW + CACHE_TTL_MS - 1).is_empty());
        assert_eq!(service.begin(false, NOW + CACHE_TTL_MS).len(), 3);
        // The user can ask sooner.
        let mut service = Service::load(None, NOW);
        for provider in service.begin(false, NOW) {
            service.finish(provider, good(provider, 20, NOW), NOW);
        }
        assert_eq!(service.begin(true, NOW + 1_000).len(), 3);
    }

    #[test]
    fn a_failure_keeps_the_last_good_answer_as_stale() {
        let mut service = Service::load(None, NOW);
        service.begin(false, NOW);
        service.finish(ProviderId::Claude, good(ProviderId::Claude, 20, NOW), NOW);
        let later = NOW + CACHE_TTL_MS;
        // Aged, it is stale even before anything fails.
        assert!(shown(&mut service, ProviderId::Claude, later).is_stale);
        service.begin(false, later);
        service.fail(ProviderId::Claude, "Claude quota check timed out", later);
        let quota = shown(&mut service, ProviderId::Claude, later);
        assert_eq!((quota.status, quota.is_stale), (Status::Ok, true));
        assert_eq!(quota.error.as_deref(), Some("Claude quota check timed out"));
        assert_eq!(quota.headline().unwrap().used_percent, 20);

        // Once every window has reset, the old answer means nothing.
        let after_reset = NOW + 3_600_000 + CACHE_TTL_MS;
        let quota = shown(&mut service, ProviderId::Claude, after_reset);
        assert_eq!(quota.status, Status::Error);
        assert!(quota.windows.is_empty());

        // "Unavailable" replaces what was there at once.
        service.begin(true, after_reset);
        service.finish(ProviderId::Claude, good(ProviderId::Claude, 5, after_reset), after_reset);
        service.begin(true, after_reset + 1);
        let signed_out =
            Quota::failed(ProviderId::Claude, Status::Unavailable, "Not signed in to Claude Code");
        service.finish(ProviderId::Claude, signed_out.into(), after_reset + 1);
        assert_eq!(
            shown(&mut service, ProviderId::Claude, after_reset + 1).status,
            Status::Unavailable
        );
    }

    #[test]
    fn a_backoff_is_kept_to_even_when_asked_and_a_blocked_keychain_waits_for_the_user() {
        let mut service = Service::load(None, NOW);
        service.begin(false, NOW);
        service.finish(ProviderId::Claude, good(ProviderId::Claude, 20, NOW), NOW);
        service.begin(true, NOW + 1);
        let limited = Outcome {
            quota: Quota::failed(ProviderId::Claude, Status::Error, "Rate limited"),
            backoff_ms: Some(10 * 60_000),
            pause_auto_refresh: false,
        };
        service.finish(ProviderId::Claude, limited, NOW + 1);
        let during = NOW + CACHE_TTL_MS + 1;
        assert!(!service.begin(true, during).contains(&ProviderId::Claude));
        let quota = shown(&mut service, ProviderId::Claude, during);
        assert!(quota.is_stale && quota.error.unwrap().starts_with("Rate limited — retrying in"));
        assert!(service.begin(false, NOW + 1 + 10 * 60_000).contains(&ProviderId::Claude));

        let mut service = Service::load(None, NOW);
        service.begin(false, NOW);
        let blocked = Outcome {
            quota: Quota::failed(ProviderId::Claude, Status::Error, KEYCHAIN_BLOCKED),
            backoff_ms: None,
            pause_auto_refresh: true,
        };
        service.finish(ProviderId::Claude, blocked, NOW);
        // Left alone until the user asks.
        assert!(!service.begin(false, NOW + 10 * CACHE_TTL_MS).contains(&ProviderId::Claude));
        assert!(service.begin(true, NOW + 10 * CACHE_TTL_MS).contains(&ProviderId::Claude));
    }

    #[test]
    fn the_last_good_answers_and_backoffs_outlive_the_app() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("subscription-usage.json");
        let mut service = Service::load(Some(&file), NOW);
        service.begin(false, NOW);
        service.finish(ProviderId::Claude, good(ProviderId::Claude, 33, NOW), NOW);
        service.finish(ProviderId::Codex, good(ProviderId::Codex, 44, NOW), NOW);
        service.begin(true, NOW + 1);
        let limited = Outcome {
            quota: Quota::failed(ProviderId::Codex, Status::Error, "x"),
            backoff_ms: Some(20 * 60_000),
            pause_auto_refresh: false,
        };
        service.finish(ProviderId::Codex, limited, NOW + 1);
        let written = std::fs::read_to_string(&file).unwrap();
        // The shape tempest2 writes.
        assert!(
            written.contains("\"usedPercent\": 33") && written.contains("\"resetsAt\""),
            "{written}"
        );
        assert!(
            written.contains("\"backoffUntil\"") && written.contains("\"shortName\": \"Claude\"")
        );

        // Soon after: both come back, and Claude is not asked again yet.
        let soon = NOW + 60_000;
        let mut again = Service::load(Some(&file), soon);
        assert_eq!(
            shown(&mut again, ProviderId::Claude, soon).headline().unwrap().used_percent,
            33
        );
        let codex = shown(&mut again, ProviderId::Codex, soon);
        assert!(
            codex.is_stale && codex.error.is_some() && codex.headline().unwrap().used_percent == 44
        );
        assert_eq!(again.begin(false, soon), [ProviderId::Antigravity]);

        // Much later: stale but shown, and asked again; a day on, forgotten.
        let hour = NOW + 50 * 60_000;
        let mut later = Service::load(Some(&file), hour);
        assert!(shown(&mut later, ProviderId::Claude, hour).is_stale);
        assert_eq!(later.begin(false, hour).len(), 3);
        let next_day = NOW + MAX_STALE_LAST_GOOD_MS + 1;
        let mut gone = Service::load(Some(&file), next_day);
        assert_eq!(shown(&mut gone, ProviderId::Claude, next_day).status, Status::Loading);

        // A file that is not what it should be is ignored.
        std::fs::write(&file, r#"{"providers":{"claude":{"provider":"codex","status":"ok"}}}"#)
            .unwrap();
        let mut odd = Service::load(Some(&file), NOW);
        assert_eq!(shown(&mut odd, ProviderId::Claude, NOW).status, Status::Loading);
        std::fs::write(&file, "not json").unwrap();
        assert_eq!(Service::load(Some(&file), NOW).begin(false, NOW).len(), 3);
    }
}

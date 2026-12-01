//! Today's token usage and cost, from `ccusage`.
//!
//! Always `ccusage@latest` with live pricing: its offline price table has
//! disagreed with live prices enough to inflate a day's cost by more than
//! half. Two runs are combined: the totals across every agent, and
//! Claude's usage by project. What was last fetched is kept on disk, in
//! the same file and shape as tempest2's.

use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::config::{PathResolver, write_atomic};

/// How long fetched usage is served before it is fetched again.
pub const CACHE_TTL_MS: u64 = 5 * 60 * 1000;
/// How long one run of ccusage may take.
const RUN_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageTokens {
    #[serde(serialize_with = "whole")]
    pub input_tokens: f64,
    #[serde(serialize_with = "whole")]
    pub output_tokens: f64,
    #[serde(serialize_with = "whole")]
    pub cache_creation_tokens: f64,
    #[serde(serialize_with = "whole")]
    pub cache_read_tokens: f64,
    #[serde(serialize_with = "whole")]
    pub total_tokens: f64,
    pub total_cost: f64,
}

/// Token counts are whole numbers, and are written as tempest2 writes them.
fn whole<S: serde::Serializer>(count: &f64, serializer: S) -> Result<S::Ok, S::Error> {
    if count.fract() == 0. && count.abs() < 9e15 {
        serializer.serialize_i64(*count as i64)
    } else {
        serializer.serialize_f64(*count)
    }
}

impl UsageTokens {
    fn plus(self, other: UsageTokens) -> UsageTokens {
        UsageTokens {
            input_tokens: self.input_tokens + other.input_tokens,
            output_tokens: self.output_tokens + other.output_tokens,
            cache_creation_tokens: self.cache_creation_tokens + other.cache_creation_tokens,
            cache_read_tokens: self.cache_read_tokens + other.cache_read_tokens,
            total_tokens: self.total_tokens + other.total_tokens,
            total_cost: self.total_cost + other.total_cost,
        }
    }

    /// Cache reads as a percentage of everything on the input side.
    /// `None` when there was no input.
    pub fn cache_hit_rate(&self) -> Option<f64> {
        let input = self.input_tokens + self.cache_creation_tokens + self.cache_read_tokens;
        (input > 0.).then(|| self.cache_read_tokens / input * 100.)
    }
}

fn sum(entries: impl IntoIterator<Item = UsageTokens>) -> UsageTokens {
    entries.into_iter().fold(UsageTokens::default(), UsageTokens::plus)
}

/// Usage since a date: in all, by agent, and (Claude's) by project.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageData {
    pub daily_totals: Option<UsageTokens>,
    #[serde(default)]
    pub agent_breakdowns: BTreeMap<String, UsageTokens>,
    #[serde(default)]
    pub project_breakdowns: BTreeMap<String, UsageTokens>,
}

/// Usage as the footer shows it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct UsageResponse {
    pub data: UsageData,
    /// The numbers are old, partial, or for another day.
    pub is_stale: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CachedResult {
    pub data: UsageData,
    /// Milliseconds since the epoch; 0 when it must be fetched again.
    pub fetched_at: u64,
    pub since_date: String,
}

/// Read one usage record. The four fields ccusage has always written
/// are required; the newer two are filled in when missing.
fn parse_usage(value: &Value) -> Option<UsageTokens> {
    let number = |key: &str| value.get(key).and_then(Value::as_f64);
    let (input, output) = (number("inputTokens")?, number("outputTokens")?);
    let (cache_read, cost) = (number("cacheReadTokens")?, number("totalCost")?);
    let cache_creation = number("cacheCreationTokens").unwrap_or(0.);
    Some(UsageTokens {
        input_tokens: input,
        output_tokens: output,
        cache_creation_tokens: cache_creation,
        cache_read_tokens: cache_read,
        total_tokens: number("totalTokens").unwrap_or(input + output + cache_creation + cache_read),
        total_cost: cost,
    })
}

fn has_all_fields(value: &Value) -> bool {
    [
        "inputTokens",
        "outputTokens",
        "cacheCreationTokens",
        "cacheReadTokens",
        "totalTokens",
        "totalCost",
    ]
    .iter()
    .all(|key| value.get(key).is_some_and(Value::is_number))
}

fn parse_usage_map(value: Option<&Value>) -> BTreeMap<String, UsageTokens> {
    value
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .filter_map(|(key, value)| Some((key.clone(), parse_usage(value)?)))
        .collect()
}

/// Read `ccusage daily --json --by-agent`: totals across all agents, and
/// each agent's share summed over the days returned.
pub fn parse_unified_response(raw: &str) -> UsageData {
    let Ok(json) = serde_json::from_str::<Value>(raw) else {
        return UsageData::default();
    };
    let mut agents: BTreeMap<String, UsageTokens> = BTreeMap::new();
    let mut days = Vec::new();
    for day in json.get("daily").and_then(Value::as_array).into_iter().flatten() {
        if !day.is_object() {
            continue;
        }
        days.extend(parse_usage(day));
        for entry in day.get("agents").and_then(Value::as_array).into_iter().flatten() {
            let Some(name) =
                entry.get("agent").and_then(Value::as_str).filter(|name| !name.trim().is_empty())
            else {
                continue;
            };
            if let Some(usage) = parse_usage(entry) {
                let total = agents.entry(name.to_owned()).or_default();
                *total = total.plus(usage);
            }
        }
    }
    let totals = json.get("totals").filter(|totals| totals.is_object()).and_then(parse_usage);
    let daily_totals = match totals {
        Some(totals) => Some(totals),
        None if !agents.is_empty() => Some(sum(agents.values().copied())),
        None if !days.is_empty() => Some(sum(days)),
        None => None,
    };
    UsageData { daily_totals, agent_breakdowns: agents, project_breakdowns: BTreeMap::new() }
}

/// Read `ccusage claude daily --json --instances`: Claude's usage by
/// project, each project's days summed.
pub fn parse_response(raw: &str) -> UsageData {
    let Ok(json) = serde_json::from_str::<Value>(raw) else {
        return UsageData::default();
    };
    let mut daily_totals =
        json.get("totals").filter(|totals| totals.is_object()).and_then(parse_usage);
    let mut projects = BTreeMap::new();
    for (slug, entries) in json.get("projects").and_then(Value::as_object).into_iter().flatten() {
        let valid: Vec<UsageTokens> =
            entries.as_array().into_iter().flatten().filter_map(parse_usage).collect();
        if !valid.is_empty() {
            projects.insert(slug.clone(), sum(valid));
        }
    }
    if !projects.is_empty() {
        daily_totals = Some(sum(projects.values().copied()));
    }
    let agent_breakdowns =
        daily_totals.map(|totals| BTreeMap::from([("claude".to_owned(), totals)]));
    UsageData {
        daily_totals,
        agent_breakdowns: agent_breakdowns.unwrap_or_default(),
        project_breakdowns: projects,
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Merged {
    pub data: UsageData,
    /// At least one of the two runs failed.
    pub partial_failure: bool,
}

/// Combine the two runs. When one failed its half is kept from what was
/// last fetched for the same date, and the result is marked partial, so
/// the totals or the project figures do not silently disappear.
pub fn merge_usage_results(
    unified: Option<&UsageData>,
    instances: Option<&UsageData>,
    previous_same_date: Option<&UsageData>,
) -> Merged {
    let unified = unified.filter(|data| data.daily_totals.is_some());
    let instances = instances.filter(|data| data.daily_totals.is_some());
    match (unified, instances) {
        (Some(unified), Some(instances)) => Merged {
            data: UsageData {
                daily_totals: unified.daily_totals,
                agent_breakdowns: unified.agent_breakdowns.clone(),
                project_breakdowns: instances.project_breakdowns.clone(),
            },
            partial_failure: false,
        },
        (Some(unified), None) => Merged {
            data: UsageData {
                daily_totals: unified.daily_totals,
                agent_breakdowns: unified.agent_breakdowns.clone(),
                project_breakdowns: previous_same_date
                    .map(|previous| previous.project_breakdowns.clone())
                    .unwrap_or_default(),
            },
            partial_failure: true,
        },
        (None, Some(instances)) => {
            let totals_from =
                previous_same_date.filter(|data| data.daily_totals.is_some()).unwrap_or(instances);
            Merged {
                data: UsageData {
                    daily_totals: totals_from.daily_totals,
                    agent_breakdowns: totals_from.agent_breakdowns.clone(),
                    project_breakdowns: instances.project_breakdowns.clone(),
                },
                partial_failure: true,
            }
        }
        (None, None) => Merged { data: UsageData::default(), partial_failure: true },
    }
}

/// Check what was kept on disk. A cache from before the newer fields is
/// kept, with `fetched_at` 0 so that it is shown as stale and replaced.
pub fn normalize_persisted_cache(raw: &Value) -> Option<CachedResult> {
    let data = raw.get("data").filter(|data| data.is_object())?;
    let totals = data.get("dailyTotals").filter(|totals| totals.is_object())?;
    let daily = parse_usage(totals)?;
    let agents = data.get("agentBreakdowns");
    let fetched_at = raw
        .get("fetchedAt")
        .and_then(Value::as_f64)
        .filter(|at| at.is_finite() && *at > 0.)
        .map_or(0, |at| at as u64);
    let current = has_all_fields(totals) && agents.is_some_and(Value::is_object) && fetched_at > 0;
    Some(CachedResult {
        data: UsageData {
            daily_totals: Some(daily),
            agent_breakdowns: parse_usage_map(agents),
            project_breakdowns: parse_usage_map(data.get("projectBreakdowns")),
        },
        fetched_at: if current { fetched_at } else { 0 },
        since_date: raw.get("sinceDate").and_then(Value::as_str).unwrap_or_default().to_owned(),
    })
}

/// A workspace's path as ccusage names the project: `/` becomes `-`.
pub fn project_slug(path: &str) -> String {
    path.replace('/', "-")
}

/// A token count in little room: 288, 4.4K, 12.7M.
pub fn format_tokens(count: f64) -> String {
    if count >= 999_950. {
        format!("{:.1}M", count / 1_000_000.)
    } else if count >= 1_000. {
        format!("{:.1}K", count / 1_000.)
    } else {
        format!("{}", count.round() as u64)
    }
}

/// A token count in full, with commas: 163,409,497.
pub fn format_tokens_exact(count: f64) -> String {
    let digits = format!("{}", count.round().max(0.) as u64);
    let mut out = String::new();
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

pub fn format_cost(cost: f64) -> String {
    if cost > 0. && cost < 0.01 { "<$0.01".to_owned() } else { format!("${cost:.2}") }
}

/// An agent as ccusage names it, for showing.
pub fn format_agent_name(agent: &str) -> String {
    let key = agent.trim().to_lowercase();
    let known = match key.as_str() {
        "" => "Unknown",
        "opencode" => "OpenCode",
        "openclaw" => "OpenClaw",
        "zcode" => "ZCode",
        "dsh" => "DeepSeek",
        _ => "",
    };
    if !known.is_empty() {
        return known.to_owned();
    }
    let mut letters = key.chars();
    letters.next().map(|first| first.to_uppercase().chain(letters).collect()).unwrap_or_default()
}

/// Agents by cost, then tokens, then name.
pub fn sort_agent_breakdowns(agents: &BTreeMap<String, UsageTokens>) -> Vec<(String, UsageTokens)> {
    let mut rows: Vec<(String, UsageTokens)> =
        agents.iter().map(|(agent, usage)| (format_agent_name(agent), *usage)).collect();
    rows.sort_by(|a, b| {
        b.1.total_cost
            .total_cmp(&a.1.total_cost)
            .then(b.1.total_tokens.total_cmp(&a.1.total_tokens))
            .then(a.0.cmp(&b.0))
    });
    rows
}

/// Today in local time, as ccusage's `--since` wants it: `YYYYMMDD`.
pub fn today_string() -> Option<String> {
    let output = Command::new("/bin/date").arg("+%Y%m%d").output().ok()?;
    let date = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    (date.len() == 8 && date.bytes().all(|byte| byte.is_ascii_digit())).then_some(date)
}

/// The command that runs the latest ccusage: with Bun if it is installed,
/// as tempest2 does, otherwise with npx.
pub fn ccusage_command(resolver: &PathResolver) -> Option<Vec<String>> {
    let path = |binary| {
        resolver.resolve(binary, None).ok().map(|path| path.to_string_lossy().into_owned())
    };
    if let Some(bun) = path("bun") {
        return Some(vec![bun, "x".to_owned(), "ccusage@latest".to_owned()]);
    }
    Some(vec![path("npx")?, "-y".to_owned(), "ccusage@latest".to_owned()])
}

/// Run a command for its output. `None` if it fails or takes too long.
pub fn run_for_output(command: &[String], arguments: &[&str], search_path: &str) -> Option<String> {
    let (program, first) = command.split_first()?;
    let mut child = Command::new(program)
        .args(first)
        .args(arguments)
        .env("PATH", search_path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    // Read as it runs, or a long report would fill the pipe and stall it.
    let mut stdout = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let mut output = String::new();
        stdout.read_to_string(&mut output).ok().map(|_| output)
    });
    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if started.elapsed() < RUN_TIMEOUT => {
                std::thread::sleep(Duration::from_millis(50))
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };
    let output = reader.join().ok().flatten();
    status.filter(|status| status.success()).and(output)
}

/// Fetch usage since a date. One run after the other: two at once race
/// on the package cache.
pub fn fetch(
    run: &dyn Fn(&[&str]) -> Option<String>,
    since: &str,
    previous_same_date: Option<&UsageData>,
) -> Merged {
    let unified = run(&["daily", "--json", "--since", since, "--by-agent"])
        .map(|raw| parse_unified_response(&raw));
    let instances = run(&["claude", "daily", "--json", "--since", since, "--instances"])
        .map(|raw| parse_response(&raw));
    merge_usage_results(unified.as_ref(), instances.as_ref(), previous_same_date)
}

/// What is known about usage, kept between runs of the app.
pub struct Service {
    state_file: PathBuf,
    cached: Option<CachedResult>,
    last_fetch_failed: bool,
}

impl Service {
    /// Start from what the state file holds, if anything.
    pub fn load(state_file: &Path) -> Self {
        let cached = std::fs::read(state_file)
            .ok()
            .and_then(|raw| serde_json::from_slice::<Value>(&raw).ok())
            .and_then(|state| normalize_persisted_cache(state.get("cachedResult")?));
        Self { state_file: state_file.to_owned(), cached, last_fetch_failed: false }
    }

    /// Whether usage since `since` should be fetched now.
    pub fn is_due(&self, since: &str, now_ms: u64) -> bool {
        !self.cached.as_ref().is_some_and(|cached| {
            cached.since_date == since
                && cached.fetched_at > 0
                && now_ms.saturating_sub(cached.fetched_at) < CACHE_TTL_MS
        })
    }

    /// What was last fetched for this date, to fill in for a failed run.
    pub fn previous(&self, since: &str) -> Option<UsageData> {
        self.cached
            .as_ref()
            .filter(|cached| cached.since_date == since)
            .map(|cached| cached.data.clone())
    }

    /// Take a fetch's result. One with no totals at all is a failure, and
    /// does not replace good numbers.
    pub fn store(&mut self, since: &str, merged: Merged, now_ms: u64) {
        if merged.data.daily_totals.is_none() {
            self.last_fetch_failed = true;
            return;
        }
        self.cached = Some(CachedResult {
            data: merged.data,
            fetched_at: now_ms,
            since_date: since.to_owned(),
        });
        self.last_fetch_failed = merged.partial_failure;
        let state = serde_json::json!({ "cachedResult": self.cached });
        if let Ok(text) = serde_json::to_string_pretty(&state) {
            let _ = write_atomic(&self.state_file, text.as_bytes());
        }
    }

    /// What to show for usage since `since`. Never waits for a fetch.
    pub fn current(&self, since: &str) -> UsageResponse {
        match &self.cached {
            Some(cached) => UsageResponse {
                data: cached.data.clone(),
                is_stale: cached.since_date != since
                    || cached.fetched_at == 0
                    || self.last_fetch_failed,
            },
            None => UsageResponse { data: UsageData::default(), is_stale: self.last_fetch_failed },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn tokens(cost: f64) -> UsageTokens {
        UsageTokens {
            input_tokens: 100.,
            output_tokens: 50.,
            cache_creation_tokens: 25.,
            cache_read_tokens: 200.,
            total_tokens: 375.,
            total_cost: cost,
        }
    }

    fn data(cost: f64, project: &str) -> UsageData {
        UsageData {
            daily_totals: Some(tokens(cost)),
            agent_breakdowns: BTreeMap::from([("claude".to_owned(), tokens(cost))]),
            project_breakdowns: BTreeMap::from([(project.to_owned(), tokens(cost))]),
        }
    }

    #[test]
    fn projects_are_summed_over_their_days() {
        let raw = json!({ "projects": {
            "-a": [
                { "inputTokens": 100, "outputTokens": 50, "cacheCreationTokens": 25, "cacheReadTokens": 10, "totalTokens": 185, "totalCost": 0.5 },
                { "inputTokens": 1, "outputTokens": 2, "cacheReadTokens": 3, "totalCost": 0.25 },
                "not a record",
                { "inputTokens": "x" }
            ],
            "-b": [{ "inputTokens": 10, "outputTokens": 10, "cacheReadTokens": 0, "totalCost": 1.0 }],
            "-c": "not a list",
            "-d": []
        }, "totals": { "inputTokens": 9, "outputTokens": 9, "cacheReadTokens": 9, "totalCost": 9.0 } })
        .to_string();
        let parsed = parse_response(&raw);
        let a = parsed.project_breakdowns["-a"];
        // A record without the newer fields: no cache creation, and a
        // total worked out from the rest.
        assert_eq!((a.input_tokens, a.total_tokens, a.total_cost), (101., 191., 0.75));
        assert_eq!(parsed.project_breakdowns.len(), 2);
        // The day's total is the projects' sum, not the report's own.
        assert_eq!(parsed.daily_totals.unwrap().total_cost, 1.75);
        assert_eq!(parsed.agent_breakdowns["claude"].total_cost, 1.75);
    }

    #[test]
    fn totals_stand_in_when_there_are_no_projects() {
        let raw = json!({ "projects": {}, "totals": { "inputTokens": 1, "outputTokens": 2, "cacheReadTokens": 3, "totalCost": 0.1 } }).to_string();
        let parsed = parse_response(&raw);
        assert_eq!(parsed.daily_totals.unwrap().total_tokens, 6.);
        assert!(parsed.project_breakdowns.is_empty());
        assert_eq!(parse_response("not json"), UsageData::default());
        assert_eq!(parse_response(""), UsageData::default());
    }

    #[test]
    fn agents_are_summed_over_days() {
        let record = |agent: Value, cost: f64| json!({ "agent": agent, "inputTokens": 10, "outputTokens": 5, "cacheReadTokens": 0, "totalCost": cost });
        let raw = json!({ "daily": [
            { "agents": [record(json!("claude"), 1.0), record(json!("codex"), 0.5), record(json!("  "), 9.0), record(json!(7), 9.0)] },
            { "agents": [record(json!("claude"), 2.0), record(json!("__proto__"), 0.25)] },
            null
        ] })
        .to_string();
        let parsed = parse_unified_response(&raw);
        assert_eq!(parsed.agent_breakdowns["claude"].total_cost, 3.0);
        assert_eq!(parsed.agent_breakdowns["codex"].input_tokens, 10.);
        assert_eq!(parsed.agent_breakdowns["__proto__"].total_cost, 0.25);
        assert_eq!(parsed.agent_breakdowns.len(), 3);
        // Without totals in the report, the agents' sum.
        assert_eq!(parsed.daily_totals.unwrap().total_cost, 3.75);
    }

    #[test]
    fn the_reports_totals_win_and_days_are_the_last_resort() {
        let day = json!({ "inputTokens": 1, "outputTokens": 1, "cacheReadTokens": 1, "totalCost": 0.5,
            "agents": [{ "agent": "claude", "inputTokens": 1, "outputTokens": 1, "cacheReadTokens": 1, "totalCost": 0.5 }] });
        let with_totals = json!({ "daily": [day], "totals": { "inputTokens": 7, "outputTokens": 7, "cacheReadTokens": 7, "totalCost": 7.0 } });
        assert_eq!(
            parse_unified_response(&with_totals.to_string()).daily_totals.unwrap().total_cost,
            7.0
        );
        let days_only = json!({ "daily": [
            { "inputTokens": 1, "outputTokens": 1, "cacheReadTokens": 1, "totalCost": 0.5 },
            { "inputTokens": 1, "outputTokens": 1, "cacheReadTokens": 1, "totalCost": 0.25 }
        ] });
        let parsed = parse_unified_response(&days_only.to_string());
        assert_eq!(parsed.daily_totals.unwrap().total_cost, 0.75);
        assert!(parsed.agent_breakdowns.is_empty());
        assert_eq!(parse_unified_response("{").daily_totals, None);
    }

    #[test]
    fn a_failed_run_keeps_its_half_from_before() {
        let (unified, instances, previous) = (data(5., "-u"), data(2., "-i"), data(9., "-p"));
        let both = merge_usage_results(Some(&unified), Some(&instances), Some(&previous));
        assert!(!both.partial_failure);
        assert_eq!(both.data.daily_totals.unwrap().total_cost, 5.);
        assert!(both.data.project_breakdowns.contains_key("-i"));

        let no_instances = merge_usage_results(Some(&unified), None, Some(&previous));
        assert!(no_instances.partial_failure);
        assert!(no_instances.data.project_breakdowns.contains_key("-p"));

        let no_unified = merge_usage_results(None, Some(&instances), Some(&previous));
        assert!(no_unified.partial_failure);
        assert_eq!(no_unified.data.daily_totals.unwrap().total_cost, 9.);
        assert!(no_unified.data.project_breakdowns.contains_key("-i"));

        // With nothing from before, Claude's own totals are better than none.
        let first_time = merge_usage_results(None, Some(&instances), None);
        assert_eq!(first_time.data.daily_totals.unwrap().total_cost, 2.);

        // A run that parsed to nothing counts as failed.
        let neither = merge_usage_results(Some(&UsageData::default()), None, Some(&previous));
        assert_eq!(neither, Merged { data: UsageData::default(), partial_failure: true });
    }

    #[test]
    fn an_old_cache_is_kept_but_must_be_refreshed() {
        let full = json!({ "inputTokens": 1, "outputTokens": 2, "cacheCreationTokens": 3, "cacheReadTokens": 4, "totalTokens": 10, "totalCost": 0.5 });
        let current = json!({ "data": { "dailyTotals": full, "agentBreakdowns": { "claude": full }, "projectBreakdowns": { "-a": full } }, "fetchedAt": 1234, "sinceDate": "20260101" });
        let restored = normalize_persisted_cache(&current).unwrap();
        assert_eq!((restored.fetched_at, restored.since_date.as_str()), (1234, "20260101"));
        assert_eq!(restored.data.project_breakdowns["-a"].total_tokens, 10.);

        let legacy = json!({ "data": { "dailyTotals": { "inputTokens": 1, "outputTokens": 2, "cacheReadTokens": 4, "totalCost": 0.5 } }, "fetchedAt": 1234, "sinceDate": "20260101" });
        let restored = normalize_persisted_cache(&legacy).unwrap();
        assert_eq!(restored.fetched_at, 0);
        assert_eq!(restored.data.daily_totals.unwrap().total_tokens, 7.);

        let null_agents =
            json!({ "data": { "dailyTotals": full, "agentBreakdowns": null }, "fetchedAt": 1234 });
        assert_eq!(normalize_persisted_cache(&null_agents).unwrap().fetched_at, 0);
        let no_time = json!({ "data": { "dailyTotals": full, "agentBreakdowns": {} } });
        assert_eq!(normalize_persisted_cache(&no_time).unwrap().fetched_at, 0);
        assert_eq!(normalize_persisted_cache(&json!({ "data": {} })), None);
        assert_eq!(normalize_persisted_cache(&json!(null)), None);
    }

    #[test]
    fn numbers_are_shown_compactly() {
        assert_eq!(format_tokens(0.), "0");
        assert_eq!(format_tokens(288.), "288");
        assert_eq!(format_tokens(1_000.), "1.0K");
        assert_eq!(format_tokens(4_400.), "4.4K");
        assert_eq!(format_tokens(999_949.), "999.9K");
        assert_eq!(format_tokens(999_950.), "1.0M");
        assert_eq!(format_tokens(12_700_000.), "12.7M");
        assert_eq!(format_tokens_exact(0.), "0");
        assert_eq!(format_tokens_exact(999.), "999");
        assert_eq!(format_tokens_exact(1_000.), "1,000");
        assert_eq!(format_tokens_exact(163_409_497.4), "163,409,497");
        assert_eq!(format_cost(0.), "$0.00");
        assert_eq!(format_cost(0.004), "<$0.01");
        assert_eq!(format_cost(12.345), "$12.35");
        assert_eq!(project_slug("/Users/me/code"), "-Users-me-code");
        assert_eq!(project_slug("plain"), "plain");
        assert_eq!(format_agent_name("claude"), "Claude");
        assert_eq!(format_agent_name(" OpenCode "), "OpenCode");
        assert_eq!(format_agent_name(""), "Unknown");
        assert_eq!(tokens(1.).cache_hit_rate().map(|rate| rate.round()), Some(62.));
        assert_eq!(UsageTokens::default().cache_hit_rate(), None);
        assert!(today_string().is_some_and(|date| date.starts_with("20")));
    }

    #[test]
    fn agents_are_listed_dearest_first() {
        let mut agents = BTreeMap::from([
            ("codex".to_owned(), tokens(1.)),
            ("claude".to_owned(), tokens(3.)),
            ("amp".to_owned(), tokens(1.)),
        ]);
        agents.get_mut("codex").unwrap().total_tokens = 999.;
        let names: Vec<String> =
            sort_agent_breakdowns(&agents).into_iter().map(|row| row.0).collect();
        assert_eq!(names, ["Claude", "Codex", "Amp"]);
    }

    #[test]
    fn the_service_fetches_when_due_and_keeps_what_it_fetched() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ccusage-state.json");
        let mut service = Service::load(&file);
        assert!(service.is_due("20260101", 1_000));
        assert_eq!(service.current("20260101"), UsageResponse::default());

        let run = |arguments: &[&str]| {
            let totals = json!({ "inputTokens": 1, "outputTokens": 2, "cacheReadTokens": 3, "totalCost": 0.5 });
            Some(if arguments.first() == Some(&"claude") {
                json!({ "projects": { "-a": [totals] } }).to_string()
            } else {
                json!({ "daily": [], "totals": totals }).to_string()
            })
        };
        let merged = fetch(&run, "20260101", None);
        service.store("20260101", merged, 1_000);
        assert!(!service.is_due("20260101", 1_000 + CACHE_TTL_MS - 1));
        assert!(service.is_due("20260101", 1_000 + CACHE_TTL_MS));
        assert!(service.is_due("20260102", 1_001));
        assert!(!service.current("20260101").is_stale);
        // Yesterday's numbers are shown, as stale, until today's arrive.
        assert!(service.current("20260102").is_stale);

        // A fetch that got nothing leaves the numbers, now stale.
        service.store("20260101", fetch(&|_| None, "20260101", None), 2_000);
        let shown = service.current("20260101");
        assert!(shown.is_stale);
        assert_eq!(shown.data.daily_totals.unwrap().total_cost, 0.5);

        let written = std::fs::read_to_string(&file).unwrap();
        assert!(written.contains("\"inputTokens\": 1,") && written.contains("\"totalCost\": 0.5"));
        // And the next run of the app starts from the file.
        let again = Service::load(&file);
        assert_eq!(again.previous("20260101").unwrap().project_breakdowns["-a"].total_cost, 0.5);
        assert_eq!(again.previous("20260102"), None);
    }
}

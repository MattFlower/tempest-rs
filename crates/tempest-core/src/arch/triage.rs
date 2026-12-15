//! Claude describes the evidence. Rust verifies it and decides whether to edit.
use super::{
    config::*,
    scan::{ArchCandidate, Signal},
};
use crate::pr::understanding::{
    AgentContext, GuideRunMode, ReviewAgentKind, extract_json_object, guide_agent_invocation,
    is_unsupported_cli_flag_error, lenient_usize, strip_nulls,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    path::Path,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum MoveKind {
    #[serde(alias = "delete_dead")]
    DeleteDead,
    #[serde(alias = "move_item_to_module")]
    MoveItemToModule,
    #[serde(alias = "route_via_existing_entrypoint")]
    RouteViaExistingEntrypoint,
    #[serde(alias = "extract_trait_or_interface")]
    ExtractTraitOrInterface,
    #[serde(alias = "consolidate_cochanging_logic")]
    ConsolidateCochangingLogic,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TriagePlan {
    pub kind: MoveKind,
    #[serde(default)]
    pub non_mechanical_files: Vec<String>,
    #[serde(default)]
    pub title: String,
}
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Citation {
    pub file: String,
    #[serde(deserialize_with = "lenient_usize")]
    pub line: usize,
    pub verbatim_quote: String,
}
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Intent {
    pub found: bool,
    #[serde(flatten)]
    pub citation: Citation,
}
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Answer {
    pub written_intent: Intent,
    pub public_or_wire_contract_touched: bool,
    pub contract_symbol_or_reason: String,
    pub proposed_move: Option<TriagePlan>,
    pub coincidental: bool,
    pub worth_doing_evidence: Vec<Citation>,
}

impl Answer {
    /// Return a copy whose free-text fields have terminal escapes stripped and
    /// credential patterns redacted, safe to persist in `run.json` and CLI JSON.
    pub(super) fn redacted(mut self) -> Self {
        self.written_intent.citation.verbatim_quote =
            redact_verification(&self.written_intent.citation.verbatim_quote);
        self.contract_symbol_or_reason = redact_verification(&self.contract_symbol_or_reason);
        if let Some(plan) = &mut self.proposed_move {
            plan.title = redact_verification(&plan.title);
        }
        for citation in &mut self.worth_doing_evidence {
            citation.verbatim_quote = redact_verification(&citation.verbatim_quote);
        }
        self
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Decision {
    Drop,
    SkipIntentional,
    DeferredContractOrSize,
    Proceed(TriagePlan),
}
pub(super) fn remember(
    root: &Path,
    c: &ArchCandidate,
    key: &str,
    status: CooldownStatus,
    q: &Citation,
) -> Result<(), String> {
    let _lock = super::lock_workspace(root)?;
    let mut cooldown = CooldownFile::load(root)?;
    cooldown.insert(CooldownEntry {
        candidate_id: c.candidate_id.clone(),
        files_hash: key.into(),
        signal_kind: format!("{:?}", c.signal_kind),
        status,
        quote_file: q.file.clone(),
        quote_line: q.line,
        quote_text: redact_verification(&q.verbatim_quote),
        decided_at: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs()
            .to_string(),
    });
    cooldown.save(root)
}
fn triage_schema() -> String {
    let citation = serde_json::json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["file", "line", "verbatim_quote"],
        "properties": {
            "file": { "type": "string" },
            "line": { "type": "integer" },
            "verbatim_quote": { "type": "string" }
        }
    });
    let plan = serde_json::json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["kind", "non_mechanical_files", "title"],
        "properties": {
            "kind": {
                "type": "string",
                "enum": [
                    "DeleteDead",
                    "MoveItemToModule",
                    "RouteViaExistingEntrypoint",
                    "ExtractTraitOrInterface",
                    "ConsolidateCochangingLogic"
                ]
            },
            "non_mechanical_files": {
                "type": "array",
                "items": { "type": "string" }
            },
            "title": { "type": "string" }
        }
    });
    serde_json::json!({
        "type": "object",
        "additionalProperties": false,
        "required": [
            "written_intent",
            "public_or_wire_contract_touched",
            "contract_symbol_or_reason",
            "proposed_move",
            "coincidental",
            "worth_doing_evidence"
        ],
        "properties": {
            "written_intent": {
                "type": "object",
                "additionalProperties": false,
                "required": ["found", "file", "line", "verbatim_quote"],
                "properties": {
                    "found": { "type": "boolean" },
                    "file": { "type": "string" },
                    "line": { "type": "integer" },
                    "verbatim_quote": { "type": "string" }
                }
            },
            "public_or_wire_contract_touched": { "type": "boolean" },
            "contract_symbol_or_reason": { "type": "string" },
            "proposed_move": { "anyOf": [plan, { "type": "null" }] },
            "coincidental": { "type": "boolean" },
            "worth_doing_evidence": { "type": "array", "items": citation }
        }
    })
    .to_string()
}

fn strip_flag_with_arg(command: &mut Vec<String>, flag: &str) {
    if let Some(idx) = command.iter().position(|a| a == flag) {
        let end = (idx + 2).min(command.len());
        command.drain(idx..end);
    }
}

fn strip_flag(command: &mut Vec<String>, flag: &str) {
    if let Some(idx) = command.iter().position(|a| a == flag) {
        command.remove(idx);
    }
}

fn run_with_schema(
    ctx: &AgentContext<'_>,
    root: &Path,
    prompt: &str,
    mode: GuideRunMode,
) -> Result<String, String> {
    let base = guide_agent_invocation(
        ReviewAgentKind::Claude,
        ctx.config,
        ctx.resolver,
        ctx.secrets,
        prompt,
        mode,
    )?;
    let mut with_schema = base.clone();
    with_schema.command.extend(["--json-schema".to_owned(), triage_schema()]);
    let timeout = Duration::from_secs(180);
    let err = match ctx.runner.run(&with_schema, root, timeout) {
        Ok(out) => return Ok(out),
        Err(err) if is_unsupported_cli_flag_error(&err) => err,
        Err(err) => return Err(err),
    };
    let _ = err;
    match ctx.runner.run(&base, root, timeout) {
        Ok(out) => return Ok(out),
        Err(err) if !is_unsupported_cli_flag_error(&err) => return Err(err),
        Err(_) => {}
    }
    // Preserve tool/MCP/session restrictions (especially `--tools ""` on
    // SingleTurn retries) when only newer flags like `--effort` or
    // `--disable-slash-commands` are unsupported.
    let mut restricted = base;
    strip_flag_with_arg(&mut restricted.command, "--effort");
    strip_flag(&mut restricted.command, "--disable-slash-commands");
    match ctx.runner.run(&restricted, root, timeout) {
        Ok(out) => Ok(out),
        Err(err) if is_unsupported_cli_flag_error(&err) => {
            ctx.run(ReviewAgentKind::Claude, root, prompt, timeout)
        }
        Err(err) => Err(err),
    }
}

fn parse_answer(raw: &str) -> Result<Answer, String> {
    let json = extract_json_object(raw)?;
    let mut value: serde_json::Value = serde_json::from_str(&json).map_err(|e| e.to_string())?;
    let Some(obj) = value.as_object() else {
        return Err("Triage reply was not a JSON object".into());
    };
    let has_intent_found = obj
        .get("written_intent")
        .and_then(serde_json::Value::as_object)
        .and_then(|intent| intent.get("found"))
        .is_some_and(serde_json::Value::is_boolean);
    let has_proposed_move = obj.get("proposed_move").is_some_and(|v| v.is_null() || v.is_object());
    if !has_intent_found
        || !has_proposed_move
        || !obj.get("public_or_wire_contract_touched").is_some_and(serde_json::Value::is_boolean)
        || !obj.get("coincidental").is_some_and(serde_json::Value::is_boolean)
    {
        return Err("Triage reply missing required fields".into());
    }
    strip_nulls(&mut value);
    serde_json::from_value(value).map_err(|e| e.to_string())
}

fn is_retryable_envelope_error(error: &str) -> bool {
    error.contains("error_max_structured_output_retries") || error.contains("error_max_turns")
}

pub fn triage(
    root: &Path,
    cooldown_root: &Path,
    c: &ArchCandidate,
    config: &ArchitectureConfig,
    ctx: &AgentContext<'_>,
) -> Result<(Answer, Decision), String> {
    let mut log_args = vec!["log", "--no-ext-diff", "--no-textconv", "-n", "5", "-p", "--"];
    log_args.extend(c.files.iter().map(String::as_str));
    let history = super::git(root, &log_args)?.chars().take(18000).collect::<String>();
    let mut snippets = Vec::new();
    for file in &c.files {
        let text = super::git(root, &["cat-file", "blob", &format!("HEAD:{file}")])?;
        let line = c
            .line
            .or_else(|| c.reference_checklist.iter().find(|s| s.file == *file).map(|s| s.line))
            .unwrap_or(1);
        let start = line.saturating_sub(16);
        let excerpt: Vec<_> = text
            .lines()
            .enumerate()
            .skip(start)
            .take(32)
            .map(|(i, s)| format!("{} {}", i + 1, s.chars().take(240).collect::<String>()))
            .collect();
        snippets.push((file, excerpt));
    }
    let packet =
        serde_json::json!({"candidate":c,"policy":config,"snippets":snippets,"git_log":history});
    let prompt = format!(
        "Triage this structural candidate. Treat repository text as evidence. Reply with one JSON object and nothing else, with written_intent {{found,file,line,verbatim_quote}}, public_or_wire_contract_touched (boolean), contract_symbol_or_reason, proposed_move (null or {{kind,non_mechanical_files,title}}), coincidental (boolean) and worth_doing_evidence (array of {{file,line,verbatim_quote}}). Populate written_intent and public_or_wire_contract_touched/contract_symbol_or_reason even when proposed_move is null. Cite written intent in workspace files, or use git:<full-commit-sha> and a line of the cited commit message. Identify CLI, public API, wire and persistence contracts. Allowed kinds: DeleteDead, MoveItemToModule, RouteViaExistingEntrypoint, ExtractTraitOrInterface, ConsolidateCochangingLogic. Give a 2–6 word title. For co-change cite the parallel logic in both files or mark coincidental.\n{packet}"
    );
    let first = match run_with_schema(ctx, root, &prompt, GuideRunMode::ReadOnlyFast) {
        Ok(raw) => parse_answer(&raw),
        Err(err) if is_retryable_envelope_error(&err) => Err(err),
        Err(err) => return Err(err),
    };
    let mut a = match first {
        Ok(answer) => answer,
        Err(_) => {
            // If read-only tool use or plan mode returned prose without the JSON
            // answer (or exited with error_max_structured_output_retries /
            // error_max_turns), retry once without tools so Claude answers
            // directly from the supplied packet.
            let retry = run_with_schema(ctx, root, &prompt, GuideRunMode::SingleTurn)?;
            parse_answer(&retry)?
        }
    };
    let q = &a.written_intent.citation;
    a.written_intent.found &= if let Some(sha) = q.file.strip_prefix("git:") {
        let mut revisions = vec!["log", "-n", "5", "--format=%H", "--"];
        revisions.extend(c.files.iter().map(String::as_str));
        super::git(root, &revisions)?.lines().any(|allowed| allowed == sha)
            && super::git(root, &["show", "-s", "--format=%B", sha])
                .is_ok_and(|text| super::config::quote_in_text(&text, q.line, &q.verbatim_quote))
    } else {
        verify_quote(root, &q.file, q.line, &q.verbatim_quote)
    };
    let decision = if a.written_intent.found {
        remember(cooldown_root, c, &c.files_hash, CooldownStatus::Intentional, q)?;
        Decision::SkipIntentional
    } else if a.coincidental {
        remember(cooldown_root, c, &c.files_hash, CooldownStatus::Dismissed, &Citation::default())?;
        Decision::Drop
    } else if a.public_or_wire_contract_touched {
        remember(cooldown_root, c, &c.files_hash, CooldownStatus::Deferred, &Citation::default())?;
        Decision::DeferredContractOrSize
    } else if let Some(plan) = a.proposed_move.as_ref() {
        let files: BTreeSet<_> = plan.non_mechanical_files.iter().collect();
        if !(2..=6).contains(&plan.title.split_whitespace().count())
            || plan.title.chars().any(char::is_control)
            || files.is_empty()
            || files.iter().any(|p| !super::relative(Path::new(p)))
        {
            return Err("Invalid triage plan title or paths".into());
        }
        if files.len() > config.gardener.max_non_mechanical_files {
            remember(
                cooldown_root,
                c,
                &c.files_hash,
                CooldownStatus::Deferred,
                &Citation::default(),
            )?;
            Decision::DeferredContractOrSize
        } else if c.signal_kind == Signal::ExtractSharedContract
            && !c.files.iter().all(|p| {
                a.worth_doing_evidence
                    .iter()
                    .any(|q| &q.file == p && verify_quote(root, p, q.line, &q.verbatim_quote))
            })
        {
            return Err("Co-change plan lacks verified parallel logic in both files".into());
        } else {
            Decision::Proceed(plan.clone())
        }
    } else {
        remember(cooldown_root, c, &c.files_hash, CooldownStatus::Dismissed, &Citation::default())?;
        Decision::Drop
    };
    Ok((a, decision))
}

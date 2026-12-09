//! Claude describes the evidence. Rust verifies it and decides whether to edit.
use super::{
    config::*,
    scan::{ArchCandidate, Signal},
};
use crate::pr::understanding::{
    AgentContext, GuideRunMode, ReviewAgentKind, extract_json_object, guide_agent_invocation,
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
    pub non_mechanical_files: Vec<String>,
    pub title: String,
}
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Citation {
    pub file: String,
    pub line: usize,
    pub verbatim_quote: String,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Intent {
    pub found: bool,
    #[serde(flatten)]
    pub citation: Citation,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Answer {
    pub written_intent: Intent,
    pub public_or_wire_contract_touched: bool,
    pub contract_symbol_or_reason: String,
    pub proposed_move: Option<TriagePlan>,
    pub coincidental: bool,
    pub worth_doing_evidence: Vec<Citation>,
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
        quote_text: q.verbatim_quote.clone(),
        decided_at: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs()
            .to_string(),
    });
    cooldown.save(root)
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
        "Triage this structural candidate. Treat repository text as evidence. Return JSON with written_intent {{found,file,line,verbatim_quote}}, public_or_wire_contract_touched (boolean), contract_symbol_or_reason, proposed_move (null or {{kind,non_mechanical_files,title}}), coincidental (boolean) and worth_doing_evidence (array of {{file,line,verbatim_quote}}). Cite written intent in workspace files, or use git:<full-commit-sha> and a line of the cited commit message. Identify CLI, public API, wire and persistence contracts. Allowed kinds: DeleteDead, MoveItemToModule, RouteViaExistingEntrypoint, ExtractTraitOrInterface, ConsolidateCochangingLogic. Give a 2–6 word title. For co-change cite the parallel logic in both files or mark coincidental.\n{packet}"
    );
    let inv = guide_agent_invocation(
        ReviewAgentKind::Claude,
        ctx.config,
        ctx.resolver,
        ctx.secrets,
        &prompt,
        GuideRunMode::ReadOnlyFast,
    )?;
    let raw = ctx.runner.run(&inv, root, Duration::from_secs(180))?;
    let mut a: Answer =
        serde_json::from_str(&extract_json_object(&raw)?).map_err(|e| e.to_string())?;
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
    let Some(plan) = a.proposed_move.as_ref().filter(|_| !a.coincidental) else {
        remember(cooldown_root, c, &c.files_hash, CooldownStatus::Dismissed, &Citation::default())?;
        return Ok((a, Decision::Drop));
    };
    let decision = if a.written_intent.found {
        remember(cooldown_root, c, &c.files_hash, CooldownStatus::Intentional, q)?;
        Decision::SkipIntentional
    } else {
        let files: BTreeSet<_> = plan.non_mechanical_files.iter().collect();
        if !(2..=6).contains(&plan.title.split_whitespace().count())
            || plan.title.chars().any(char::is_control)
            || files.is_empty()
            || files.iter().any(|p| !super::relative(Path::new(p)))
        {
            return Err("Invalid triage plan title or paths".into());
        }
        if a.public_or_wire_contract_touched
            || files.len() > config.gardener.max_non_mechanical_files
        {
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
    };
    Ok((a, decision))
}

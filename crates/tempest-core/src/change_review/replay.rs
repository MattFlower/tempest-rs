//! One stage of a review run again (the check, the reading question or the
//! harm question), on findings a review already has, to
//! compare agents, models and effort on the same input
//! (`AI_DOCS/change-review.md`, "Measuring one stage"). Nothing here runs in
//! a review.

use std::collections::HashMap;
use std::time::Instant;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::decide::{self, Sources};
use super::scope::ChangeScope;
use super::settings::{self, RunSettings};
use super::{
    CHECK_BATCH, CHECK_TIMEOUT, Check, Finding, Harm, Reading, Tier, parse_checks, parse_harms,
    parse_readings, prompt,
};
use crate::pr::understanding::{AgentContext, ReviewAgentKind, agent_invocation};

/// What one agent run cost, as far as the agent says. Claude's envelope
/// gives tokens and a price; Codex and Antigravity print neither.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Cost {
    pub usd: Option<f64>,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    /// The models the agent says it used, by name.
    pub models: Vec<String>,
}

impl Cost {
    /// Read from what Claude printed with `--output-format json`.
    pub fn of_claude(printed: &str) -> Self {
        let Ok(envelope) = serde_json::from_str::<Value>(printed.trim()) else {
            return Self::default();
        };
        let usage = &envelope["usage"];
        let count = |key: &str| usage[key].as_u64().unwrap_or(0);
        Self {
            usd: envelope["total_cost_usd"].as_f64(),
            input_tokens: count("input_tokens"),
            output_tokens: count("output_tokens"),
            cache_read_tokens: count("cache_read_input_tokens"),
            cache_write_tokens: count("cache_creation_input_tokens"),
            models: envelope["modelUsage"]
                .as_object()
                .map(|models| models.keys().cloned().collect())
                .unwrap_or_default(),
        }
    }
}

/// One batch of the check, run once.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct BatchRun {
    /// The ids of the findings it was asked about.
    pub asked: Vec<String>,
    pub printed: String,
    pub error: Option<String>,
    pub ms: u64,
    pub cost: Cost,
}

/// Run `prompts`, each asking about the findings whose ids go with it, at
/// once, as a review runs a stage's batches, with `agent` told to use
/// `settings`.
fn batches(
    context: &AgentContext<'_>,
    worktree: &std::path::Path,
    agent: ReviewAgentKind,
    settings: &RunSettings,
    prompts: Vec<(Vec<String>, String)>,
) -> Vec<BatchRun> {
    std::thread::scope(|threads| {
        let running: Vec<_> = prompts
            .into_iter()
            .map(|(asked, prompt)| {
                threads.spawn(move || {
                    let started = Instant::now();
                    let printed = agent_invocation(
                        agent,
                        context.config,
                        context.resolver,
                        context.secrets,
                        &prompt,
                    )
                    .map(|invocation| settings::apply(invocation, settings))
                    .and_then(|invocation| {
                        context.runner.run(&invocation, worktree, CHECK_TIMEOUT)
                    });
                    let ms = started.elapsed().as_millis() as u64;
                    match printed {
                        Ok(printed) => BatchRun {
                            asked,
                            cost: if agent == ReviewAgentKind::Claude {
                                Cost::of_claude(&printed)
                            } else {
                                Cost::default()
                            },
                            printed,
                            error: None,
                            ms,
                        },
                        Err(error) => {
                            BatchRun { asked, error: Some(error), ms, ..Default::default() }
                        }
                    }
                })
            })
            .collect();
        running
            .into_iter()
            .map(|thread| {
                thread.join().unwrap_or_else(|_| BatchRun {
                    error: Some("The run panicked.".to_owned()),
                    ..Default::default()
                })
            })
            .collect()
    })
}

fn ids(batch: &[&Finding]) -> Vec<String> {
    batch.iter().map(|finding| finding.id.clone()).collect()
}

/// Run the check, as a review does, on `findings` in batches, with `agent`
/// told to use `settings`. Returns each batch's run.
pub fn check(
    context: &AgentContext<'_>,
    scope: &ChangeScope,
    request: Option<&str>,
    findings: &[&Finding],
    agent: ReviewAgentKind,
    settings: &RunSettings,
) -> Vec<BatchRun> {
    let prompts = findings
        .chunks(CHECK_BATCH)
        .map(|batch| (ids(batch), prompt::check_prompt(scope, None, request, batch)))
        .collect();
    batches(context, &scope.worktree, agent, settings, prompts)
}

/// Ask, as a review does, whether each of `findings` (bound for Fix) is a
/// defect only under one reading of the request.
pub fn reading(
    context: &AgentContext<'_>,
    scope: &ChangeScope,
    request: Option<&str>,
    findings: &[&Finding],
    agent: ReviewAgentKind,
    settings: &RunSettings,
) -> Vec<BatchRun> {
    let prompts = findings
        .chunks(CHECK_BATCH)
        .map(|batch| (ids(batch), prompt::reading_prompt(scope, request, batch)))
        .collect();
    batches(context, &scope.worktree, agent, settings, prompts)
}

/// Ask, as a review does, how bad leaving each of `findings` (bound for
/// Ask first or Follow-ups, with the checker's reason) would be.
pub fn harm(
    context: &AgentContext<'_>,
    scope: &ChangeScope,
    findings: &[(&Finding, &str)],
    agent: ReviewAgentKind,
    settings: &RunSettings,
) -> Vec<BatchRun> {
    let prompts = findings
        .chunks(CHECK_BATCH)
        .map(|batch| {
            let asked = batch.iter().map(|(finding, _)| finding.id.clone()).collect();
            (asked, prompt::harm_prompt(scope, batch))
        })
        .collect();
    batches(context, &scope.worktree, agent, settings, prompts)
}

/// The id among `asked` that an answer's key names, as a review matches it.
fn named<'a>(asked: &'a [String], key: &str) -> Option<&'a String> {
    asked.iter().find(|id| id.eq_ignore_ascii_case(key.trim()))
}

/// The reading question's answers in `runs`, by finding id.
pub fn readings(runs: &[BatchRun]) -> HashMap<String, Reading> {
    let mut answers = HashMap::new();
    for run in runs.iter().filter(|run| run.error.is_none()) {
        let Ok(answered) = parse_readings(&run.printed) else { continue };
        for answer in answered {
            if let Some(id) = named(&run.asked, &answer.key) {
                answers.insert(id.clone(), answer.reading);
            }
        }
    }
    answers
}

/// The harm question's answers in `runs`, by finding id.
pub fn harms(runs: &[BatchRun]) -> HashMap<String, Harm> {
    let mut answers = HashMap::new();
    for run in runs.iter().filter(|run| run.error.is_none()) {
        let Ok(answered) = parse_harms(&run.printed) else { continue };
        for answer in answered {
            if let Some(id) = named(&run.asked, &answer.key) {
                answers.insert(id.clone(), answer.harm);
            }
        }
    }
    answers
}

/// A saved check as the check itself left it, before the later questions.
fn before_questions(check: &Check) -> Check {
    Check { reading: Reading::One, harm: Harm::Unrated, harm_why: String::new(), ..check.clone() }
}

/// The findings of a saved report that its check sent to the reading
/// question: those it would have put under Fix.
pub fn to_read(findings: &[Finding]) -> Vec<&Finding> {
    findings
        .iter()
        .filter(|finding| {
            finding
                .check
                .as_ref()
                .is_some_and(|check| decide::would_be_fixed(&before_questions(check)))
        })
        .collect()
}

/// The findings of a saved report that its check sent to the harm
/// question, with the checker's reason.
pub fn to_weigh(findings: &[Finding]) -> Vec<(&Finding, &str)> {
    findings
        .iter()
        .filter_map(|finding| {
            let check = finding.check.as_ref()?;
            decide::would_be_weighed(finding, &before_questions(check))
                .then_some((finding, check.why.as_str()))
        })
        .collect()
}

/// The answers in `runs`, by finding id, read as a review reads them: only
/// an answer about a finding its own batch was asked about counts, and a
/// quotation is looked for where it is said to be.
pub fn answers(
    runs: &[BatchRun],
    scope: &ChangeScope,
    request: Option<&str>,
) -> HashMap<String, Check> {
    let mut sources = Sources::new(scope);
    let mut checks = HashMap::new();
    for run in runs.iter().filter(|run| run.error.is_none()) {
        let Ok(answered) = parse_checks(&run.printed) else { continue };
        for (id, mut check) in answered {
            if !run.asked.contains(&id) {
                continue;
            }
            check.quote_found = check.intent != super::Intent::None
                && sources.has_quote(&check.source, &check.quote, request);
            checks.insert(id, check);
        }
    }
    checks
}

/// Where `finding` would go on `check`'s answers alone, before the later
/// questions: `None` when the answer places nothing.
pub fn placement(finding: &Finding, check: &Check) -> Option<Tier> {
    decide::placement(finding, check)
}

/// What the checker was asked about in a saved report: the findings that
/// have a check, as they were before it.
pub fn checked(findings: &[Finding]) -> Vec<&Finding> {
    findings.iter().filter(|finding| finding.check.is_some()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claudes_envelope_says_what_a_run_cost() {
        let printed = r#"{"type":"result","is_error":false,"result":"{}","total_cost_usd":0.42,
            "usage":{"input_tokens":12,"output_tokens":300,"cache_read_input_tokens":9000,"cache_creation_input_tokens":800},
            "modelUsage":{"claude-sonnet-5-5":{}}}"#;
        let cost = Cost::of_claude(printed);
        assert_eq!(cost.usd, Some(0.42));
        assert_eq!((cost.input_tokens, cost.output_tokens), (12, 300));
        assert_eq!((cost.cache_read_tokens, cost.cache_write_tokens), (9000, 800));
        assert_eq!(cost.models, ["claude-sonnet-5-5"]);
        assert_eq!(Cost::of_claude("not json"), Cost::default());
    }
}

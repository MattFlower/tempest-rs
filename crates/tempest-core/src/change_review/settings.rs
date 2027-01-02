//! How hard each agent thinks during a review, and on which model.
//!
//! Each stage's model and effort are pinned, so that a review does not
//! depend on what the user last chose for their own sessions, and so that
//! measurements stay comparable. Claude's are the cheapest that measured as
//! well as Opus at `xhigh` (2026-12-12, `AI_DOCS/change-review.md`, "Models
//! and effort"): Opus at `high` for the reviewer and the check, and Haiku
//! at `high` for the harm question. The reading question and pairing run on
//! Opus at `high` too (2026-12-14), though the reading question measured
//! slightly better at `xhigh` and pairing was not measured. The models are named
//! by id, because an alias such as `haiku` can be pointed elsewhere in the
//! user's settings. Codex runs `gpt-6.2-astra` at `medium`: in two runs of
//! each (2026-12-12 and 2026-12-15) it showed more of the known defects than
//! `gpt-6.3-astra`, with Fix as clean (`AI_DOCS/change-review.md`). Pinning it
//! keeps a new Codex default from changing reviews unmeasured.
//!
//! For the same reason Codex runs without the user's saved memories, and
//! leaves no session behind ([`CODEX_IMPERSONAL`]).
//!
//! For measuring, `TEMPEST_REVIEW_CLAUDE_MODEL`, `TEMPEST_REVIEW_CLAUDE_EFFORT`,
//! `TEMPEST_REVIEW_CODEX_MODEL` and `TEMPEST_REVIEW_CODEX_EFFORT` override
//! them for every run of that agent in a review;
//! `TEMPEST_REVIEW_CLAUDE_REVIEWER_EFFORT` and
//! `TEMPEST_REVIEW_CODEX_REVIEWER_EFFORT` (and `_REVIEWER_MODEL`) override
//! the effort (and model) of the reviewers and the focused pass alone, so that a reviewer can be measured
//! with the later stages held as they are; and
//! `TEMPEST_REVIEW_ANTIGRAVITY_MODEL` chooses Antigravity's model (whose
//! names carry their effort, such as `gemini-4-carbon-high`).

use std::path::Path;
use std::time::Duration;

use crate::pr::understanding::{AgentContext, AgentInvocation, ReviewAgentKind, agent_invocation};

pub const CODEX_EFFORT: &str = "medium";
pub const CODEX_MODEL: &str = "gpt-6.2-astra";

/// What keeps a review's Codex runs apart from the user's own sessions. With
/// memories on in `~/.codex/config.toml`, a reviewer is told about
/// `~/.codex/memories` and searches it, and a saved review session can become
/// input to later memories. Memories are turned off by config key, because an
/// older Codex may reject a flag it does not know (`--no-read-memories`).
const CODEX_IMPERSONAL: [&str; 3] = ["--ephemeral", "-c", "features.memories=false"];

const OPUS: &str = "claude-opus-5-5";
const HAIKU: &str = "claude-haiku-5-5";

const CLAUDE_EFFORTS: &[&str] = &["low", "medium", "high", "xhigh", "max"];
const CODEX_EFFORTS: &[&str] = &["minimal", "low", "medium", "high", "xhigh"];
const VIBE_EFFORTS: &[&str] = &["off", "low", "medium", "high", "xhigh", "max"];

/// The model and effort runs of one agent use. `None` is the agent's own
/// default.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RunSettings {
    pub model: Option<String>,
    pub effort: Option<String>,
}

/// Which runs of a review.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    /// The reviewers and Codex's focused pass.
    Review,
    /// Saying which findings are the same: the two reviewers', and new ones
    /// against follow-ups already decided.
    Pairing,
    /// Whether each finding holds and what caused it.
    Check,
    /// Whether a finding bound for Fix is a defect only under one reading of
    /// the request.
    Reading,
    /// How bad leaving each finding bound for Ask first or Follow-ups would be.
    Harm,
}

impl Stage {
    /// Claude's model and effort at this stage.
    fn claude(self) -> (&'static str, &'static str) {
        match self {
            Stage::Review | Stage::Check | Stage::Pairing | Stage::Reading => (OPUS, "high"),
            Stage::Harm => (HAIKU, "high"),
        }
    }
}

/// What a review's runs of `agent` use at `stage`.
pub fn for_agent(agent: ReviewAgentKind, stage: Stage) -> RunSettings {
    from(agent, stage, |name| std::env::var(name).ok())
}

fn from(agent: ReviewAgentKind, stage: Stage, var: impl Fn(&str) -> Option<String>) -> RunSettings {
    let (prefix, model, pinned, allowed) = match agent {
        ReviewAgentKind::Claude => {
            let (model, effort) = stage.claude();
            ("CLAUDE", Some(model), effort, CLAUDE_EFFORTS)
        }
        ReviewAgentKind::Codex => ("CODEX", Some(CODEX_MODEL), CODEX_EFFORT, CODEX_EFFORTS),
        // Its models' names carry their effort.
        ReviewAgentKind::Antigravity => ("ANTIGRAVITY", None, "", &[][..]),
        ReviewAgentKind::Vibe => ("VIBE", None, "", VIBE_EFFORTS),
    };
    let given = |what: &str| {
        var(&format!("TEMPEST_REVIEW_{prefix}_{what}"))
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty() && !value.starts_with('-'))
    };
    let reviewer = |what: &str| (stage == Stage::Review).then(|| given(what)).flatten();
    let known = |effort: &String| allowed.contains(&effort.as_str());
    RunSettings {
        model: reviewer("REVIEWER_MODEL")
            .or_else(|| given("MODEL"))
            .or_else(|| model.map(str::to_owned)),
        effort: reviewer("REVIEWER_EFFORT")
            .filter(known)
            .or_else(|| given("EFFORT").filter(known))
            .or_else(|| (!pinned.is_empty()).then(|| pinned.to_owned())),
    }
}

/// `invocation` with the model and effort set on its command line, and Codex
/// kept from the user's memories and session history.
fn apply(mut invocation: AgentInvocation, settings: &RunSettings) -> AgentInvocation {
    let mut extra = Vec::new();
    match invocation.agent {
        ReviewAgentKind::Claude => {
            if let Some(model) = &settings.model {
                extra.extend(["--model".to_owned(), model.clone()]);
            }
            if let Some(effort) = &settings.effort {
                extra.extend(["--effort".to_owned(), effort.clone()]);
            }
        }
        ReviewAgentKind::Codex => {
            extra.extend(CODEX_IMPERSONAL.map(str::to_owned));
            if let Some(model) = &settings.model {
                extra.extend(["-m".to_owned(), model.clone()]);
            }
            if let Some(effort) = &settings.effort {
                extra.extend(["-c".to_owned(), format!("model_reasoning_effort=\"{effort}\"")]);
            }
        }
        ReviewAgentKind::Antigravity => {
            if let Some(model) = &settings.model {
                extra.push(format!("--model={model}"));
            }
        }
        ReviewAgentKind::Vibe => {
            if let Some(model) = &settings.model {
                extra.extend(["--model".to_owned(), model.clone()]);
            }
            if let Some(effort) = &settings.effort {
                extra.extend(["--thinking".to_owned(), effort.clone()]);
            }
        }
    }
    // Claude and Mistral Vibe read their prompts from standard input; Codex's
    // and Antigravity's last argument is the prompt (`-`, or `--print=`), and
    // it stays last.
    let end = invocation.command.len();
    let at = if matches!(invocation.agent, ReviewAgentKind::Claude | ReviewAgentKind::Vibe) {
        end
    } else {
        end.saturating_sub(1)
    };
    invocation.command.splice(at..at, extra);
    invocation
}

/// The read-only invocation of `agent` a review uses at `stage`.
pub fn invocation(
    context: &AgentContext<'_>,
    agent: ReviewAgentKind,
    stage: Stage,
    prompt: &str,
) -> Result<AgentInvocation, String> {
    invocation_with(context, agent, &for_agent(agent, stage), prompt)
}

/// The read-only invocation of `agent` a review uses, told to use `settings`.
/// Every agent run of a review, and of a replayed stage, is made here.
pub fn invocation_with(
    context: &AgentContext<'_>,
    agent: ReviewAgentKind,
    settings: &RunSettings,
    prompt: &str,
) -> Result<AgentInvocation, String> {
    let invocation =
        agent_invocation(agent, context.config, context.resolver, context.secrets, prompt)?;
    Ok(apply(invocation, settings))
}

/// The pinned read-only Codex invocation for the opt-in shadow second opinion
/// (`gpt-6.1-terra` at `medium` effort). Never falls back to another agent or
/// model, and ignores general reviewer/checker overrides.
pub fn second_opinion_invocation(
    context: &AgentContext<'_>,
    prompt: &str,
) -> Result<AgentInvocation, String> {
    let pinned = RunSettings {
        model: Some(super::second_opinion::SECOND_OPINION_MODEL.to_owned()),
        effort: Some(super::second_opinion::SECOND_OPINION_EFFORT.to_owned()),
    };
    invocation_with(context, ReviewAgentKind::Codex, &pinned, prompt)
}

/// Run `agent` on `prompt` as a review does, and return what it printed.
pub fn run(
    context: &AgentContext<'_>,
    agent: ReviewAgentKind,
    stage: Stage,
    cwd: &Path,
    prompt: &str,
    timeout: Duration,
) -> Result<String, String> {
    let inv = invocation(context, agent, stage, prompt)?;
    context.runner.run(&inv, cwd, timeout).map_err(|error| inv.without_keys(&error))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    fn settings(model: &str, effort: &str) -> RunSettings {
        RunSettings { model: Some(model.to_owned()), effort: Some(effort.to_owned()) }
    }

    fn invocation(agent: ReviewAgentKind, command: &[&str]) -> AgentInvocation {
        AgentInvocation {
            given: Vec::new(),
            agent,
            command: command.iter().map(|arg| (*arg).to_owned()).collect(),
            env: BTreeMap::new(),
            stdin: None,
        }
    }

    #[test]
    fn effort_is_pinned_whatever_the_user_last_chose() {
        let none = |_: &str| None;
        let claude = from(ReviewAgentKind::Claude, Stage::Check, none);
        assert_eq!(claude, settings("claude-opus-5-5", "high"));
        assert_eq!(
            from(ReviewAgentKind::Claude, Stage::Review, none),
            settings("claude-opus-5-5", "high")
        );
        assert_eq!(
            from(ReviewAgentKind::Claude, Stage::Reading, none),
            settings("claude-opus-5-5", "high")
        );
        assert_eq!(
            from(ReviewAgentKind::Claude, Stage::Pairing, none),
            settings("claude-opus-5-5", "high")
        );
        assert_eq!(
            from(ReviewAgentKind::Claude, Stage::Harm, none),
            settings("claude-haiku-5-5", "high")
        );
        let codex = from(ReviewAgentKind::Codex, Stage::Check, none);
        assert_eq!(codex, settings("gpt-6.2-astra", "medium"));
        assert_eq!(from(ReviewAgentKind::Codex, Stage::Review, none), codex);
        assert_eq!(from(ReviewAgentKind::Antigravity, Stage::Check, none), RunSettings::default());

        let ran = apply(invocation(ReviewAgentKind::Claude, &["claude", "-p"]), &claude);
        assert_eq!(ran.command, ["claude", "-p", "--model", "claude-opus-5-5", "--effort", "high"]);
        // Codex's prompt stays last.
        let ran = apply(invocation(ReviewAgentKind::Codex, &["codex", "exec", "-"]), &codex);
        assert_eq!(
            ran.command,
            [
                "codex",
                "exec",
                "--ephemeral",
                "-c",
                "features.memories=false",
                "-m",
                "gpt-6.2-astra",
                "-c",
                "model_reasoning_effort=\"medium\"",
                "-"
            ]
        );
    }

    #[test]
    fn a_measurement_may_choose_the_model_and_effort() {
        let vars = |name: &str| match name {
            "TEMPEST_REVIEW_CODEX_MODEL" => Some(" gpt-6.3-astra ".to_owned()),
            "TEMPEST_REVIEW_CODEX_EFFORT" => Some("high".to_owned()),
            "TEMPEST_REVIEW_CLAUDE_EFFORT" => Some("loud".to_owned()),
            "TEMPEST_REVIEW_CLAUDE_MODEL" => Some("--dangerous".to_owned()),
            "TEMPEST_REVIEW_ANTIGRAVITY_MODEL" => Some("gemini-4-carbon-high".to_owned()),
            "TEMPEST_REVIEW_VIBE_MODEL" => Some("devstral-2".to_owned()),
            "TEMPEST_REVIEW_VIBE_EFFORT" => Some("high".to_owned()),
            _ => None,
        };
        let codex = from(ReviewAgentKind::Codex, Stage::Check, vars);
        assert_eq!(codex.model.as_deref(), Some("gpt-6.3-astra"));
        let ran = apply(invocation(ReviewAgentKind::Codex, &["codex", "exec", "-"]), &codex);
        assert_eq!(
            ran.command,
            [
                "codex",
                "exec",
                "--ephemeral",
                "-c",
                "features.memories=false",
                "-m",
                "gpt-6.3-astra",
                "-c",
                "model_reasoning_effort=\"high\"",
                "-"
            ]
        );
        // An effort it does not know, or a model that would read as a flag,
        // is ignored.
        let claude = from(ReviewAgentKind::Claude, Stage::Reading, vars);
        assert_eq!(claude, settings("claude-opus-5-5", "high"));
        let agy = from(ReviewAgentKind::Antigravity, Stage::Check, vars);
        let ran =
            apply(invocation(ReviewAgentKind::Antigravity, &["agy", "--mode", "--print=hi"]), &agy);
        assert_eq!(ran.command, ["agy", "--mode", "--model=gemini-4-carbon-high", "--print=hi"]);

        let vibe = from(ReviewAgentKind::Vibe, Stage::Review, vars);
        let ran =
            apply(invocation(ReviewAgentKind::Vibe, &["vibe", "-p", "--output", "text"]), &vibe);
        assert_eq!(
            ran.command,
            ["vibe", "-p", "--output", "text", "--model", "devstral-2", "--thinking", "high"]
        );
    }

    #[test]
    fn a_reviewer_can_be_measured_with_the_later_stages_held() {
        let vars = |name: &str| match name {
            "TEMPEST_REVIEW_CLAUDE_REVIEWER_EFFORT" => Some("max".to_owned()),
            "TEMPEST_REVIEW_CLAUDE_REVIEWER_MODEL" => Some("claude-fable-5-2".to_owned()),
            "TEMPEST_REVIEW_CLAUDE_MODEL" => Some("claude-opus-5-5".to_owned()),
            _ => None,
        };
        let review = from(ReviewAgentKind::Claude, Stage::Review, vars);
        let later = from(ReviewAgentKind::Claude, Stage::Harm, vars);
        assert_eq!(review, settings("claude-fable-5-2", "max"));
        // The general override names the model; the stage keeps its effort.
        assert_eq!(later, settings("claude-opus-5-5", "high"));
    }
}

//! What there is to start work with (docs/companion-api.md, "What there is
//! to start with"): Tempest's repositories, and the agents installed here
//! with what each takes.

use std::collections::HashMap;
use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use serde_json::{Value, json};
use tempest_control::types::AgentKind;
use tempest_core::agents::{ask_codex, bypass_not_ruled_out};
use tempest_core::config::{AppConfig, PathResolver, Paths};
use tempest_core::types::VcsType;
use tempest_core::worktree::WorktreeManager;

use crate::api::{self, AgentOption, LaunchOptions, ModelOption, Repository};
use crate::checks;

/// How long an agent's models are remembered, and that it did not say.
const KEEP: Duration = Duration::from_secs(60 * 60);
const KEEP_SILENCE: Duration = Duration::from_secs(60);
/// How long an agent is given to say.
const SAYS_WITHIN: Duration = Duration::from_secs(5);
/// More than any phone would show.
const MOST_MODELS: usize = 100;

/// One kind of agent, as its command line is.
struct Known {
    kind: AgentKind,
    program: &'static str,
    /// Where the user says it is, if they do.
    configured: fn(&AppConfig) -> Option<&String>,
    /// What its `--effort` or the like takes.
    efforts: &'static [&'static str],
}

const KNOWN: [Known; 5] = [
    Known {
        kind: AgentKind::Claude,
        program: "claude",
        configured: |config| config.claude_path.as_ref(),
        efforts: &["low", "medium", "high", "xhigh", "max"],
    },
    Known {
        kind: AgentKind::Codex,
        program: "codex",
        configured: |config| config.codex_path.as_ref(),
        efforts: &["minimal", "low", "medium", "high", "xhigh", "max", "ultra"],
    },
    Known {
        kind: AgentKind::Antigravity,
        program: "agy",
        configured: |config| config.antigravity_path.as_ref(),
        efforts: &["none", "low", "medium", "high", "xhigh", "max"],
    },
    Known {
        kind: AgentKind::Vibe,
        program: "vibe",
        configured: |config| config.vibe_path.as_ref(),
        efforts: &["off", "low", "medium", "high", "xhigh", "max"],
    },
    Known {
        kind: AgentKind::Pi,
        program: "pi",
        configured: |config| config.pi_path.as_ref(),
        efforts: &["off", "minimal", "low", "medium", "high", "xhigh", "max"],
    },
];

/// Claude's names for the latest of each of its models.
const CLAUDE_MODELS: [(&str, &str); 4] =
    [("fable", "Fable"), ("opus", "Opus"), ("sonnet", "Sonnet"), ("haiku", "Haiku")];

/// When an agent was asked, and what it said.
type Said = (Instant, Option<Vec<ModelOption>>);

pub struct Options {
    paths: Paths,
    models: Mutex<HashMap<&'static str, Said>>,
}

impl Options {
    pub fn new(paths: Paths) -> Options {
        Options { paths, models: Mutex::default() }
    }

    /// Everything on offer. Asks agents that have not said lately which
    /// models they have, so it may take seconds.
    pub fn all(&self) -> LaunchOptions {
        let resolver = PathResolver::default();
        let manager = self.manager();
        let repositories = manager
            .repos()
            .into_iter()
            .map(|repo| Repository {
                id: repo.id,
                name: repo.name,
                path: repo.path,
                vcs: if repo.vcs_type == VcsType::Jj { "jj" } else { "git" }.to_owned(),
            })
            .collect();
        let config = manager.config();
        let agents = std::thread::scope(|scope| {
            let asked: Vec<_> = KNOWN
                .iter()
                .filter_map(|known| {
                    let configured = (known.configured)(config).map(String::as_str);
                    let program = resolver.resolve(known.program, configured).ok()?;
                    let resolver = &resolver;
                    let refused = bypass_not_ruled_out(known.kind.as_str(), config);
                    Some(scope.spawn(move || {
                        // Not of one that cannot be started.
                        let models = match refused {
                            Some(_) => Vec::new(),
                            None => self.models(known, &program, resolver),
                        };
                        option(known, refused, models)
                    }))
                })
                .collect();
            asked.into_iter().filter_map(|agent| agent.join().ok()).collect()
        });
        LaunchOptions { repositories, agents }
    }

    /// Tempest's repositories and settings, as they are now.
    pub fn manager(&self) -> WorktreeManager {
        WorktreeManager::load(self.paths.clone(), PathResolver::default(), &|_| false)
    }

    /// Whether `kind` is installed.
    pub fn is_installed(&self, kind: AgentKind, config: &AppConfig) -> bool {
        let known = known(kind);
        let configured = (known.configured)(config).map(String::as_str);
        PathResolver::default().resolve(known.program, configured).is_ok()
    }

    /// Whether `kind` takes `effort`: one that all its models do, or that one
    /// it tells of does. It is asked if it has not said lately, as when the
    /// daemon has restarted since the phone saw what is on offer.
    pub fn takes_effort(&self, kind: AgentKind, effort: &str, config: &AppConfig) -> bool {
        let known = known(kind);
        if known.efforts.contains(&effort) {
            return true;
        }
        if kind != AgentKind::Codex || !is_effort(effort) {
            return false;
        }
        let resolver = PathResolver::default();
        let configured = (known.configured)(config).map(String::as_str);
        let Ok(program) = resolver.resolve(known.program, configured) else { return false };
        let models = self.models(known, &program, &resolver);
        models.iter().flat_map(|model| model.efforts.iter().flatten()).any(|takes| takes == effort)
    }

    fn models(&self, known: &Known, program: &Path, resolver: &PathResolver) -> Vec<ModelOption> {
        if known.kind == AgentKind::Claude {
            return CLAUDE_MODELS.iter().map(|(id, name)| model(id, name, None)).collect();
        }
        if let Some((at, said)) = self.models.lock().get(known.program) {
            let keep = if said.is_some() { KEEP } else { KEEP_SILENCE };
            if at.elapsed() < keep {
                return said.clone().unwrap_or_default();
            }
        }
        let said = match known.kind {
            AgentKind::Codex => codex_models(program, resolver),
            AgentKind::Antigravity => antigravity_models(program, resolver),
            // Vibe's are names in the user's own settings.
            _ => None,
        };
        self.models.lock().insert(known.program, (Instant::now(), said.clone()));
        said.unwrap_or_default()
    }
}

fn known(kind: AgentKind) -> &'static Known {
    KNOWN.iter().find(|known| known.kind == kind).expect("every kind is known")
}

fn option(known: &Known, refused: Option<String>, models: Vec<ModelOption>) -> AgentOption {
    AgentOption {
        kind: api::AgentKind::of(known.kind),
        name: known.kind.default_label().to_owned(),
        refused: refused.is_some().then(|| "bypass_refused".to_owned()),
        message: refused,
        plan_mode: takes_plan_mode(known.kind),
        efforts: known.efforts.iter().map(|effort| (*effort).to_owned()).collect(),
        models,
    }
}

/// As `Control::launch` has it.
pub fn takes_plan_mode(kind: AgentKind) -> bool {
    kind == AgentKind::Claude
}

fn model(id: &str, name: &str, efforts: Option<Vec<String>>) -> ModelOption {
    ModelOption { id: id.to_owned(), name: name.to_owned(), efforts }
}

/// Codex's, from its app server.
fn codex_models(codex: &Path, resolver: &PathResolver) -> Option<Vec<ModelOption>> {
    let mut server = Command::new(codex);
    server.arg("app-server").current_dir(std::env::var_os("HOME")?);
    server.env("PATH", resolver.search_path());
    let answer = ask_codex(server, "model/list", json!({}), SAYS_WITHIN)?;
    read_codex_models(&answer)
}

fn read_codex_models(answer: &Value) -> Option<Vec<ModelOption>> {
    let listed = answer["result"]["data"].as_array()?;
    let shown = listed.iter().filter(|entry| entry["hidden"] != true);
    let models = shown.filter_map(|entry| {
        let id = entry["model"].as_str().or(entry["id"].as_str())?;
        checks::model(id).ok()?;
        let efforts: Vec<String> = entry["supportedReasoningEfforts"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|effort| effort["reasoningEffort"].as_str())
            .filter(|effort| is_effort(effort))
            .map(str::to_owned)
            .collect();
        let name = entry["displayName"].as_str().unwrap_or(id);
        Some(model(id, name, (!efforts.is_empty()).then_some(efforts)))
    });
    Some(models.take(MOST_MODELS).collect())
}

/// A word that can only be the value of an option.
fn is_effort(effort: &str) -> bool {
    (1..=20).contains(&effort.len()) && effort.bytes().all(|b| b.is_ascii_lowercase())
}

/// Antigravity's: `agy models` prints an id, a tab and a name on each line.
fn antigravity_models(agy: &Path, resolver: &PathResolver) -> Option<Vec<ModelOption>> {
    let mut child = Command::new(agy)
        .arg("models")
        .env("PATH", resolver.search_path())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    let (done, wait) = mpsc::channel();
    std::thread::spawn(move || {
        let mut said = String::new();
        let read = stdout.by_ref().take(64 * 1024).read_to_string(&mut said);
        let _ = done.send(read.map(|_| said));
    });
    let said = wait.recv_timeout(SAYS_WITHIN).ok().and_then(Result::ok);
    let _ = child.kill();
    let _ = child.wait();
    let models = read_antigravity_models(&said?);
    (!models.is_empty()).then_some(models)
}

fn read_antigravity_models(said: &str) -> Vec<ModelOption> {
    let listed = said.lines().filter_map(|line| line.split_once('\t'));
    listed
        .filter(|(id, _)| checks::model(id).is_ok())
        .map(|(id, name)| model(id, name.trim(), None))
        .take(MOST_MODELS)
        .collect()
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    #[test]
    fn what_agents_say_of_their_models_is_read() {
        let codex = json!({ "id": 2, "result": { "data": [
            { "id": "gpt-6", "model": "gpt-6", "displayName": "GPT-6", "hidden": false,
              "supportedReasoningEfforts": [{ "reasoningEffort": "low" },
                                            { "reasoningEffort": "--x" }] },
            { "id": "secret", "hidden": true },
            { "id": "--flag" },
            { "id": "gpt-5" },
        ] } });
        assert_eq!(
            read_codex_models(&codex).unwrap(),
            [model("gpt-6", "GPT-6", Some(vec!["low".into()])), model("gpt-5", "gpt-5", None)]
        );
        assert_eq!(read_codex_models(&json!({ "error": {} })), None);

        let agy = "Fetching available models...\ngemini-4-high\tGemini 4 (High)\n--x\tBad\n";
        assert_eq!(read_antigravity_models(agy), [model("gemini-4-high", "Gemini 4 (High)", None)]);
    }

    #[test]
    fn efforts_are_words_an_agent_knows() {
        let options = Options::new(Paths::new("/nonexistent"));
        let dir = tempfile::tempdir().unwrap();
        let codex = dir.path().join("codex");
        std::fs::write(&codex, "#!/bin/sh\nexit 1\n").unwrap();
        std::fs::set_permissions(&codex, std::fs::Permissions::from_mode(0o755)).unwrap();
        let config = AppConfig {
            codex_path: Some(codex.to_string_lossy().into_owned()),
            ..AppConfig::default()
        };
        let takes = |kind, effort| options.takes_effort(kind, effort, &config);
        assert!(takes(AgentKind::Claude, "xhigh") && takes(AgentKind::Codex, "ultra"));
        for (kind, effort) in [
            (AgentKind::Claude, "ultra"),
            (AgentKind::Codex, "eternal"),
            (AgentKind::Codex, "-x"),
            (AgentKind::Vibe, "--x"),
        ] {
            assert!(!takes(kind, effort), "{kind} {effort}");
        }
        let said = vec![model("m", "M", Some(vec!["eternal".into()]))];
        options.models.lock().insert("codex", (Instant::now(), Some(said)));
        assert!(takes(AgentKind::Codex, "eternal"));
        assert!(!takes(AgentKind::Claude, "eternal"));
    }
}

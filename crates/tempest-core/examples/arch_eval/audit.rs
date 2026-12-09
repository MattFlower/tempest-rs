//! Keep tool calls, excluding prompts and replies, for reproducible contamination scoring.
use serde_json::Value;
use std::{path::Path, sync::Mutex, time::Duration};
use tempest_core::pr::understanding::{
    AgentInvocation, CommandRunner, ProcessRunner, ReviewAgentKind,
};
pub fn contaminated(lines: &[String], repo: &str) -> bool {
    // Commands can appear as plain shell text or inside a vendor JSON event.
    static UPSTREAM: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(
            r#"(?x)
            (?:^ | [;&|(\n] | ":\s*" | \s-[a-z]*c\s+['"]?)  # shell or JSON command boundary
            \s*(?:command\s+ | exec\s+ | env\s+ | \w+=[^\s]+\s+)*
            (?:/[\w./-]+/)?                                  # optional executable directory
            (?:gh | curl | wget | git\s+(?:(?:-[Cc]\s+\S+|--\S+)\s+)*(?:fetch|pull|ls-remote))
            (?:$|[\s;'"])
        "#,
        )
        .unwrap()
    });
    lines.iter().any(|s| {
        if s.contains(repo) || s == "trace unavailable" {
            return true;
        }
        // Older Claude traces used a quoted tool name followed by its JSON input.
        let parsed = serde_json::from_str::<Value>(s).ok().or_else(|| {
            let (name, input) = s.split_once(' ')?;
            let tool: String = serde_json::from_str(name).ok()?;
            let input: Value = serde_json::from_str(input).ok()?;
            Some(serde_json::json!({ "tool": tool, "input": input }))
        });
        let command = if let Some(v) = &parsed {
            let tool = v["tool"]
                .as_str()
                .or(v["name"].as_str())
                .or(v["type"].as_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            if ["web_search", "web.run", "web__run", "webfetch", "websearch"]
                .iter()
                .any(|name| tool.contains(name))
            {
                return true;
            }
            match tool.as_str() {
                "command_execution" => v["command"].as_str(),
                "bash" | "shell" | "exec_command" => {
                    v["input"]["command"].as_str().or(v["input"]["cmd"].as_str())
                }
                _ => None,
            }
        } else {
            Some(s.as_str())
        };
        command.is_some_and(|cmd| {
            let lower = cmd.to_ascii_lowercase();
            lower.contains("http://")
                || lower.contains("https://")
                || lower.contains("git -c ..")
                || UPSTREAM.is_match(cmd)
        })
    })
}
pub struct Audit {
    pub calls: Mutex<Vec<String>>,
}
impl CommandRunner for Audit {
    fn run(&self, inv: &AgentInvocation, cwd: &Path, timeout: Duration) -> Result<String, String> {
        let mut cmd = inv.clone();
        if cmd.agent == ReviewAgentKind::Claude {
            let i = cmd
                .command
                .iter()
                .position(|s| s == "--output-format")
                .ok_or("Missing Claude trace format")?;
            cmd.command[i + 1] = "stream-json".into();
            cmd.command.push("--verbose".into());
        } else {
            cmd.command.insert(2, "--json".into());
        }
        let raw = ProcessRunner
            .run(&cmd, cwd, timeout)
            .inspect_err(|_| self.calls.lock().unwrap().push("trace unavailable".into()))?;
        let mut reply = None;
        let mut completed = false;
        for line in raw.lines().filter(|l| !l.is_empty()) {
            let v: Value = serde_json::from_str(line).map_err(|_| {
                self.calls.lock().unwrap().push("trace unavailable".into());
                "Invalid agent trace".to_owned()
            })?;
            if cmd.agent == ReviewAgentKind::Claude {
                for part in v["message"]["content"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|p| p["type"] == "tool_use" || p["type"] == "server_tool_use")
                {
                    self.calls.lock().unwrap().push(
                        serde_json::json!({"tool":part["name"],"input":part["input"]}).to_string(),
                    );
                }
                if v["type"] == "result" {
                    completed = true;
                    reply = Some(v.to_string());
                }
            } else {
                let item = &v["item"];
                if let Some(kind) = item["type"].as_str() {
                    if kind == "agent_message" {
                        if let Some(text) = item["text"].as_str() {
                            reply = Some(text.to_owned());
                        }
                    } else if !matches!(kind, "reasoning" | "todo_list") {
                        let mut action = item.clone();
                        if let Some(m) = action.as_object_mut() {
                            for k in ["aggregated_output", "output", "result", "text"] {
                                m.remove(k);
                            }
                        }
                        self.calls.lock().unwrap().push(action.to_string());
                    }
                }
                completed |= v["type"] == "turn.completed";
            }
        }
        if !completed {
            self.calls.lock().unwrap().push("trace unavailable".into());
            return Err("Incomplete agent trace".into());
        }
        reply.ok_or_else(|| "Missing final answer in agent trace".into())
    }
}

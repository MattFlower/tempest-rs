use serde_json::{Value, json};
use std::{fs, path::Path, time::Duration};
use tempest_core::pr::understanding::{AgentInvocation, CommandRunner};
pub struct Script;
pub const QUOTE: &str = "Keep the legacy plugin file for runtime discovery.";
pub const GOOD: &str = "import {v} from '../b/index';\nexport function read(){return v;}\n";
const BAD: &str = "import {v} from '../b/index';\nexport function read(){return v+1;}\n";
impl CommandRunner for Script {
    fn run(&self, inv: &AgentInvocation, cwd: &Path, _: Duration) -> Result<String, String> {
        let p = inv.stdin.as_deref().unwrap_or("");
        let output = if p.starts_with("Triage this") {
            let packet: Value = serde_json::from_str(p.split_once('\n').unwrap().1).unwrap();
            let dead = packet["candidate"]["signal_kind"] == "DeleteDead";
            let intent = cwd.join("ADR.md").exists();
            json!({"written_intent":{"found":intent,"file":"ADR.md","line":1,"verbatim_quote":QUOTE},"public_or_wire_contract_touched":false,"contract_symbol_or_reason":"Internal only","coincidental":false,"worth_doing_evidence":[],"proposed_move":{"kind":if dead{"DeleteDead"}else{"RouteViaExistingEntrypoint"},"title":"Simplify internal dependencies","non_mechanical_files":packet["candidate"]["files"]}})
        } else if p.starts_with("Make the prescribed") {
            if !inv.command.iter().any(|a| a == "workspace-write") {
                return Err("Builder lacks worktree scope".into());
            }
            if cwd.join("a/orphan.ts").exists() {
                fs::remove_file(cwd.join("a/orphan.ts")).map_err(|e| e.to_string())?;
            } else {
                fs::write(cwd.join("a/index.ts"), BAD).map_err(|e| e.to_string())?;
            }
            json!({})
        } else if p.starts_with("Fix every finding") {
            fs::write(cwd.join("a/index.ts"), GOOD).map_err(|e| e.to_string())?;
            json!({})
        } else if p.starts_with("You are an adversarial")
            && fs::read_to_string(cwd.join("a/index.ts")).unwrap_or_default() == BAD
        {
            json!({"summary":"Check return value","findings":[{"title":"Return value incremented","file":"a/index.ts","line":2,"caused_by_file":"a/index.ts","caused_by_line":2,"failure_scenario":"For zero the caller now gets one.","consequence":"wrong_result","trigger":"normal_use","origin":"introduced","evidence":"return v+1;"}]})
        } else if p.starts_with("Two reviewers reviewed") {
            json!({"pairs":[{"a":"A1","b":"B1"}]})
        } else if p.starts_with("You are deciding which") {
            json!({"findings":[{"key":"F1","holds":"yes","cause":"change","intent":"none"}]})
        } else if p.starts_with("Blindly judge") {
            let packet: Value = serde_json::from_str(p.split_once('\n').unwrap().1).unwrap();
            let patch = packet["change"]["patch"].as_str().unwrap_or("");
            for file in packet["change"]["changed_files"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
            {
                if file == "a/orphan.ts" && cwd.join(file).exists()
                    || file == "a/index.ts" && fs::read_to_string(cwd.join(file)).unwrap() != GOOD
                {
                    return Err("Judge did not receive the reviewed worktree".into());
                }
            }
            let regression = patch.lines().any(|s| s.starts_with('+') && s.contains("return v+1;"));
            json!({"behavior":if regression{"regression"}else{"preserved"},"intent":"aligned","value":if patch.is_empty(){"hardly_worth_reviewing"}else{"meaningful_reduction"},"reason":"Checked the returned constant and plugin entrypoint."})
        } else if p.starts_with("You are") {
            json!({"summary":"Inspected the change","findings":[]})
        } else {
            return Err(format!(
                "Unexpected smoke invocation: {}",
                p.chars().take(70).collect::<String>()
            ));
        };
        Ok(output.to_string())
    }
}

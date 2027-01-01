//! Starting an agent that must keep its permission checks, whatever the
//! user has set for agents they start themselves
//! ([`LaunchParams::refuse_bypass`]; `docs/companion-api.md`, "Never in
//! bypass"). Where bypass cannot be ruled out, the agent is not started.

use serde_json::{Value, json};

use super::{
    LaunchParams, PermissionMode, antigravity_args_override_settings, split_at_double_dash,
    strip_antigravity_permission_args, strip_claude_permission_args, strip_codex_permission_args,
    strip_vibe_permission_args,
};
use crate::config::{AppConfig, ResolveError};

/// Keeps Vibe's auto-approve policy from being chosen, now or later.
pub(super) const VIBE_LOCK: (&str, &str) = ("VIBE_ENABLE_AUTO_APPROVE", "false");

fn refuse<T>(why: &str) -> Result<T, ResolveError> {
    Err(ResolveError::Bypass(why.to_owned()))
}

/// Why `agent` could not be started with its permission checks kept, as far
/// as Tempest's own settings tell. What the agent's settings say is looked at
/// when it is started.
pub fn bypass_not_ruled_out(agent: &str, config: &AppConfig) -> Option<String> {
    let args = |args: &Option<Vec<String>>| args.clone().unwrap_or_default();
    let checked = match agent {
        "claude" => claude_args(&config.claude_args, false),
        "codex" => codex_args(&args(&config.codex_args)).and_then(|args| codex_config_args(&args)),
        "antigravity" => antigravity_args(&args(&config.antigravity_args)),
        "vibe" => Ok(Vec::new()),
        "pi" => pi(),
        _ => refuse("Whether this agent has permission checks is not known"),
    };
    checked.err().map(|error| error.to_string())
}

/// Whoever asks for both contradicts themselves.
pub(super) fn check(params: &LaunchParams) -> Result<(), ResolveError> {
    if params.refuse_bypass && params.permission_mode == Some(PermissionMode::Bypass) {
        return refuse("Bypass was asked for and refused");
    }
    Ok(())
}

pub(super) fn pi<T>() -> Result<T, ResolveError> {
    refuse("Pi has no permission checks: it runs every command without asking")
}

/// `claudeArgs` without what means bypass. With `plan_mode`, without any
/// permission mode: a later one would win over it.
pub(super) fn claude_args(args: &[String], plan_mode: bool) -> Result<Vec<String>, ResolveError> {
    let (head, _) = split_at_double_dash(args);
    // The last `--settings` is the one Claude reads, and Tempest's holds the lock.
    if head.iter().any(|arg| arg == "--settings" || arg.starts_with("--settings=")) {
        return refuse(
            "claudeArgs in Tempest's settings has a --settings of its own, which would replace \
             the one that keeps Claude out of bypass",
        );
    }
    let bypass = |(at, arg): (usize, &String)| {
        matches!(
            arg.as_str(),
            "--dangerously-skip-permissions"
                | "--allow-dangerously-skip-permissions"
                | "--permission-mode=bypassPermissions"
        ) || (arg == "--permission-mode"
            && head.get(at + 1).is_some_and(|mode| mode == "bypassPermissions"))
    };
    if plan_mode || head.iter().enumerate().any(bypass) {
        return Ok(joined(strip_claude_permission_args(args)));
    }
    Ok(args.to_vec())
}

/// Lock bypass out of a Claude `--settings` value: neither a flag, nor the
/// user's `defaultMode`, nor Shift-Tab gets there (tried, 2.1.358). The
/// user's other modes, auto included, are left as they are.
pub(super) fn lock_claude_settings(settings: Option<Value>) -> Value {
    let mut settings = settings.unwrap_or_else(|| json!({}));
    if !settings["permissions"].is_object() {
        settings["permissions"] = json!({});
    }
    settings["permissions"]["disableBypassPermissionsMode"] = json!("disable");
    settings
}

/// `codexArgs`, without its permission arguments if any of them means no
/// sandbox or no hook trust.
pub(super) fn codex_args(args: &[String]) -> Result<Vec<String>, ResolveError> {
    let (head, _) = split_at_double_dash(args);
    let bypass = |arg: &String| {
        arg == "--yolo" || arg.starts_with("--dangerously-") || arg.contains("danger-full-access")
    };
    if head.iter().any(bypass) {
        return Ok(joined(strip_codex_permission_args(args)));
    }
    Ok(args.to_vec())
}

/// The settings among `codexArgs`, to ask Codex what it would run with.
pub(super) fn codex_config_args(args: &[String]) -> Result<Vec<String>, ResolveError> {
    let (head, _) = split_at_double_dash(args);
    let mut settings = Vec::new();
    let mut rest = head.iter();
    while let Some(arg) = rest.next() {
        let of = |flag: &str| arg == flag || arg.starts_with(&format!("{flag}="));
        let short = |flag: &str| arg.starts_with(flag) && !arg.starts_with("--");
        // These change which settings are read, and Codex cannot be asked
        // about them.
        if of("--profile") || short("-p") || of("--cd") || short("-C") {
            return refuse(
                "codexArgs in Tempest's settings has a --profile or a --cd, and Codex cannot \
                 say whether it would then run without its sandbox",
            );
        }
        if arg == "-c" || arg == "--config" {
            settings.extend(["-c".to_owned(), rest.next().cloned().unwrap_or_default()]);
        } else if of("--config") || short("-c") {
            settings.push(arg.clone());
        }
    }
    Ok(settings)
}

/// Whether what Codex says its settings are (`config/read`) keeps a sandbox.
pub(super) fn check_codex_config(config: Option<&Value>) -> Result<(), ResolveError> {
    let Some(config) = config.filter(|config| config.is_object()) else {
        return refuse(
            "Codex did not say what its settings are, so it might run without its sandbox",
        );
    };
    let named = |table: &str, name: &Value| match name.as_str() {
        Some(name) => config[table][name].to_string(),
        None => String::new(),
    };
    // The profile chosen, and each it builds on.
    let mut profiles = String::new();
    let mut next = config["default_permissions"].as_str();
    // One may lead back to itself.
    for _ in 0..32 {
        let Some(name) = next else { break };
        let profile = &config["permissions"][name];
        profiles.push_str(&profile.to_string());
        next = profile["extends"].as_str();
    }
    let chosen = [
        config["sandbox_mode"].to_string(),
        config["default_permissions"].to_string(),
        profiles,
        named("profiles", &config["profile"]),
    ];
    if chosen.iter().any(|setting| setting.contains("danger-full-access")) {
        return refuse("Codex's own settings turn its sandbox off (danger-full-access)");
    }
    Ok(())
}

/// `antigravityArgs` without what means bypass.
pub(super) fn antigravity_args(args: &[String]) -> Result<Vec<String>, ResolveError> {
    if antigravity_args_override_settings(args) {
        return refuse(
            "antigravityArgs in Tempest's settings has a --settings of its own, which would \
             replace the one that keeps Antigravity asking",
        );
    }
    let (mut head, tail) = strip_antigravity_permission_args(args);
    // Go takes a flag with one dash or two, and with a value.
    head.retain(|arg| {
        !(arg.starts_with('-')
            && arg.trim_start_matches('-').starts_with("dangerously-skip-permissions"))
    });
    Ok(joined((head, tail)))
}

/// Antigravity's `toolPermission` for this session: the user's own, unless
/// that is never to ask, or not one known to ask.
pub(super) fn antigravity_tool_permission(user_settings: Option<&Value>) -> &'static str {
    match user_settings.and_then(|settings| settings["toolPermission"].as_str()) {
        Some("strict") => "strict",
        Some("proceed-in-sandbox") => "proceed-in-sandbox",
        _ => "request-review",
    }
}

/// `vibeArgs`, without its approval arguments if any of them means never to
/// ask. ([`VIBE_LOCK`] is what counts; asking for a policy that is locked
/// would only keep Vibe from starting.)
pub(super) fn vibe_args(args: &[String]) -> Vec<String> {
    let (head, _) = split_at_double_dash(args);
    // Python takes a flag cut short.
    let bypass = |arg: &String| {
        arg.starts_with("--auto") || arg.starts_with("--yo") || arg.contains("auto-approve")
    };
    if !head.iter().any(bypass) {
        return args.to_vec();
    }
    let (mut head, tail) = strip_vibe_permission_args(args);
    head.retain(|arg| !bypass(arg));
    joined((head, tail))
}

fn joined((mut head, tail): (Vec<String>, Vec<String>)) -> Vec<String> {
    head.extend(tail);
    head
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(line: &str) -> Vec<String> {
        line.split_whitespace().map(str::to_owned).collect()
    }

    #[test]
    fn claudes_bypass_flags_go_and_its_other_modes_stay() {
        let left = |line: &str, plan| claude_args(&args(line), plan).unwrap().join(" ");
        // Tempest's own default.
        assert_eq!(left("--dangerously-skip-permissions", false), "");
        assert_eq!(left("--allow-dangerously-skip-permissions --verbose", false), "--verbose");
        assert_eq!(left("--permission-mode bypassPermissions --verbose", false), "--verbose");
        assert_eq!(left("--permission-mode=bypassPermissions", false), "");
        assert_eq!(left("--permission-mode auto", false), "--permission-mode auto");
        assert_eq!(left("--permission-mode auto --verbose", true), "--verbose");
        assert_eq!(left("--dangerously-skip-permissions -- hi", false), "-- hi");
        for own in ["--settings mine.json", "--settings={}"] {
            assert!(matches!(claude_args(&args(own), false), Err(ResolveError::Bypass(_))));
        }
        assert!(claude_args(&args("-- --settings"), false).is_ok());
        let locked = lock_claude_settings(Some(json!({ "permissions": { "allow": ["x"] } })));
        assert_eq!(
            locked["permissions"],
            json!({ "allow": ["x"], "disableBypassPermissionsMode": "disable" })
        );
        assert_eq!(
            lock_claude_settings(None),
            json!({ "permissions": { "disableBypassPermissionsMode": "disable" } })
        );
    }

    #[test]
    fn codex_keeps_its_sandbox() {
        let left = |line: &str| codex_args(&args(line)).unwrap().join(" ");
        for bypass in [
            "--dangerously-bypass-approvals-and-sandbox",
            "--yolo",
            "-s danger-full-access -a never",
            "-sdanger-full-access",
            "--sandbox=danger-full-access",
            "-c sandbox_mode=\"danger-full-access\"",
            "--dangerously-bypass-hook-trust",
        ] {
            assert_eq!(left(&format!("{bypass} --search")), "--search", "{bypass}");
        }
        assert_eq!(left("-s read-only -a on-request"), "-s read-only -a on-request");

        let asked = |line: &str| codex_config_args(&args(line));
        assert_eq!(asked("-c a=1 --search --config b=2").unwrap(), args("-c a=1 -c b=2"));
        assert_eq!(asked("--config=a=1 -cb=2").unwrap(), args("--config=a=1 -cb=2"));
        for unknown in ["-p yolo", "-pyolo", "--profile yolo", "--profile=yolo", "-C /", "--cd=/"] {
            assert!(matches!(asked(unknown), Err(ResolveError::Bypass(_))), "{unknown}");
        }

        for fine in [
            json!({ "sandbox_mode": null, "approval_policy": null }),
            json!({ "sandbox_mode": "workspace-write", "approval_policy": "never" }),
            json!({ "default_permissions": "mine",
                    "permissions": { "mine": {}, "other": { "extends": ":danger-full-access" } } }),
        ] {
            assert_eq!(check_codex_config(Some(&fine)), Ok(()), "{fine}");
        }
        for bypass in [
            json!({ "sandbox_mode": "danger-full-access" }),
            json!({ "default_permissions": ":danger-full-access" }),
            json!({ "default_permissions": "mine",
                    "permissions": { "mine": { "extends": ":danger-full-access" } } }),
            json!({ "default_permissions": "mine",
                    "permissions": { "mine": { "extends": "base" },
                                     "base": { "extends": ":danger-full-access" } } }),
            json!({ "profile": "yolo",
                    "profiles": { "yolo": { "sandbox_mode": "danger-full-access" } } }),
        ] {
            assert!(check_codex_config(Some(&bypass)).is_err(), "{bypass}");
        }
        assert!(check_codex_config(None).is_err(), "one that does not say");
        assert!(check_codex_config(Some(&Value::Null)).is_err());
    }

    #[test]
    fn antigravity_and_vibe_go_on_asking() {
        let left = |line: &str| antigravity_args(&args(line)).unwrap().join(" ");
        for bypass in [
            "--dangerously-skip-permissions",
            "-dangerously-skip-permissions",
            "--dangerously-skip-permissions=true",
            "--yolo",
            "-y",
        ] {
            assert_eq!(left(&format!("{bypass} --mode auto")), "--mode auto", "{bypass}");
        }
        assert!(antigravity_args(&args("-settings={}")).is_err());
        let chosen = |mode: &str| {
            antigravity_tool_permission(Some(&json!({ "toolPermission": mode }))).to_owned()
        };
        assert_eq!(chosen("always-proceed"), "request-review");
        assert_eq!(chosen("something-new"), "request-review");
        assert_eq!(chosen("strict"), "strict");
        assert_eq!(antigravity_tool_permission(None), "request-review");

        let left = |line: &str| vibe_args(&args(line)).join(" ");
        for bypass in ["--yolo", "--auto-approve", "--auto", "--approval-policy auto-approve"] {
            assert_eq!(left(&format!("{bypass} --no-color")), "--no-color", "{bypass}");
        }
        assert_eq!(left("--smart-approve"), "--smart-approve");
    }

    #[test]
    fn what_cannot_be_ruled_out_is_said_beforehand() {
        let mut config = AppConfig::default();
        assert_eq!(bypass_not_ruled_out("claude", &config), None, "its default is left out");
        for agent in ["codex", "antigravity", "vibe"] {
            assert_eq!(bypass_not_ruled_out(agent, &config), None, "{agent}");
        }
        assert!(bypass_not_ruled_out("pi", &config).unwrap().contains("Pi"));
        assert!(bypass_not_ruled_out("something-new", &config).is_some());
        config.claude_args = args("--settings x.json");
        config.codex_args = Some(args("--profile x"));
        config.antigravity_args = Some(args("--settings x"));
        for agent in ["claude", "codex", "antigravity"] {
            assert!(bypass_not_ruled_out(agent, &config).unwrap().contains("Args"), "{agent}");
        }
    }
}

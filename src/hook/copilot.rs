//! `calmrun hook copilot`: a GitHub Copilot CLI preToolUse hook.
//!
//! Contract (https://docs.github.com/en/copilot/reference/hooks-reference): Copilot CLI sends
//! JSON with `toolName` (`bash`, or `powershell` on Windows) and `toolArgs` (a JSON string, or
//! an object) on stdin; the command is `command`, and `mode: "async"` runs it in the background.
//! A refusal is `{"permissionDecision":"deny","permissionDecisionReason":"..."}`, exit 0;
//! `modifiedArgs` replaces the tool's arguments. Printing nothing leaves the call alone. Any
//! other non-zero exit than 2 denies the call, so the hook always exits 0.
//!
//! The snake_case form Copilot sends to PascalCase `PreToolUse` hooks (`tool_name`,
//! `tool_input`) is read too. There both shells are named `Bash`, so the shell is told by the
//! platform: Copilot's shell tool is PowerShell on Windows.
//!
//! A command still running after the tool's `initial_wait` goes on running (the model reads
//! its output later) instead of being stopped, so no `--wait-timeout` is added.

use super::{deny_reason, plan, Background, Call, Mode, Opts, Shell};
use serde_json::{json, Map, Value};

/// The tool's arguments: an object, or a JSON string holding one.
fn args_of(v: &Value) -> Option<Map<String, Value>> {
    match v {
        Value::Object(m) => Some(m.clone()),
        Value::String(s) => serde_json::from_str::<Value>(s).ok()?.as_object().cloned(),
        _ => None,
    }
}

/// The shell of a tool name: `bash`, `powershell`, or `Bash` (either, in the snake_case form).
fn shell_of(tool: &str, windows: bool) -> Option<Shell> {
    match tool {
        "bash" => Some(Shell::Posix),
        "powershell" => Some(Shell::PowerShell),
        "Bash" if windows => Some(Shell::PowerShell),
        "Bash" => Some(Shell::Posix),
        _ => None,
    }
}

/// Process one hook input: the JSON to print, or `None` to allow the call as it is.
pub fn handle(input: &str, o: &Opts) -> Option<String> {
    handle_on(input, o, cfg!(windows))
}

fn handle_on(input: &str, o: &Opts, windows: bool) -> Option<String> {
    let v: Value = serde_json::from_str(input).ok()?;
    let tool = v.get("toolName").or_else(|| v.get("tool_name"))?.as_str()?;
    let shell = shell_of(tool, windows)?;
    let args = args_of(v.get("toolArgs").or_else(|| v.get("tool_input"))?)?;
    // `mode: "async"` (or `"background"`) and `detach: true` run the command in the background.
    let background = matches!(
        args.get("mode").and_then(Value::as_str),
        Some("async" | "background")
    ) || args.get("detach").and_then(Value::as_bool) == Some(true);
    let call = Call {
        command: args.get("command")?.as_str()?,
        shell,
        limit_ms: None,
        background,
    };
    let p = plan(&call, o.kinds, o.program)?;
    let out = match o.mode {
        Mode::Deny => json!({
            "permissionDecision": "deny",
            "permissionDecisionReason": deny_reason(&p, Background::Hint, o),
        }),
        Mode::Rewrite => {
            let mut new_args = args.clone();
            new_args.insert("command".to_string(), Value::String(p.command().to_string()));
            json!({ "modifiedArgs": Value::Object(new_args) })
        }
    };
    Some(out.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hook::opts;

    /// What Copilot CLI sends to a `preToolUse` hook: `toolArgs` as a JSON string.
    fn native(tool: &str, args: Value) -> String {
        json!({
            "timestamp": 1704614600000u64,
            "cwd": "/w",
            "toolName": tool,
            "toolArgs": args.to_string(),
        })
        .to_string()
    }

    fn run(input: &str, mode: Mode, windows: bool) -> Option<Value> {
        handle_on(input, &opts(mode, "calmrun"), windows).map(|s| serde_json::from_str(&s).unwrap())
    }

    #[test]
    fn denies_heavy_commands_with_a_top_level_decision() {
        let args = json!({"command": "npx vitest run", "description": "tests"});
        let v = run(&native("bash", args), Mode::Deny, false).unwrap();
        assert_eq!(v["permissionDecision"], "deny");
        assert!(v.get("hookSpecificOutput").is_none(), "{v}");
        let r = v["permissionDecisionReason"].as_str().unwrap();
        // No time limit kills a Copilot shell command: no cap, no Claude-only parameter.
        assert!(r.contains("Run this instead:\ncalmrun -- npx vitest run"), "{r}");
        assert!(!r.contains("--wait-timeout"), "{r}");
        assert!(!r.contains("run_in_background"), "{r}");
        assert!(r.contains("run it in the background"), "{r}");
    }

    #[test]
    fn tool_args_may_be_an_object() {
        let input = json!({"toolName": "bash", "toolArgs": {"command": "cargo test"}}).to_string();
        assert!(run(&input, Mode::Deny, false).is_some());
    }

    #[test]
    fn an_async_call_gets_no_background_advice() {
        for args in [
            json!({"command": "npm test", "mode": "async"}),
            json!({"command": "npm test", "mode": "background"}),
            json!({"command": "npm test", "detach": true}),
        ] {
            let v = run(&native("bash", args), Mode::Deny, false).unwrap();
            let r = v["permissionDecisionReason"].as_str().unwrap();
            assert!(r.ends_with("Run this instead:\ncalmrun -- npm test"), "{r}");
        }
    }

    #[test]
    fn rewrite_returns_modified_args_with_the_other_fields_kept() {
        let args = json!({"command": "cd web && npm test", "description": "d", "initial_wait": 30});
        let v = run(&native("bash", args), Mode::Rewrite, false).unwrap();
        assert!(v.get("permissionDecision").is_none(), "{v}");
        assert_eq!(
            v["modifiedArgs"],
            json!({"command": "cd web && calmrun -- npm test", "description": "d", "initial_wait": 30})
        );
    }

    #[test]
    fn powershell_calls_a_quoted_path_with_the_call_operator() {
        let input = native("powershell", json!({"command": "npm test"}));
        let out = handle_on(&input, &opts(Mode::Rewrite, r#""C:\My Tools\calmrun.exe""#), true).unwrap();
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(
            v["modifiedArgs"]["command"],
            r#"& "C:\My Tools\calmrun.exe" -- npm test"#
        );
    }

    #[test]
    fn the_snake_case_form_names_both_shells_bash() {
        let input = json!({
            "hook_event_name": "PreToolUse",
            "session_id": "s",
            "timestamp": "2026-12-16T10:00:00Z",
            "cwd": "/w",
            "tool_name": "Bash",
            "tool_input": {"command": "npm test"},
        })
        .to_string();
        let exe = r#""C:\My Tools\calmrun.exe""#;
        // On Windows Copilot's shell tool is PowerShell, even when it is reported as Bash.
        let win = handle_on(&input, &opts(Mode::Rewrite, exe), true).unwrap();
        let v: Value = serde_json::from_str(&win).unwrap();
        assert_eq!(
            v["modifiedArgs"]["command"],
            r#"& "C:\My Tools\calmrun.exe" -- npm test"#
        );
        let unix = handle_on(&input, &opts(Mode::Rewrite, exe), false).unwrap();
        let v: Value = serde_json::from_str(&unix).unwrap();
        assert_eq!(
            v["modifiedArgs"]["command"],
            r#""C:/My Tools/calmrun.exe" -- npm test"#
        );
    }

    #[test]
    fn other_tools_light_commands_and_odd_input_pass() {
        assert!(run(
            &native("bash", json!({"command": "git status"})),
            Mode::Deny,
            false
        )
        .is_none());
        assert!(run(&native("edit", json!({"command": "npm test"})), Mode::Deny, false).is_none());
        assert!(run(&native("bash", json!({"cmd": "npm test"})), Mode::Deny, false).is_none());
        let bad = json!({"toolName": "bash", "toolArgs": "not json"}).to_string();
        assert!(run(&bad, Mode::Deny, false).is_none());
        assert!(run("{}", Mode::Deny, false).is_none());
        assert!(run("not json", Mode::Deny, false).is_none());
        assert!(run(
            &native("bash", json!({"command": "calmrun -- npm test"})),
            Mode::Deny,
            false
        )
        .is_none());
    }
}

//! Cursor Agent hooks (`preToolUse` / `postToolUse` / `afterShellExecution` / `afterMCPExecution`).
//!
//! Schema: <https://cursor.com/docs/agent/hooks>
//! - `preToolUse`: deny / rewrite via `permission` + `updated_input`
//! - `postToolUse`: MCP output replace via `updated_mcp_tool_output` only
//! - `afterShellExecution` / `afterMCPExecution`: telemetry only (no model output change)

use serde_json::{Map, Value, json};

use crate::event::{Harness, NormalizedArgs, Phase, ToolEvent, ToolKind};
use crate::policy::{Decision, PolicyOutcome};

/// Cursor hook reply (union of hook output shapes).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CursorReply {
    PreToolUse {
        permission: String,
        agent_message: Option<String>,
        updated_input: Option<Value>,
    },
    PostToolUse {
        updated_mcp_tool_output: Option<Value>,
        additional_context: Option<String>,
    },
    Empty,
}

pub fn parse(event_name: &str, value: &Value) -> ToolEvent {
    let phase = if event_name.starts_with("post") || event_name.starts_with("after") {
        Phase::Post
    } else {
        Phase::Pre
    };
    let hook_event = value.get("hook_event_name").and_then(Value::as_str);
    let tool_name = value.get("tool_name").and_then(Value::as_str).unwrap_or("");
    let classify = classify_name(hook_event, tool_name);
    let mut tool = map_tool_name(classify, value);
    // A tool nobody named that carries a command runs it: the shell rules apply to it.
    let unknown_command = match &tool {
        ToolKind::Other(_) => command_of(value.get("tool_input")),
        _ => None,
    };
    if unknown_command.is_some() {
        tool = ToolKind::Shell;
    }
    let cwd = value
        .get("cwd")
        .and_then(Value::as_str)
        .or_else(|| {
            value
                .get("workspace_roots")
                .and_then(Value::as_array)
                .and_then(|a| a.first())
                .and_then(Value::as_str)
        })
        .unwrap_or(".")
        .to_owned();
    let session_id = value
        .get("conversation_id")
        .or_else(|| value.get("tool_use_id"))
        .and_then(Value::as_str)
        .unwrap_or("unknown")
        .to_owned();
    let mut args = normalize_args(value, &tool);
    args.command = args.command.or(unknown_command);
    let output = post_output(event_name, value);
    ToolEvent {
        harness: Harness::Cursor,
        phase,
        tool,
        args,
        output,
        session_id,
        cwd,
    }
}

fn post_output(event_name: &str, value: &Value) -> Option<String> {
    match event_name {
        "postToolUse" => value
            .get("tool_output")
            .and_then(Value::as_str)
            .map(str::to_owned),
        "afterShellExecution" => value
            .get("output")
            .and_then(Value::as_str)
            .map(str::to_owned),
        "afterMCPExecution" => value
            .get("result_json")
            .and_then(Value::as_str)
            .map(str::to_owned),
        _ => None,
    }
}

/// Cursor always sends `hook_event_name` alongside `tool_name`; only dedicated
/// after/before MCP/shell hooks use the event name for classification.
fn classify_name<'a>(hook_event: Option<&'a str>, tool_name: &'a str) -> &'a str {
    match hook_event {
        Some("beforeMCPExecution" | "afterMCPExecution" | "afterShellExecution") => {
            hook_event.unwrap()
        }
        _ => tool_name,
    }
}

fn mcp_kind(value: &Value, tool: &str) -> ToolKind {
    let server = value
        .get("mcp_server_name")
        .and_then(Value::as_str)
        .unwrap_or("mcp")
        .to_owned();
    ToolKind::Mcp {
        server,
        tool: tool.to_owned(),
    }
}

fn map_tool_name(name: &str, value: &Value) -> ToolKind {
    match name {
        "Read" | "beforeReadFile" | "read_file" => ToolKind::Read,
        "Write" | "afterFileEdit" | "write" | "write_file" => ToolKind::Write,
        "Edit" | "search_replace" => ToolKind::Edit,
        "Shell"
        | "Bash"
        | "beforeShellExecution"
        | "afterShellExecution"
        | "run_terminal_command" => ToolKind::Shell,
        "Grep" | "grep" => ToolKind::Grep,
        "Glob" => ToolKind::Glob,
        other if other.starts_with("MCP:") => {
            let rest = other.strip_prefix("MCP:").unwrap_or(other);
            let (_server, tool) = rest.split_once(':').unwrap_or(("mcp", rest));
            mcp_kind(value, tool)
        }
        "beforeMCPExecution" | "afterMCPExecution" => {
            let tool = value
                .get("tool_name")
                .and_then(Value::as_str)
                .unwrap_or("tool")
                .to_owned();
            mcp_kind(value, &tool)
        }
        _ => ToolKind::Other(name.to_owned()),
    }
}

fn normalize_args(value: &Value, tool: &ToolKind) -> NormalizedArgs {
    let mut args = NormalizedArgs::default();
    if let Some(cmd) = value.get("command").and_then(Value::as_str) {
        args.command = Some(cmd.to_owned());
    }
    let input = value.get("tool_input").and_then(|input| match input {
        Value::Object(_) => Some(input.clone()),
        Value::String(json) => serde_json::from_str::<Value>(json).ok(),
        _ => None,
    });
    if let Some(obj) = input.and_then(|v| v.as_object().cloned()) {
        args.raw_input = Some(Value::Object(obj.clone()));
        args.path = string_field(&obj, &["path", "file_path", "target_file"]);
        args.offset = obj.get("offset").and_then(|v| v.as_u64());
        args.limit = obj.get("limit").and_then(|v| v.as_u64());
        args.pattern = string_field(&obj, &["pattern", "glob_pattern", "glob"]);
        if args.command.is_none() {
            args.command = string_field(&obj, &["command"]);
        }
    }
    if args.path.is_none() {
        args.path = value
            .get("file_path")
            .and_then(Value::as_str)
            .map(str::to_owned);
    }
    if matches!(tool, ToolKind::Shell) && args.command.is_none() {
        args.command = value
            .get("command")
            .and_then(Value::as_str)
            .map(str::to_owned);
    }
    args
}

/// The command in a tool's input, as a string or as a list of words.
fn command_of(input: Option<&Value>) -> Option<String> {
    let parsed;
    let object = match input? {
        Value::Object(object) => object,
        Value::String(json) => {
            parsed = serde_json::from_str::<Value>(json).ok()?;
            parsed.as_object()?
        }
        _ => return None,
    };
    let command = match object.get("command").or_else(|| object.get("cmd"))? {
        Value::String(command) => command.clone(),
        Value::Array(words) => words
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join(" "),
        _ => return None,
    };
    (!command.trim().is_empty()).then_some(command)
}

fn string_field(obj: &Map<String, Value>, keys: &[&str]) -> Option<String> {
    for key in keys {
        if let Some(Value::String(s)) = obj.get(*key) {
            return Some(s.clone());
        }
    }
    None
}

pub fn render(event_name: &str, outcome: &PolicyOutcome) -> Value {
    match &outcome.applied {
        Decision::Allow => {
            if event_name == "preToolUse" || event_name == "beforeShellExecution" {
                json!({ "permission": "allow" })
            } else {
                json!({})
            }
        }
        Decision::Deny { agent_message, .. } => {
            if event_name == "preToolUse" || event_name == "beforeShellExecution" {
                json!({
                    "permission": "deny",
                    "agent_message": agent_message
                })
            } else {
                json!({})
            }
        }
        Decision::Rewrite { updated_input, .. } => json!({
            "permission": "allow",
            "updated_input": updated_input
        }),
        Decision::ReplaceOutput { text, .. } => post_replace(event_name, &text),
    }
}

fn post_replace(event_name: &str, text: &str) -> Value {
    match event_name {
        "postToolUse" => json!({
            "updated_mcp_tool_output": { "content": [{ "type": "text", "text": text }] }
        }),
        "afterShellExecution" | "afterMCPExecution" => json!({}),
        _ => json!({}),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::policy::{Decision, Policy, PolicyOutcome, decide};

    #[test]
    fn cursor_pre_tool_use_read_is_not_capped_claude_whole_file_is() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let body = (1..=3507)
            .map(|line| format!("line {line}"))
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(tmp.path().join("large.rs"), body).expect("write large file");
        let cwd = tmp.path().to_string_lossy();

        let windowed = json!({
            "hook_event_name": "preToolUse",
            "tool_name": "Read",
            "tool_input": "{\"path\":\"large.rs\",\"offset\":1285,\"limit\":90}",
            "cwd": cwd.as_ref(),
        });
        let windowed = parse("preToolUse", &windowed);
        assert_eq!(windowed.args.offset, Some(1285));
        assert_eq!(windowed.args.limit, Some(90));
        assert!(matches!(
            decide(&windowed, &Policy::default(), None).applied,
            Decision::Allow
        ));

        // Recorded shape: Cursor sends this both for a windowed Read and before StrReplace.
        let bare = json!({
            "hook_event_name": "preToolUse",
            "tool_name": "Read",
            "tool_input": {"file_path": "large.rs"},
            "cwd": cwd.as_ref(),
        });
        let bare = parse("preToolUse", &bare);
        assert_eq!(bare.args.path.as_deref(), Some("large.rs"));
        assert!(matches!(
            decide(&bare, &Policy::default(), None).applied,
            Decision::Allow
        ));

        let claude_whole = json!({
            "tool_name": "Read",
            "tool_input": {"file_path": "large.rs"},
            "cwd": cwd.as_ref(),
        });
        let claude_whole = crate::adapters::claude::parse("PreToolUse", &claude_whole);
        assert!(matches!(
            decide(&claude_whole, &Policy::default(), None).applied,
            Decision::Deny { rule_id, .. } if rule_id == "read.whole_file_cap"
        ));

        let claude_payload = json!({
            "tool_name": "Read",
            "tool_input": {"file_path": "large.rs", "offset": 1285, "limit": 90},
            "cwd": cwd.as_ref(),
        });
        let claude = crate::adapters::claude::parse("PreToolUse", &claude_payload);
        assert_eq!(claude.args.path.as_deref(), Some("large.rs"));
        assert_eq!(claude.args.offset, Some(1285));
        assert_eq!(claude.args.limit, Some(90));
        assert!(matches!(
            decide(&claude, &Policy::default(), None).applied,
            Decision::Allow
        ));
    }

    #[test]
    fn after_mcp_execution_classifies_as_mcp() {
        let payload = json!({
            "hook_event_name": "afterMCPExecution",
            "tool_name": "search_ranked",
            "mcp_server_name": "one-grep",
            "result_json": "x".repeat(5000)
        });
        let ev = parse("afterMCPExecution", &payload);
        assert!(matches!(ev.tool, ToolKind::Mcp { .. }));
    }

    #[test]
    fn after_shell_clip_does_not_replace_output() {
        let outcome = PolicyOutcome {
            raw: Decision::ReplaceOutput {
                text: "clipped".into(),
                rule_id: "clip.output".into(),
            },
            applied: Decision::ReplaceOutput {
                text: "clipped".into(),
                rule_id: "clip.output".into(),
            },
            rule_id: Some("clip.output".into()),
        };
        let reply = render("afterShellExecution", &outcome);
        assert_eq!(reply, json!({}));
    }

    #[test]
    fn muse_bash_maps_to_shell() {
        let payload = json!({
            "tool_name": "Bash",
            "tool_input": { "command": "rm -rf /tmp/x" }
        });
        let ev = parse("preToolUse", &payload);
        assert_eq!(ev.tool, ToolKind::Shell);
    }

    #[test]
    fn pre_tool_use_ignores_hook_event_name_for_classification() {
        let payload = json!({
            "hook_event_name": "preToolUse",
            "tool_name": "Shell",
            "tool_input": { "command": "rm -rf /tmp/x" },
            "cwd": "/tmp"
        });
        let ev = parse("preToolUse", &payload);
        assert_eq!(ev.tool, ToolKind::Shell);
    }

    #[test]
    fn post_tool_use_mcp_from_mcp_prefix_not_server_field() {
        let payload = json!({
            "hook_event_name": "postToolUse",
            "tool_name": "MCP:search",
            "tool_output": "x".repeat(5000),
            "cwd": "/tmp"
        });
        let ev = parse("postToolUse", &payload);
        assert!(matches!(
            ev.tool,
            ToolKind::Mcp {
                server,
                tool
            } if server == "mcp" && tool == "search"
        ));
    }

    #[test]
    fn post_tool_use_bare_tool_name_is_not_mcp() {
        let payload = json!({
            "hook_event_name": "postToolUse",
            "tool_name": "search",
            "tool_output": "x".repeat(5000),
        });
        let ev = parse("postToolUse", &payload);
        assert!(matches!(ev.tool, ToolKind::Other(_)));
    }
}

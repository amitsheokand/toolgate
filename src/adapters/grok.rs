//! Grok Build hooks. Replies are Claude Code's shape. The payload names its fields `toolName`,
//! `toolInput` and `sessionId`; the Claude-compatible names are taken when they are there.

use serde_json::Value;

use crate::adapters::claude;
use crate::event::{Harness, ToolEvent};

pub fn parse(event_name: &str, value: &Value) -> ToolEvent {
    let mut value = value.clone();
    if let Some(object) = value.as_object_mut() {
        for (theirs, ours) in [
            ("toolName", "tool_name"),
            ("toolInput", "tool_input"),
            ("sessionId", "session_id"),
        ] {
            if !object.contains_key(ours)
                && let Some(found) = object.get(theirs).cloned()
            {
                object.insert(ours.to_owned(), found);
            }
        }
    }
    let mut event = claude::parse(event_name, &value);
    event.harness = Harness::Grok;
    event
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::event::ToolKind;

    fn kind(name: &str, input: Value) -> ToolEvent {
        parse("PreToolUse", &json!({"toolName": name, "toolInput": input}))
    }

    #[test]
    fn each_grok_tool_name_has_its_kind() {
        for (name, want) in [
            ("run_terminal_command", ToolKind::Shell),
            ("read_file", ToolKind::Read),
            ("search_replace", ToolKind::Edit),
            ("write", ToolKind::Write),
            ("write_file", ToolKind::Write),
            ("grep", ToolKind::Grep),
        ] {
            assert_eq!(kind(name, json!({})).tool, want, "{name}");
        }
        assert_eq!(
            kind("list_dir", json!({})).tool,
            ToolKind::Other("list_dir".into())
        );
    }

    #[test]
    fn a_shell_command_is_read_from_both_spellings() {
        for names in [("toolName", "toolInput"), ("tool_name", "tool_input")] {
            let payload = json!({names.0: "run_terminal_command", names.1: {"command": "ls"}});
            let event = parse("PreToolUse", &payload);
            assert_eq!(event.tool, ToolKind::Shell);
            assert_eq!(event.args.command.as_deref(), Some("ls"));
            assert_eq!(event.harness, Harness::Grok);
        }
    }

    #[test]
    fn an_unknown_tool_with_a_command_is_a_shell() {
        for input in [
            json!({"command": "kill 1"}),
            json!({"cmd": "kill 1"}),
            json!({"command": ["kill", "1"]}),
        ] {
            let event = kind("some_new_tool", input.clone());
            assert_eq!(event.tool, ToolKind::Shell, "{input}");
            assert_eq!(event.args.command.as_deref(), Some("kill 1"), "{input}");
        }
        assert_eq!(
            kind("some_new_tool", json!({"text": "x"})).tool,
            ToolKind::Other("some_new_tool".into())
        );
    }
}

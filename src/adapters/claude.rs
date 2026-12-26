//! Claude Code command hooks (`PreToolUse` / `PostToolUse` in `~/.claude/settings.json`).
//!
//! Same reply shape as Muse (Claude Code–compatible hook JSON). Differences on
//! the way in: the session id is `session_id` (not per-call `tool_use_id`),
//! MCP tools are named `mcp__<server>__<tool>`, and post output is
//! `tool_response`, a string or an object.

use serde_json::{Value, json};

use crate::adapters::{cursor, muse};
use crate::event::ToolKind;
use crate::policy::PolicyOutcome;

pub fn parse(event_name: &str, value: &Value) -> crate::event::ToolEvent {
    let mut ev = muse::parse(event_name, value);
    ev.harness = crate::event::Harness::Claude;
    if let Some(id) = value.get("session_id").and_then(Value::as_str) {
        id.clone_into(&mut ev.session_id);
    }
    let tool_name = value.get("tool_name").and_then(Value::as_str).unwrap_or("");
    if let Some((server, tool)) = tool_name
        .strip_prefix("mcp__")
        .and_then(|rest| rest.split_once("__"))
    {
        ev.tool = ToolKind::Mcp {
            server: server.to_owned(),
            tool: tool.to_owned(),
        };
    }
    if event_name == "PostToolUse" {
        ev.output = value
            .get("tool_response")
            .and_then(|v| capped_tool_text(&ev.tool, v));
    }
    ev
}

/// Text a post decision may shorten. `Read`, `Grep`, `Glob` and `Poll`, which only the `max_bytes`
/// cap reaches, give plain text that [`keep_shape`] can put back where it was. An image or an unknown
/// object gives `None` and passes untouched. Every other tool keeps [`response_text`].
fn capped_tool_text(tool: &ToolKind, v: &Value) -> Option<String> {
    let capped_only = matches!(tool, ToolKind::Read | ToolKind::Grep | ToolKind::Glob)
        || matches!(tool, ToolKind::Other(name) if name == "Poll");
    if !capped_only || v.get("stdout").is_some() {
        return Some(response_text(v));
    }
    v.as_str()
        .or_else(|| v.pointer(text_place(v)?)?.as_str())
        .map(str::to_owned)
}

/// Where a structured result holds its text, as Claude Code sends it: `Read` in `file.content` (an
/// image has `file.base64`), `Poll` and `Grep` in `content`, others in `text`.
fn text_place(v: &Value) -> Option<&'static str> {
    ["/file/content", "/content", "/text"]
        .into_iter()
        .find(|place| v.pointer(place).is_some_and(Value::is_string))
}

/// MCP results arrive as `[{type: "text", text}]`; Bash as `{stdout, stderr}`.
fn response_text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Array(items) => items
            .iter()
            .filter_map(|i| i.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        Value::Object(o) if o.contains_key("stdout") => {
            let field = |k: &str| o.get(k).and_then(Value::as_str).unwrap_or("");
            format!("{}{}", field("stdout"), field("stderr"))
        }
        other => other.to_string(),
    }
}

/// Claude Code takes a replacement only in the output shape of the tool: with plain text for a
/// Bash result it shows an error and keeps the original. So the result stays the object it was:
/// `stdout` gets the text, which already holds both streams, and every other field is unchanged.
fn keep_shape(mut reply: Value, input: &Value) -> Value {
    let shape = input.get("tool_response").and_then(Value::as_object);
    if let Some(text) = reply.pointer_mut("/hookSpecificOutput/updatedToolOutput") {
        if let Some(shape) = shape.filter(|o| o.contains_key("stdout")) {
            let mut shape = shape.clone();
            shape.insert("stdout".into(), text.take());
            shape.insert("stderr".into(), json!(""));
            *text = Value::Object(shape);
        } else if let Some((full, place)) = input
            .get("tool_response")
            .and_then(|full| Some((full, text_place(full)?)))
        {
            let mut full = full.clone();
            if let Some(slot) = full.pointer_mut(place) {
                *slot = text.take();
            }
            *text = full;
        }
    }
    reply
}

pub fn render(event_name: &str, input: &Value, outcome: &PolicyOutcome) -> Value {
    match event_name {
        "PreToolUse" => muse::render(event_name, outcome),
        "PostToolUse" => keep_shape(muse::render(event_name, outcome), input),
        other => cursor::render(other, outcome),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mcp_name_splits_server_and_tool() {
        let ev = parse(
            "PreToolUse",
            &json!({"tool_name": "mcp__one-grep__rg", "tool_input": {}, "session_id": "s1"}),
        );
        assert_eq!(
            ev.tool,
            ToolKind::Mcp {
                server: "one-grep".into(),
                tool: "rg".into()
            }
        );
        assert_eq!(ev.session_id, "s1");
    }

    #[test]
    fn a_clipped_bash_result_keeps_its_shape_and_an_mcp_result_stays_text() {
        let replace = || crate::policy::Decision::ReplaceOutput {
            text: "clipped".into(),
            rule_id: "clip.output".into(),
        };
        let outcome = PolicyOutcome {
            raw: replace(),
            applied: replace(),
            rule_id: Some("clip.output".into()),
        };
        let updated = |input: &Value| {
            render("PostToolUse", input, &outcome)["hookSpecificOutput"]["updatedToolOutput"]
                .clone()
        };
        let bash = json!({"tool_name": "Bash", "tool_response": {
            "stdout": "long", "stderr": "err", "interrupted": true, "isImage": false, "later": 1}});
        assert_eq!(
            updated(&bash),
            json!({"stdout": "clipped", "stderr": "", "interrupted": true, "isImage": false, "later": 1})
        );
        let mcp =
            json!({"tool_name": "mcp__a__b", "tool_response": [{"type": "text", "text": "long"}]});
        assert_eq!(updated(&mcp), json!("clipped"));
    }

    #[test]
    fn session_id_beats_tool_use_id() {
        let ev = parse(
            "PreToolUse",
            &json!({"tool_name": "Read", "tool_input": {"file_path": "a"}, "session_id": "s1", "tool_use_id": "t9"}),
        );
        assert_eq!(ev.session_id, "s1");
        assert_eq!(ev.tool, ToolKind::Read);
    }

    #[test]
    fn read_image_result_has_no_plain_text_and_passes_untouched() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut policy = crate::policy::Policy::default();
        policy.clip.max_bytes = Some(64);
        let input = json!({"tool_name": "Read", "tool_response": {
            "type": "image",
            "source": {"type": "base64", "media_type": "image/png", "data": "x".repeat(500)}}});
        let ev = parse("PostToolUse", &input);
        assert_eq!(ev.tool, ToolKind::Read);
        assert_eq!(ev.output, None);
        let outcome = crate::policy::decide(&ev, &policy, Some(&dir.path().join("archive")));
        assert_eq!(outcome.applied, crate::policy::Decision::Allow);
        assert_eq!(render("PostToolUse", &input, &outcome), json!({}));
    }

    /// The shapes real sessions hold (27 Dec): a replacement in any other shape is dropped by Claude Code.
    #[test]
    fn real_poll_and_grep_results_are_capped_in_their_own_shape_and_read_is_not() {
        let dir = tempfile::tempdir().expect("tempdir");
        let archive = dir.path().join("archive");
        let mut policy = crate::policy::Policy::default();
        let long = "x".repeat(20_000);
        let shapes = [
            (
                "Read",
                "/file/content",
                json!({"type": "text", "file": {"filePath": "/a", "content": long,
                "numLines": 1, "startLine": 1, "totalLines": 1}}),
            ),
            (
                "Poll",
                "/content",
                json!({"content": long, "eventCount": 2, "remainingWakeCount": 1,
                "media": [{"data": "picture"}], "provenance": [1]}),
            ),
            (
                "Grep",
                "/content",
                json!({"mode": "content", "filenames": [], "content": long}),
            ),
        ];
        for (tool, place, response) in shapes {
            let input = json!({"tool_name": tool, "tool_response": response});
            let ev = parse("PostToolUse", &input);
            assert_eq!(ev.output.as_deref(), Some(long.as_str()), "{tool}");
            policy.clip.max_bytes = None;
            let today = crate::policy::decide(&ev, &policy, Some(&archive));
            assert_eq!(today.applied, crate::policy::Decision::Allow, "{tool}");
            policy.clip.max_bytes = Some(1000);
            let outcome = crate::policy::decide(&ev, &policy, Some(&archive));
            let reply = render("PostToolUse", &input, &outcome);
            if tool == "Read" {
                assert_eq!(reply, json!({}), "a Read is never cut");
                continue;
            }
            let mut updated = reply["hookSpecificOutput"]["updatedToolOutput"].clone();
            let text = updated
                .pointer(place)
                .and_then(Value::as_str)
                .expect(tool)
                .to_owned();
            assert!(
                text.len() < 1400 && text.contains("full output archived at"),
                "{tool}: {text}"
            );
            *updated.pointer_mut(place).expect(tool) = json!(long);
            assert_eq!(updated, response, "{tool}: every other field is unchanged");
        }
        let image = json!({"tool_name": "Read", "tool_response":
            {"type": "image", "file": {"base64": long, "type": "image/png"}}});
        assert_eq!(parse("PostToolUse", &image).output, None);
    }

    #[test]
    fn structured_text_clips_back_into_its_shape() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut policy = crate::policy::Policy::default();
        policy.clip.max_bytes = Some(64);
        let long = "x".repeat(200);
        let input = json!({"tool_name": "Grep", "tool_response": {
            "type": "text", "text": long.clone(), "other": 7}});
        let ev = parse("PostToolUse", &input);
        assert_eq!(ev.output.as_deref(), Some(long.as_str()));
        let outcome = crate::policy::decide(&ev, &policy, Some(&dir.path().join("archive")));
        assert!(matches!(
            outcome.applied,
            crate::policy::Decision::ReplaceOutput { .. }
        ));
        let reply = render("PostToolUse", &input, &outcome);
        let updated = &reply["hookSpecificOutput"]["updatedToolOutput"];
        assert_eq!(updated["type"], "text");
        assert_eq!(updated["other"], 7);
        let text = updated["text"].as_str().expect("text field");
        assert!(
            text.contains("\n\n[toolgate] full output archived at "),
            "{text}"
        );
    }

    #[test]
    fn poll_plain_string_result_is_capped_on_claude() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut policy = crate::policy::Policy::default();
        policy.clip.max_bytes = Some(64);
        let input = json!({"tool_name": "Poll", "tool_response": "x".repeat(200)});
        let ev = parse("PostToolUse", &input);
        assert_eq!(ev.tool, ToolKind::Other("Poll".into()));
        assert_eq!(ev.output.as_deref(), Some("x".repeat(200).as_str()));
        let outcome = crate::policy::decide(&ev, &policy, Some(&dir.path().join("archive")));
        let reply = render("PostToolUse", &input, &outcome);
        let updated = reply["hookSpecificOutput"]["updatedToolOutput"]
            .as_str()
            .expect("string result stays a string");
        assert!(
            updated.contains("[toolgate] full output archived at "),
            "{updated}"
        );
    }

    #[test]
    fn post_output_from_tool_response_shapes() {
        let mcp = parse(
            "PostToolUse",
            &json!({"tool_name": "mcp__jev__jev_find", "tool_response": [{"type": "text", "text": "a"}, {"type": "text", "text": "b"}]}),
        );
        assert_eq!(mcp.output.as_deref(), Some("a\nb"));
        let bash = parse(
            "PostToolUse",
            &json!({"tool_name": "Bash", "tool_response": {"stdout": "out", "stderr": "err", "interrupted": false}}),
        );
        assert_eq!(bash.output.as_deref(), Some("outerr"));
    }
}

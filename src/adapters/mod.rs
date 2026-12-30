//! Harness adapters: JSON payloads ↔ [`ToolEvent`] ↔ policy decisions.
//!
//! See per-harness module docs for payload sources.

mod claude;
mod cursor;
mod grok;
mod muse;
mod opencode;
mod pi;

use serde_json::Value;

use crate::event::{Harness, ToolEvent};
use crate::policy::{Decision, PolicyOutcome};

pub use cursor::CursorReply;
pub use muse::MuseReply;
pub use opencode::OpencodeReply;
pub use pi::PiReply;

/// Parse stdin JSON into a normalized event (`unknown` shapes → allow via `Other`).
#[must_use]
pub fn parse_event(harness: Harness, event_name: &str, value: &Value) -> ToolEvent {
    match harness {
        Harness::Claude => claude::parse(event_name, value),
        Harness::Cursor => cursor::parse(event_name, value),
        Harness::Muse => muse::parse(event_name, value),
        Harness::Grok => grok::parse(event_name, value),
        Harness::Opencode => opencode::parse(event_name, value),
        Harness::Pi => pi::parse(event_name, value),
    }
}

/// Render harness-specific reply JSON from an applied decision. `input` is the hook payload the
/// decision was made on.
#[must_use]
pub fn render_reply(
    harness: Harness,
    event_name: &str,
    input: &Value,
    outcome: &PolicyOutcome,
) -> Value {
    match harness {
        Harness::Claude => claude::render(event_name, input, outcome),
        Harness::Cursor => cursor::render(event_name, outcome),
        Harness::Muse => muse::render(event_name, outcome),
        Harness::Grok => claude::render(event_name, input, outcome),
        Harness::Opencode => opencode::render(event_name, outcome),
        Harness::Pi => pi::render(event_name, outcome),
    }
}

/// Fail-open allow reply per harness.
#[must_use]
pub fn allow_reply(harness: Harness, event_name: &str) -> Value {
    render_reply(
        harness,
        event_name,
        &Value::Null,
        &PolicyOutcome {
            raw: Decision::Allow,
            applied: Decision::Allow,
            rule_id: None,
        },
    )
}

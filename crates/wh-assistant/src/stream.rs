//! Claude Code stream-json messages → assistant events. Pure.

use serde_json::Value;
use wh_core::assistant::{AssistantEvent, ConfirmRequest};

/// Tools of the WorkHub MCP server are named `mcp__workhub__<tool>`.
pub const TOOL_PREFIX: &str = "mcp__workhub__";
/// Longest tool output kept on an event.
pub const MAX_OUTPUT: usize = 4000;

/// Whether this is an `assistant` message with a text block (even a blank one).
pub fn has_text(msg: &Value) -> bool {
    msg["type"] == "assistant"
        && msg["message"]["content"].as_array().is_some_and(|blocks| blocks.iter().any(|b| b["type"] == "text"))
}

/// Events for one `assistant` or `user` message (anything else: none).
pub fn events(msg: &Value) -> Vec<AssistantEvent> {
    let blocks = msg["message"]["content"].as_array().map(Vec::as_slice).unwrap_or_default();
    let mut out = Vec::new();
    match msg["type"].as_str() {
        Some("assistant") => {
            for b in blocks {
                match b["type"].as_str() {
                    Some("text") => {
                        let text = b["text"].as_str().unwrap_or_default().trim();
                        if !text.is_empty() {
                            out.push(AssistantEvent::AssistantReplied { text: text.to_owned() });
                        }
                    }
                    Some("tool_use") => out.push(AssistantEvent::ToolCalled {
                        tool_use_id: b["id"].as_str().unwrap_or_default().to_owned(),
                        tool: tool_name(b["name"].as_str().unwrap_or("?")).to_owned(),
                        input: b["input"].clone(),
                    }),
                    _ => {}
                }
            }
        }
        Some("user") => {
            for b in blocks.iter().filter(|b| b["type"] == "tool_result") {
                let output = match &b["content"] {
                    Value::String(s) => s.clone(),
                    Value::Array(a) => a.iter().filter_map(|x| x["text"].as_str()).collect::<Vec<_>>().join("\n"),
                    Value::Null => String::new(),
                    v => v.to_string(),
                };
                out.push(AssistantEvent::ToolReturned {
                    tool_use_id: b["tool_use_id"].as_str().unwrap_or_default().to_owned(),
                    confirm: confirm_request(&output),
                    output: cut(&output, MAX_OUTPUT),
                    is_error: b["is_error"].as_bool().unwrap_or(false),
                });
            }
        }
        _ => {}
    }
    out
}

pub fn tool_name(full: &str) -> &str {
    full.strip_prefix(TOOL_PREFIX).unwrap_or(full)
}

/// A WorkHub tool's `needs_confirmation` answer.
fn confirm_request(output: &str) -> Option<ConfirmRequest> {
    let v: Value = serde_json::from_str(output.trim()).ok()?;
    (v["needs_confirmation"] == true).then(|| ConfirmRequest { action: v["action"].as_str().unwrap_or_default().to_owned() })
}

fn cut(s: &str, max: usize) -> String {
    match s.char_indices().nth(max) {
        None => s.to_owned(),
        Some((i, _)) => format!("{}… (+{} chars)", &s[..i], s[i..].chars().count()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn assistant_message_gives_text_and_tool_calls() {
        let msg = json!({"type": "assistant", "message": {"content": [
            {"type": "thinking", "thinking": "hmm"},
            {"type": "text", "text": " Let me look. "},
            {"type": "text", "text": "  "},
            {"type": "tool_use", "id": "tu1", "name": "mcp__workhub__get_task", "input": {"task": "01a2"}},
        ]}});
        assert_eq!(
            events(&msg),
            vec![
                AssistantEvent::AssistantReplied { text: "Let me look.".into() },
                AssistantEvent::ToolCalled { tool_use_id: "tu1".into(), tool: "get_task".into(), input: json!({"task": "01a2"}) },
            ]
        );
    }

    #[test]
    fn tool_results_carry_confirmation_requests() {
        let ask = json!({"needs_confirmation": true, "action": "Cancel task 'x'", "confirm_token": "1.ab"}).to_string();
        let msg = json!({"type": "user", "message": {"content": [
            {"type": "tool_result", "tool_use_id": "tu1", "content": [{"type": "text", "text": ask}]},
            {"type": "tool_result", "tool_use_id": "tu2", "content": "boom", "is_error": true},
        ]}});
        let ev = events(&msg);
        assert!(matches!(&ev[0], AssistantEvent::ToolReturned { confirm: Some(c), is_error: false, .. } if c.action == "Cancel task 'x'"));
        assert!(matches!(&ev[1], AssistantEvent::ToolReturned { confirm: None, is_error: true, output, .. } if output == "boom"));
        assert!(events(&json!({"type": "result"})).is_empty());
    }

    #[test]
    fn long_outputs_are_cut() {
        let long = "x".repeat(MAX_OUTPUT + 10);
        let msg = json!({"type": "user", "message": {"content": [{"type": "tool_result", "tool_use_id": "t", "content": long}]}});
        let AssistantEvent::ToolReturned { output, .. } = &events(&msg)[0] else { panic!() };
        assert!(output.ends_with("… (+10 chars)"));
    }
}

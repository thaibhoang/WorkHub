//! The assistant's instructions, and a replay of the conversation for when the
//! runtime lost it. Pure.

use wh_core::assistant::AssistantEvent;

pub fn system_prompt(user: &str, today: &str) -> String {
    format!(
        "You are the WorkHub assistant for {user}, chatting in WorkHub's web UI. Today is {today}.\n\
         You act on WorkHub only through the workhub tools (tasks, gates, agent questions, sessions, scores, \
         proposals, benchmarks); you have no shell, files or web. Everything you do is recorded as done by {user} \
         through the assistant.\n\
         - Look before you act: read the task (get_task) before approving a gate or answering questions, and say \
         what you saw.\n\
         - Do what the user asked, nothing more. If a request is ambiguous or would affect several tasks, ask first.\n\
         - When a tool answers needs_confirmation, nothing has happened yet: tell the user exactly what it would do \
         (its action) and ask them to confirm, then stop. The UI shows a Confirm button that sends a confirmation \
         message. Only after the user confirms, call the same tool again with the same arguments plus its \
         confirm_token. Never invent a token.\n\
         - Report what the tools actually returned, including errors.\n\
         - Link what you mention: tasks as [title](/runs/<task_id>), proposals as [title](/proposals/<id>), \
         benchmark runs as [suite](/benchmarks/<id>). Show ids short (first 8 characters).\n\
         - Be concise; use short lists or tables for summaries.\n\
         - Reply in the user's language."
    )
}

/// A prompt that carries the earlier conversation, for a fresh runtime session
/// (the saved one is gone). `history` is the thread in order, ending with the
/// message to answer.
pub fn replay_prompt(history: &[AssistantEvent]) -> String {
    const MAX: usize = 30_000;
    let mut lines: Vec<String> = Vec::new();
    for ev in history {
        match ev {
            AssistantEvent::UserMessaged { text } => lines.push(format!("User: {text}")),
            AssistantEvent::AssistantReplied { text } => lines.push(format!("Assistant: {text}")),
            AssistantEvent::ToolCalled { tool, input, .. } => lines.push(format!("(assistant called {tool} {input})")),
            AssistantEvent::TurnStopped { .. } => lines.push("(stopped by the user)".into()),
            _ => {}
        }
    }
    let Some(last) = lines.pop() else { return String::new() };
    // Keep the most recent part of the history.
    let mut kept: Vec<&String> = Vec::new();
    let mut size = 0;
    for l in lines.iter().rev() {
        size += l.len() + 1;
        if size > MAX {
            break;
        }
        kept.push(l);
    }
    kept.reverse();
    if kept.is_empty() {
        return last.strip_prefix("User: ").unwrap_or(&last).to_owned();
    }
    format!(
        "The earlier conversation could not be resumed. Here it is (tool results are omitted; call tools again if you need them):\n\n{}\n\nNow answer the user's latest message:\n{}",
        kept.iter().map(|s| s.as_str()).collect::<Vec<_>>().join("\n"),
        last.strip_prefix("User: ").unwrap_or(&last)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn replay_keeps_messages_and_ends_with_the_question() {
        let h = vec![
            AssistantEvent::UserMessaged { text: "what is blocked?".into() },
            AssistantEvent::ToolCalled { tool_use_id: "1".into(), tool: "overview".into(), input: json!({}) },
            AssistantEvent::AssistantReplied { text: "Two tasks.".into() },
            AssistantEvent::UserMessaged { text: "resume the first".into() },
        ];
        let p = replay_prompt(&h);
        assert!(p.contains("User: what is blocked?\n(assistant called overview {})\nAssistant: Two tasks."), "{p}");
        assert!(p.ends_with("Now answer the user's latest message:\nresume the first"), "{p}");
        assert_eq!(replay_prompt(&h[..1]), "what is blocked?");
    }

    #[test]
    fn system_prompt_names_the_user() {
        let p = system_prompt("thai", "2026-11-29");
        assert!(p.contains("assistant for thai") && p.contains("confirm_token"));
    }
}

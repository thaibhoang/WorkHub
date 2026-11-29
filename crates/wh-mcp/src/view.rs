//! Shapes API responses into something small enough for a model's context. Pure.

use serde_json::{Map, Value, json};

/// Cut long strings (keeping the start) and long arrays (keeping the end, the most
/// recent part of logs and timelines), recursively.
pub fn compact(v: Value, max_str: usize, max_items: usize) -> Value {
    match v {
        Value::String(s) => Value::String(cut(&s, max_str)),
        Value::Array(a) => {
            let skipped = a.len().saturating_sub(max_items);
            let mut out: Vec<Value> = Vec::with_capacity(a.len().min(max_items) + 1);
            if skipped > 0 {
                out.push(Value::String(format!("… {skipped} earlier item(s) omitted")));
            }
            out.extend(a.into_iter().skip(skipped).map(|x| compact(x, max_str, max_items)));
            Value::Array(out)
        }
        Value::Object(m) => Value::Object(m.into_iter().map(|(k, x)| (k, compact(x, max_str, max_items))).collect()),
        v => v,
    }
}

pub fn cut(s: &str, max: usize) -> String {
    match s.char_indices().nth(max) {
        None => s.to_owned(),
        Some((i, _)) => format!("{}… (+{} chars)", &s[..i], s[i..].chars().count()),
    }
}

/// Keep only `keys` of an object (missing and null ones dropped).
pub fn pick(v: &Value, keys: &[&str]) -> Value {
    let mut m = Map::new();
    for k in keys {
        if let Some(x) = v.get(*k).filter(|x| !x.is_null()) {
            m.insert((*k).to_owned(), x.clone());
        }
    }
    Value::Object(m)
}

pub const TASK_ROW: &[&str] = &[
    "task_id", "title", "status", "current_stage", "blocked_reason", "factory", "parent_id", "autopilot",
    "sessions", "cost_usd", "rework_loops", "pr_url", "pr_state", "external_ref", "created_at", "updated_at",
];

pub const SESSION_ROW: &[&str] = &[
    "session_id", "task_id", "agent", "stage", "status", "model", "failure_class", "failure_message",
    "cost_usd", "duration_ms", "num_turns", "tool_calls", "tool_errors", "attempt", "stage_outcome", "dispatched_at",
];

pub const PROPOSAL_ROW: &[&str] = &[
    "proposal_id", "factory", "status", "trigger", "focus", "title", "rationale", "expected_impact", "files",
    "requested_by", "requested_at", "decided_by", "decision_comment", "rolled_out_version", "message", "cost_usd",
];

pub const BENCH_ROW: &[&str] = &[
    "run_id", "suite", "git_ref", "proposal_id", "label", "status", "planned", "cases_done", "passed",
    "pass_rate", "cost_usd", "requested_at", "finished_at", "message",
];

/// Tasks as an indented tree (`root`: only that task's subtree).
pub fn tree(rows: &[Value], root: Option<&str>) -> String {
    let id = |r: &Value| r["task_id"].as_str().unwrap_or_default().to_owned();
    let known: std::collections::HashSet<String> = rows.iter().map(id).collect();
    let mut out = String::new();
    fn walk(rows: &[Value], of: Option<&str>, depth: usize, out: &mut String, known: &std::collections::HashSet<String>) {
        for r in rows {
            let p = r["parent_id"].as_str();
            // Orphans (parent not listed) show at the top level.
            let at_top = p.is_none() || !known.contains(p.unwrap_or_default());
            let matches = match of {
                None => at_top,
                Some(o) => p == Some(o),
            };
            if !matches {
                continue;
            }
            let id = r["task_id"].as_str().unwrap_or_default();
            let stage = r["current_stage"].as_str().map(|s| format!(" @{s}")).unwrap_or_default();
            out.push_str(&format!(
                "{}- [{}{}] {} ({})\n",
                "  ".repeat(depth),
                r["status"].as_str().unwrap_or("?"),
                stage,
                r["title"].as_str().unwrap_or_default(),
                id.get(..8).unwrap_or(id),
            ));
            if depth < 32 {
                walk(rows, Some(id), depth + 1, out, known);
            }
        }
    }
    match root {
        None => walk(rows, None, 0, &mut out, &known),
        Some(r) => {
            let sub: Vec<Value> = rows.iter().filter(|x| id(x) == r).cloned().collect();
            for s in &sub {
                let mut top = s.clone();
                top["parent_id"] = Value::Null;
                walk(&[top], None, 0, &mut out, &known);
                walk(rows, Some(r), 1, &mut out, &known);
            }
        }
    }
    if out.is_empty() { "(no tasks)".into() } else { out }
}

/// One line per step of a Claude Code stream-json transcript, last `tail` steps.
pub fn transcript(lines: &[Value], tail: usize, max_str: usize) -> Vec<String> {
    let mut steps = Vec::new();
    for l in lines {
        let content = l["message"]["content"].as_array();
        match l["type"].as_str() {
            Some("assistant") => {
                for c in content.into_iter().flatten() {
                    match c["type"].as_str() {
                        Some("text") => steps.push(format!("assistant: {}", cut(c["text"].as_str().unwrap_or_default(), max_str))),
                        Some("tool_use") => steps.push(format!(
                            "tool_use {}: {}",
                            c["name"].as_str().unwrap_or("?"),
                            cut(&c["input"].to_string(), max_str)
                        )),
                        _ => {}
                    }
                }
            }
            Some("user") => {
                for c in content.into_iter().flatten().filter(|c| c["type"] == "tool_result") {
                    let text = match &c["content"] {
                        Value::String(s) => s.clone(),
                        Value::Array(a) => a.iter().filter_map(|x| x["text"].as_str()).collect::<Vec<_>>().join("\n"),
                        v => v.to_string(),
                    };
                    let tag = if c["is_error"] == json!(true) { "tool_error" } else { "tool_result" };
                    steps.push(format!("{tag}: {}", cut(&text, max_str)));
                }
            }
            Some("result") => steps.push(format!(
                "result ({}, ${}): {}",
                l["subtype"].as_str().unwrap_or("?"),
                l["total_cost_usd"].as_f64().map(|c| format!("{c:.3}")).unwrap_or_else(|| "?".into()),
                cut(l["result"].as_str().unwrap_or_default(), max_str)
            )),
            _ => {}
        }
    }
    let skip = steps.len().saturating_sub(tail);
    let mut out: Vec<String> = Vec::new();
    if skip > 0 {
        out.push(format!("… {skip} earlier step(s) omitted"));
    }
    out.extend(steps.into_iter().skip(skip));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compact_cuts_strings_and_keeps_recent_items() {
        let v = compact(json!({"s": "abcdef", "a": [1, 2, 3, 4]}), 3, 2);
        assert_eq!(v["s"], "abc… (+3 chars)");
        assert_eq!(v["a"], json!(["… 2 earlier item(s) omitted", 3, 4]));
    }

    #[test]
    fn tree_nests_children_and_shows_orphans_at_top() {
        let rows = vec![
            json!({"task_id": "aaaaaaaa-1", "title": "root", "status": "running", "current_stage": "spec"}),
            json!({"task_id": "bbbbbbbb-2", "title": "child", "status": "draft", "parent_id": "aaaaaaaa-1"}),
            json!({"task_id": "cccccccc-3", "title": "orphan", "status": "done", "parent_id": "zzz"}),
        ];
        let t = tree(&rows, None);
        assert_eq!(t, "- [running @spec] root (aaaaaaaa)\n  - [draft] child (bbbbbbbb)\n- [done] orphan (cccccccc)\n");
        assert_eq!(tree(&rows, Some("aaaaaaaa-1")), "- [running @spec] root (aaaaaaaa)\n  - [draft] child (bbbbbbbb)\n");
    }

    #[test]
    fn transcript_lists_steps() {
        let lines = vec![
            json!({"type": "system"}),
            json!({"type": "assistant", "message": {"content": [{"type": "text", "text": "hi"}, {"type": "tool_use", "name": "Bash", "input": {"command": "ls"}}]}}),
            json!({"type": "user", "message": {"content": [{"type": "tool_result", "content": "a\nb", "is_error": false}]}}),
            json!({"type": "result", "subtype": "success", "total_cost_usd": 0.5, "result": "done"}),
        ];
        assert_eq!(
            transcript(&lines, 3, 100),
            vec![
                "… 1 earlier step(s) omitted".to_owned(),
                r#"tool_use Bash: {"command":"ls"}"#.to_owned(),
                "tool_result: a\nb".to_owned(),
                "result (success, $0.500): done".to_owned(),
            ]
        );
    }
}

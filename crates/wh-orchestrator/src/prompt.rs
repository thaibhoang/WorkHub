//! Pure parts of the orchestrator: what it is told about the orchestrated task and
//! its subtasks, and turning its answer into a validated decision. No I/O.

use std::collections::HashSet;

use serde_json::Value;
use wh_core::TaskId;

const MAX_BODY: usize = 8_000;
const MAX_SUB_BODY: usize = 1_500;
const MAX_SUMMARY: usize = 1_500;
const MAX_REASON: usize = 1_500;

/// One direct subtask of the orchestrated task.
#[derive(Debug, Clone, Default)]
pub struct Subtask {
    pub id: TaskId,
    pub title: String,
    pub body: Option<String>,
    /// `draft`, `open`, `running`, `awaiting_gate`, `awaiting_input`, `blocked`,
    /// `shipped`, `done` or `cancelled`.
    pub status: String,
    pub stage: Option<String>,
    pub blocked_reason: Option<String>,
    /// Latest stage output.
    pub last_summary: Option<String>,
    pub pr_url: Option<String>,
    pub merged: bool,
    /// Has subtasks of its own (started as an orchestrated task).
    pub has_children: bool,
    /// Times this orchestrator resumed it.
    pub resumes: u32,
    /// Driven by no pipeline: it cannot run.
    pub no_factory: bool,
}

impl Subtask {
    /// Work is underway (an agent runs, or its PR waits to merge).
    fn active(&self) -> bool {
        matches!(self.status.as_str(), "open" | "running" | "awaiting_gate" | "awaiting_input" | "shipped")
    }

    fn finished(&self) -> bool {
        matches!(self.status.as_str(), "done" | "cancelled")
    }

    fn short(&self) -> String {
        short_id(self.id)
    }
}

/// Everything the orchestrator sees.
#[derive(Debug, Clone, Default)]
pub struct Context {
    pub title: String,
    pub body: Option<String>,
    /// The plan the previous round left for this one.
    pub plan: Option<String>,
    /// This round (1-based) and the limit.
    pub round: u32,
    pub max_rounds: u32,
    /// What triggered this round, in words.
    pub trigger: String,
    pub subtasks: Vec<Subtask>,
    pub max_running: u32,
    /// How many more subtasks it may create.
    pub subtasks_left: u32,
    pub max_resumes: u32,
    /// Where new subtask branches start (e.g. `origin/main`), for the prompt.
    pub base: String,
    /// Merges pull requests by itself (else a human merges them).
    pub auto_merge: bool,
    /// Factory-specific policy (`orchestrator.prompt`).
    pub guidelines: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewSubtask {
    pub title: String,
    pub body: String,
    pub start: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Continue,
    Done,
    Blocked(String),
}

impl Outcome {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Continue => "continue",
            Self::Done => "done",
            Self::Blocked(_) => "blocked",
        }
    }
}

/// A validated decision: everything in it can be applied as is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Decision {
    pub summary: String,
    pub plan: String,
    pub create: Vec<NewSubtask>,
    pub start: Vec<TaskId>,
    pub resume: Vec<(TaskId, String)>,
    pub cancel: Vec<(TaskId, String)>,
    pub outcome: Outcome,
    /// What validation dropped or changed, appended to the summary.
    pub notes: Vec<String>,
}

impl Decision {
    /// The summary recorded on the task, with validation notes.
    pub fn full_summary(&self) -> String {
        let mut s = self.summary.trim().to_owned();
        if !self.notes.is_empty() {
            s.push_str("\n\nWorkHub adjusted the decision:\n");
            for n in &self.notes {
                s.push_str(&format!("- {n}\n"));
            }
        }
        s
    }
}

pub fn build_prompt(ctx: &Context) -> String {
    let mut p = String::from(
        "You are the orchestrator of a software factory. A large task was handed to you and must be finished \
         without a human. You do not write code yourself: you split the task into subtasks, and each subtask runs \
         through the factory's agent pipeline (spec, implement, review), becomes a pull request and is merged. \
         Each round you see the state of every subtask and decide what happens next. You may read the repository \
         (it is checked out at the latest merged code) to plan well, but change nothing.\n\n\
         # How subtasks run\n\n\
         - A started subtask runs in autopilot: an independent agent approves its gates and answers its questions.\n",
    );
    p.push_str(&format!(
        "- A subtask's branch is created from `{}` when its first stage starts, so it sees everything merged \
         before that moment. Start a subtask only when every subtask it depends on is `done` (merged); \
         independent subtasks may run in parallel.\n",
        ctx.base
    ));
    if ctx.auto_merge {
        p.push_str("- Its pull request is merged automatically once CI passes; the subtask is then `done`.\n");
    } else {
        p.push_str("- Its pull request is merged by a human; the subtask is then `done`.\n");
    }
    p.push_str(&format!(
        "- At most {} subtasks may be underway at once (open, running, at a gate, waiting for input, or with an \
         open pull request). You are called again whenever a subtask is merged, finishes, is blocked or cancelled.\n\n",
        ctx.max_running
    ));
    p.push_str(
        "# Rules\n\n\
         - Subtasks are small and coherent: one reviewable pull request each, which builds and passes the tests on \
         its own. Prefer a sequence of safe steps (data model, then backend, then UI...) over one big change.\n\
         - A subtask's body is all its agents get: state the goal, the scope (what not to touch), acceptance criteria, \
         and which merged subtasks it builds on. Write it in the language of the task.\n\
         - Never duplicate a subtask that exists. Existing draft subtasks were written by the task owner: use them, \
         and create only what is missing for the task to be complete.\n\
         - A blocked subtask: read the reason. If an agent can fix it, resume it with concrete guidance. If it cannot \
         (obsolete, wrong approach), cancel it and create a better one. If only a human can unblock it (credentials, \
         an external decision), block the whole task with a clear reason.\n\
         - When everything the task asks for is merged, check the task is really complete, then answer `done`. If \
         something is missing, create the subtasks for it instead.\n\
         - Never stall: if you neither start, resume nor create-and-start anything and no subtask is underway, \
         the task is blocked for a human.\n",
    );
    if let Some(g) = ctx.guidelines.as_deref().filter(|g| !g.trim().is_empty()) {
        p.push_str(&format!("\n# Policy of this factory\n\n{}\n", g.trim()));
    }
    p.push_str(&format!("\n# The task\n\nTitle: {}\n", ctx.title));
    if let Some(b) = ctx.body.as_deref().filter(|b| !b.trim().is_empty()) {
        p.push_str(&format!("\n{}\n", head(b.trim(), MAX_BODY)));
    }
    p.push_str(&format!("\n# Round {} of at most {}\n\nTrigger: {}\n", ctx.round, ctx.max_rounds, ctx.trigger));
    if let Some(plan) = ctx.plan.as_deref().filter(|p| !p.trim().is_empty()) {
        p.push_str(&format!("\nYour plan from the previous round:\n{}\n", plan.trim()));
    }
    p.push_str("\n# Subtasks\n");
    if ctx.subtasks.is_empty() {
        p.push_str("\n(none yet: plan them)\n");
    }
    for s in &ctx.subtasks {
        p.push_str(&format!("\n## [{}] {}\n\nstatus: {}", s.short(), s.title, s.status));
        if let Some(st) = &s.stage {
            p.push_str(&format!(" (stage {st})"));
        }
        if s.merged {
            p.push_str(", pull request merged");
        } else if let Some(u) = &s.pr_url {
            p.push_str(&format!(", pull request {u}"));
        }
        if s.has_children {
            p.push_str(", has its own subtasks (runs as an orchestrated task)");
        }
        if s.no_factory {
            p.push_str(", NO PIPELINE (cannot be started; cancel or ignore it)");
        }
        if s.resumes > 0 {
            p.push_str(&format!(", resumed by you {} of {} times", s.resumes, ctx.max_resumes));
        }
        p.push('\n');
        if let Some(b) = s.body.as_deref().filter(|b| !b.trim().is_empty()) {
            p.push_str(&format!("\n{}\n", head(b.trim(), MAX_SUB_BODY)));
        }
        if let Some(r) = &s.blocked_reason {
            p.push_str(&format!("\nBlocked because: {}\n", head(r.trim(), MAX_REASON)));
        }
        if let Some(sum) = s.last_summary.as_deref().filter(|t| !t.trim().is_empty()) {
            p.push_str(&format!("\nLatest stage output:\n{}\n", head(sum.trim(), MAX_SUMMARY)));
        }
    }
    p.push_str(&format!(
        "\n# Answer format\n\nYou may create at most {} more subtasks. Refer to subtasks by the id in brackets. Think, \
         then end your answer with exactly one JSON object on its own line:\n\
         {{\"summary\": \"<what you decided this round and why, for the task owner>\", \
         \"plan\": \"<the remaining subtasks in order with their dependencies, for your next round>\", \
         \"create\": [{{\"title\": \"...\", \"body\": \"...\", \"start\": true}}], \
         \"start\": [\"<id>\"], \
         \"resume\": [{{\"task\": \"<id>\", \"comment\": \"<guidance for its agents>\"}}], \
         \"cancel\": [{{\"task\": \"<id>\", \"reason\": \"...\"}}], \
         \"outcome\": \"continue\" | \"done\" | \"blocked\", \
         \"reason\": \"<why a human is needed, only with blocked>\"}}\n\
         `create` with `start: false` makes a draft to start in a later round. Lists may be empty.\n",
        ctx.subtasks_left
    ));
    p
}

/// Parse the orchestrator's answer and check it against `ctx`. Items that cannot be
/// applied are dropped with a note; a reply without the JSON object is an error.
pub fn parse_decision(text: &str, ctx: &Context) -> Result<Decision, String> {
    let v = last_object_with(text, "outcome").ok_or("answer has no JSON object with an \"outcome\"")?;
    let mut notes = Vec::new();
    let summary = str_field(&v, "summary").unwrap_or_else(|| "(no summary)".into());
    let plan = str_field(&v, "plan").unwrap_or_default();
    let by_id = |raw: &str, notes: &mut Vec<String>| -> Option<&Subtask> {
        let raw = raw.trim().trim_matches(|c| c == '[' || c == ']').replace('-', "").to_ascii_lowercase();
        // UUIDv7s start with a timestamp: the random tail tells subtasks apart.
        let matches: Vec<&Subtask> = if raw.len() >= 6 {
            ctx.subtasks.iter().filter(|s| s.id.0.simple().to_string().ends_with(&raw)).collect()
        } else {
            Vec::new()
        };
        match matches[..] {
            [s] => Some(s),
            [] => {
                notes.push(format!("ignored unknown subtask id '{raw}'"));
                None
            }
            _ => {
                notes.push(format!("ignored ambiguous subtask id '{raw}'"));
                None
            }
        }
    };
    let mut touched = HashSet::new();

    let mut cancel = Vec::new();
    for item in list(&v, "cancel") {
        let Some(s) = str_field(item, "task").and_then(|id| by_id(&id, &mut notes)) else { continue };
        if s.finished() {
            notes.push(format!("[{}] is already {}: not cancelled", s.short(), s.status));
        } else if touched.insert(s.id) {
            cancel.push((s.id, str_field(item, "reason").unwrap_or_else(|| "cancelled by the orchestrator".into())));
        }
    }

    let mut resume = Vec::new();
    for item in list(&v, "resume") {
        let Some(s) = str_field(item, "task").and_then(|id| by_id(&id, &mut notes)) else { continue };
        let comment = str_field(item, "comment");
        if s.status != "blocked" {
            notes.push(format!("[{}] is {}, not blocked: not resumed", s.short(), s.status));
        } else if s.resumes >= ctx.max_resumes {
            notes.push(format!("[{}] was already resumed {} times: not resumed again", s.short(), s.resumes));
        } else if comment.is_none() {
            notes.push(format!("[{}] not resumed: no guidance given", s.short()));
        } else if touched.insert(s.id) {
            resume.push((s.id, comment.unwrap_or_default()));
        }
    }

    let active = ctx.subtasks.iter().filter(|s| s.active() && !touched.contains(&s.id)).count() as u32;
    let mut slots = ctx.max_running.saturating_sub(active + resume.len() as u32);

    let mut start = Vec::new();
    for item in list(&v, "start") {
        let Some(s) = item.as_str().map(str::to_owned).or_else(|| str_field(item, "task")).and_then(|id| by_id(&id, &mut notes))
        else {
            continue;
        };
        if s.status != "draft" {
            notes.push(format!("[{}] is {}, not a draft: not started", s.short(), s.status));
        } else if s.no_factory {
            notes.push(format!("[{}] has no pipeline: not started", s.short()));
        } else if touched.contains(&s.id) {
            // Listed twice.
        } else if slots == 0 {
            notes.push(format!("[{}] not started: {} subtasks are already underway", s.short(), ctx.max_running));
        } else {
            touched.insert(s.id);
            slots -= 1;
            start.push(s.id);
        }
    }

    let mut create = Vec::new();
    for item in list(&v, "create") {
        let Some(title) = str_field(item, "title") else {
            notes.push("ignored a new subtask without a title".into());
            continue;
        };
        if create.len() as u32 >= ctx.subtasks_left {
            notes.push(format!("not created (subtask limit reached): {title}"));
            continue;
        }
        let mut want = item["start"].as_bool().unwrap_or(true);
        if want && slots == 0 {
            notes.push(format!("created as a draft (too many subtasks underway): {title}"));
            want = false;
        }
        if want {
            slots -= 1;
        }
        let body = str_field(item, "body").unwrap_or_else(|| title.clone());
        create.push(NewSubtask { title, body, start: want });
    }

    let underway = active + resume.len() as u32 + start.len() as u32 + create.iter().filter(|c| c.start).count() as u32;
    let outcome = match v["outcome"].as_str().map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        Some("done") => {
            let open: Vec<String> = ctx
                .subtasks
                .iter()
                .filter(|s| !s.finished() && !cancel.iter().any(|(id, _)| *id == s.id))
                .map(Subtask::short)
                .collect();
            if open.is_empty() && create.is_empty() {
                Outcome::Done
            } else {
                let which = if open.is_empty() { "just created".to_owned() } else { open.join(", ") };
                notes.push(format!("not done yet: subtasks {which} are not finished"));
                Outcome::Continue
            }
        }
        Some("blocked") => Outcome::Blocked(str_field(&v, "reason").unwrap_or_else(|| summary.clone())),
        Some("continue") => Outcome::Continue,
        other => return Err(format!("outcome must be continue, done or blocked, got {other:?}")),
    };
    let outcome = match outcome {
        Outcome::Continue if underway == 0 => {
            let drafts = ctx.subtasks.iter().filter(|s| s.status == "draft").count() + create.len();
            Outcome::Blocked(format!(
                "the orchestrator left nothing underway and did not finish ({drafts} draft subtask(s) waiting); \
                 resume the task with guidance"
            ))
        }
        o => o,
    };
    Ok(Decision { summary, plan, create, start, resume, cancel, outcome, notes })
}

/// How the prompt names a subtask: the random tail of its id (as in its branch name).
pub fn short_id(id: TaskId) -> String {
    id.0.simple().to_string()[24..].to_owned()
}

fn list<'a>(v: &'a Value, key: &str) -> impl Iterator<Item = &'a Value> {
    v[key].as_array().into_iter().flatten()
}

fn str_field(v: &Value, key: &str) -> Option<String> {
    v.get(key)?.as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned)
}

fn head(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_owned();
    }
    let cut: String = s.chars().take(max).collect();
    format!("{cut}\n…")
}

/// The last top-level JSON object in `text` that has `key`.
fn last_object_with(text: &str, key: &str) -> Option<Value> {
    let mut found = None;
    let mut i = 0;
    while i < text.len() {
        if text.as_bytes()[i] == b'{' {
            let mut de = serde_json::Deserializer::from_str(&text[i..]).into_iter::<Value>();
            if let Some(Ok(v)) = de.next() {
                let len = de.byte_offset();
                if v.get(key).is_some() {
                    found = Some(v);
                }
                i += len.max(1);
                continue;
            }
        }
        i += 1;
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sub(status: &str, title: &str) -> Subtask {
        Subtask { id: TaskId::new(), title: title.into(), status: status.into(), ..Default::default() }
    }

    fn ctx(subtasks: Vec<Subtask>) -> Context {
        Context {
            title: "Big feature".into(),
            body: Some("Do A, B and C".into()),
            round: 1,
            max_rounds: 10,
            trigger: "the task was started".into(),
            subtasks,
            max_running: 2,
            subtasks_left: 3,
            max_resumes: 1,
            base: "origin/main".into(),
            auto_merge: true,
            ..Default::default()
        }
    }

    fn short(s: &Subtask) -> String {
        short_id(s.id)
    }

    #[test]
    fn prompt_lists_the_task_subtasks_plan_and_limits() {
        let mut a = sub("blocked", "Schema");
        a.blocked_reason = Some("tests fail".into());
        a.resumes = 1;
        let mut c = ctx(vec![a.clone(), sub("draft", "API")]);
        c.plan = Some("schema, then API".into());
        c.guidelines = Some("POLICY X".into());
        let p = build_prompt(&c);
        for needle in [
            "Big feature",
            "Do A, B and C",
            &format!("[{}] Schema", short(&a)),
            "Blocked because: tests fail",
            "resumed by you 1 of 1 times",
            "schema, then API",
            "POLICY X",
            "`origin/main`",
            "At most 2 subtasks",
            "at most 3 more subtasks",
            "merged automatically",
        ] {
            assert!(p.contains(needle), "missing {needle:?} in:\n{p}");
        }
    }

    #[test]
    fn decision_is_validated_against_the_subtasks() {
        let (draft, draft2, running, blocked, done) =
            (sub("draft", "d"), sub("draft", "d2"), sub("running", "r"), sub("blocked", "b"), sub("done", "x"));
        let c = ctx(vec![draft.clone(), draft2.clone(), running.clone(), blocked.clone(), done.clone()]);
        let answer = format!(
            "thinking... {{not json}}\n{}",
            serde_json::json!({
                "summary": "go", "plan": "d then d2",
                "start": [short(&draft), short(&draft2), short(&done), "zzzz"],
                "resume": [{"task": short(&blocked), "comment": "fix the test"}],
                "cancel": [{"task": short(&done), "reason": "x"}],
                "create": [{"title": "New", "body": "do it"}],
                "outcome": "continue"
            })
        );
        let d = parse_decision(&answer, &c).unwrap();
        // One running + one resumed fill both slots: nothing starts, the new one is a draft.
        assert_eq!(d.resume, vec![(blocked.id, "fix the test".into())]);
        assert!(d.start.is_empty(), "{d:?}");
        assert_eq!(d.create, vec![NewSubtask { title: "New".into(), body: "do it".into(), start: false }]);
        assert!(d.cancel.is_empty());
        assert_eq!((d.outcome.clone(), d.plan.as_str()), (Outcome::Continue, "d then d2"));
        let notes = d.notes.join("\n");
        for needle in ["unknown subtask id 'zzzz'", "already done", "not a draft", "already underway", "created as a draft"] {
            assert!(notes.contains(needle), "missing {needle:?} in {notes}");
        }
        assert!(d.full_summary().starts_with("go\n\nWorkHub adjusted"));
    }

    #[test]
    fn starts_within_the_running_limit() {
        let (a, b, cc) = (sub("draft", "a"), sub("draft", "b"), sub("draft", "c"));
        let c = ctx(vec![a.clone(), b.clone(), cc.clone()]);
        let answer = serde_json::json!({"summary": "s", "start": [short(&a), b.id.to_string(), short(&cc)], "outcome": "continue"});
        let d = parse_decision(&answer.to_string(), &c).unwrap();
        assert_eq!(d.start, vec![a.id, b.id]);
    }

    #[test]
    fn done_needs_every_subtask_finished_and_stalls_block() {
        let (done, running) = (sub("done", "a"), sub("running", "b"));
        let all = r#"{"summary": "all merged", "outcome": "done"}"#;
        assert_eq!(parse_decision(all, &ctx(vec![done.clone(), running.clone()])).unwrap().outcome, Outcome::Continue, "b runs");
        assert_eq!(parse_decision(all, &ctx(vec![done.clone()])).unwrap().outcome, Outcome::Done);

        let draft = sub("draft", "later");
        let d = parse_decision(r#"{"summary": "wait", "outcome": "continue"}"#, &ctx(vec![done.clone(), draft])).unwrap();
        assert!(matches!(&d.outcome, Outcome::Blocked(r) if r.contains("nothing underway") && r.contains("1 draft")), "{d:?}");

        let d = parse_decision(r#"{"summary": "s", "outcome": "blocked", "reason": "needs an API key"}"#, &ctx(vec![])).unwrap();
        assert_eq!(d.outcome, Outcome::Blocked("needs an API key".into()));
        assert!(parse_decision("no json", &ctx(vec![])).is_err());
        assert!(parse_decision(r#"{"outcome": "maybe"}"#, &ctx(vec![])).is_err());
    }

    #[test]
    fn resume_respects_the_limit_and_needs_guidance() {
        let mut tired = sub("blocked", "a");
        tired.resumes = 1;
        let fresh = sub("blocked", "b");
        let c = ctx(vec![tired.clone(), fresh.clone()]);
        let answer = serde_json::json!({
            "summary": "s",
            "resume": [{"task": short(&tired), "comment": "again"}, {"task": short(&fresh)}],
            "outcome": "continue"
        });
        let d = parse_decision(&answer.to_string(), &c).unwrap();
        assert!(d.resume.is_empty());
        assert!(matches!(d.outcome, Outcome::Blocked(_)));
        assert!(d.notes.iter().any(|n| n.contains("already resumed")) && d.notes.iter().any(|n| n.contains("no guidance")));
    }
}

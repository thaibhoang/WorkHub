use wh_core::{
    format_answers,
    task::{Exchange, StageOutcome, TaskState},
};
use wh_factory::{Agent, Stage};

/// Assemble the prompt for a stage: the agent's role prompt, the task, what
/// earlier stages produced, any feedback to address, and the output contract.
/// `dialogue` is only given when the stage restarts after losing its paused session.
pub fn build_prompt(
    agent: &Agent,
    stage: &Stage,
    state: &TaskState,
    feedback: Option<&str>,
    dialogue: &[Exchange],
) -> String {
    let mut p = String::new();
    p.push_str(agent.prompt.trim());
    p.push_str("\n\n## Task\n\n");
    p.push_str(&format!("**{}**\n", state.title));
    if let Some(body) = state.body.as_deref().filter(|b| *b != state.title) {
        p.push_str(&format!("\n{body}\n"));
    }

    let previous: Vec<_> = state.results.iter().filter(|r| r.summary.is_some()).collect();
    if !previous.is_empty() {
        p.push_str("\n## Earlier stages (oldest first)\n");
        for r in previous {
            let tag = match r.outcome {
                StageOutcome::Succeeded => "",
                StageOutcome::Rejected => " — REJECTED",
                StageOutcome::Failed => " — FAILED",
                StageOutcome::Skipped => " — skipped",
            };
            p.push_str(&format!("\n### {}{tag}\n\n{}\n", r.stage, r.summary.as_deref().unwrap_or("").trim()));
        }
    }

    if let Some(fb) = feedback {
        p.push_str("\n## Feedback you must address\n\nThis stage is being re-run. Fix every point below:\n\n");
        p.push_str(fb.trim());
        p.push('\n');
    }

    if !dialogue.is_empty() {
        p.push_str(
            "\n## Questions already answered\n\nThe previous session of this stage was lost, together with its \
             uncommitted changes. These questions are already answered: do not ask them again.\n",
        );
        for exchange in dialogue {
            p.push_str(&format!("\n{}\n", format_answers(&exchange.questions, &exchange.answers)));
        }
    }

    p.push_str(&format!(
        "\n## Rules\n\n- You are the `{}` stage. Work in the current directory, on the current git branch.\n\
         - Do not create branches, push, or open PRs. WorkHub commits your changes when you finish.\n\
         - End with a concise summary of what you did; later stages only see that summary and the code.\n",
        stage.id
    ));
    if stage.requires_verdict() {
        p.push_str(
            "- Your final message MUST end with exactly one line: `VERDICT: APPROVE` or `VERDICT: REJECT`. \
             When rejecting, list each concrete problem above that line.\n",
        );
    }
    p
}

#[cfg(test)]
mod tests {
    use wh_core::{Answer, Question};
    use wh_factory::Factory;

    use super::*;

    #[test]
    fn prompt_lists_answered_questions_only_with_a_dialogue() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.md"), "ROLE").unwrap();
        let yaml = "name: t\nrepo: .\nstages: [{ id: impl, agent: a }]\nagents: { a: { prompt: a.md } }\n";
        std::fs::write(dir.path().join("factory.yaml"), yaml).unwrap();
        let f = Factory::load(&dir.path().join("factory.yaml")).unwrap();
        let (stage, state) = (f.first_stage(), TaskState::default());
        let prompt = |dialogue: &[Exchange]| build_prompt(f.agent(stage), stage, &state, None, dialogue);

        assert!(!prompt(&[]).contains("Questions already answered"));
        let exchange = Exchange {
            questions: vec![Question { text: "Which?".into(), options: vec![] }],
            answers: vec![Answer { option: None, text: Some("A".into()) }],
            user: "u".into(),
        };
        let p = prompt(&[exchange]);
        let section = p.find("## Questions already answered").unwrap();
        assert!(section < p.find("## Rules").unwrap());
        assert!(p.contains("1. Which?\nAnswer: A") && p.contains("do not ask them again"), "{p}");
    }
}

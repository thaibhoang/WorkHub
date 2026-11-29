//! Roll out an approved improver proposal through a pull request when the
//! factory ships to GitHub, instead of cherry-picking it onto the factory
//! repo's local branch (a commit that is never pushed makes the local branch
//! diverge from the remote, and self-update can no longer fast-forward).

use std::path::Path;

use wh_core::{
    Actor, EventMeta, NewEvent, ProposalId,
    proposal::{ProposalEvent, ProposalStatus},
};
use wh_eventstore::{EventStore, ExpectedVersion};
use wh_factory::Factory;
use wh_improver::commands::{self, CommandError, Result};

use crate::{cli::Gh, ship::push_and_open};

/// What applying a proposal did.
#[derive(Debug, Clone, PartialEq)]
pub enum Applied {
    /// Cherry-picked onto the factory repo (or found already live): the factory loads with this version.
    RolledOut { version: String },
    /// Pushed and a pull request opened (or found); live once merged.
    PrOpened { url: String, created: bool },
}

impl Applied {
    /// One line for the CLI / API.
    pub fn message(&self) -> String {
        match self {
            Self::RolledOut { version } => format!("rolled out as factory version {version}; restart the foreman to use it"),
            Self::PrOpened { url, created } => format!(
                "{} {url}; the change goes live once it is merged and the server runs the new code",
                if *created { "opened" } else { "pull request already open:" }
            ),
        }
    }
}

/// Apply an approved proposal. With `factory` (the factory the proposal belongs
/// to, loaded) having `github:`, its branch is pushed and a PR opened; otherwise,
/// or when `factory` is None, it is cherry-picked (`wh_improver::commands::apply`).
pub async fn apply_proposal(store: &EventStore, factory: Option<&Factory>, gh: &Gh, actor: Actor, id: ProposalId) -> Result<Applied> {
    let s = commands::load(store, id).await?;
    let via_pr = factory.filter(|f| {
        f.github.is_some()
            && f.name == s.factory
            && s.status == ProposalStatus::Approved
            // Already live (merged by hand): let `apply` record the rollout.
            && s.proposed_factory_version.as_deref() != Some(f.version.as_str())
    });
    let Some(f) = via_pr else {
        return commands::apply(store, actor, id).await.map(|version| Applied::RolledOut { version });
    };
    let (Some(repo), Some(branch)) = (&s.factory_repo, &s.branch) else {
        return Err(CommandError::InvalidState("proposal has no branch to push".into()));
    };
    let dir = Path::new(repo);
    if !dir.is_dir() {
        return Err(CommandError::InvalidState(format!(
            "the repo of factory `{}` no longer exists at {}; withdraw the proposal instead",
            s.factory,
            dir.display()
        )));
    }
    let events = store.read_stream(&id.stream_id()).await?;
    let created = events.iter().find_map(|e| match e.decode::<ProposalEvent>() {
        Ok(ev @ ProposalEvent::ProposalCreated { .. }) => Some(ev),
        _ => None,
    });
    let reviewer = events.iter().rev().find_map(|e| match e.decode::<ProposalEvent>() {
        Ok(ProposalEvent::ProposalDecided { approved: true, reviewer, .. }) => Some(reviewer),
        _ => None,
    });
    let title = format!("proposal: {}", s.title.as_deref().unwrap_or("factory change"));
    let body = pr_body(id, &s.factory, s.base_factory_version.as_deref(), created.as_ref(), reviewer.as_deref());
    let o = push_and_open(gh, f, dir, branch, &title, &body)
        .await
        .map_err(|e| CommandError::InvalidState(format!("could not open a pull request for {branch}: {}", e.message)))?;
    if s.pr_url.as_deref() != Some(o.url.as_str()) {
        let ev = ProposalEvent::ProposalPrOpened {
            repo: o.repo,
            pr_number: o.number,
            pr_url: o.url.clone(),
            branch: branch.clone(),
            commit: o.commit,
        };
        let new = NewEvent::from_domain(&ev, EventMeta::new(id.0, actor)).map_err(anyhow::Error::from)?;
        store.append(&id.stream_id(), ExpectedVersion::Exact(s.version), vec![new]).await?;
        wh_metrics::catch_up_all(store).await?;
    }
    Ok(Applied::PrOpened { url: o.url, created: o.created })
}

/// Pull request description: the improver's diagnosis, expected impact and the
/// version change, with a footer pointing back at the proposal.
pub fn pr_body(id: ProposalId, factory: &str, base: Option<&str>, created: Option<&ProposalEvent>, reviewer: Option<&str>) -> String {
    let mut s = String::new();
    if let Some(ProposalEvent::ProposalCreated { rationale, expected_impact, files, proposed_factory_version, .. }) = created {
        s.push_str(rationale.trim());
        s.push_str("\n\n");
        if let Some(i) = expected_impact.as_deref().filter(|i| !i.trim().is_empty()) {
            s.push_str(&format!("**Expected impact:** {}\n\n", i.trim()));
        }
        let base = base.unwrap_or("?");
        s.push_str(&format!("Factory `{factory}`: version `{base}` → `{proposed_factory_version}`.\n"));
        if !files.is_empty() {
            s.push_str(&format!("Files: {}\n", files.iter().map(|f| format!("`{f}`")).collect::<Vec<_>>().join(", ")));
        }
        s.push('\n');
    }
    s.push_str(&format!("---\nProposed by the WorkHub improver · proposal `{id}`"));
    if let Some(r) = reviewer {
        s.push_str(&format!(" · approved by {r}"));
    }
    s.push('\n');
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use wh_core::session::TokenUsage;

    #[test]
    fn body_has_rationale_impact_versions_and_footer() {
        let id = ProposalId::new();
        let created = ProposalEvent::ProposalCreated {
            title: "t".into(),
            rationale: "Reviews of empty diffs waste money.".into(),
            expected_impact: Some("review cost -30%".into()),
            evidence: vec![],
            files: vec!["factory/agents/code-review.md".into()],
            diff: String::new(),
            branch: "wh/proposal/x".into(),
            commit: "abc".into(),
            proposed_factory_version: "new123".into(),
            factory_repo: "/r".into(),
            factory_file: "factory/factory.yaml".into(),
            cost_usd: 0.0,
            usage: TokenUsage::default(),
            duration_ms: 0,
            transcript: None,
        };
        let b = pr_body(id, "workhub-dev", Some("old456"), Some(&created), Some("thai"));
        assert!(b.starts_with("Reviews of empty diffs waste money.\n\n**Expected impact:** review cost -30%"), "{b}");
        assert!(b.contains("version `old456` → `new123`") && b.contains("`factory/agents/code-review.md`"), "{b}");
        assert!(b.ends_with(&format!("proposal `{id}` · approved by thai\n")), "{b}");
        assert!(pr_body(id, "f", None, None, None).starts_with("---\nProposed by the WorkHub improver"));
    }
}

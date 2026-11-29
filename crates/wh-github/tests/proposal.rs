//! Rolling out an approved proposal as a pull request (factory with `github:`),
//! with a fake `gh` script and a bare repo as the remote.

use std::{path::Path, process::Command};

use sqlx::PgPool;
use wh_core::{
    Actor, EventMeta, NewEvent, ProposalId,
    proposal::{ProposalEvent, ProposalStatus},
    session::TokenUsage,
};
use wh_eventstore::{EventStore, ExpectedVersion};
use wh_factory::Factory;
use wh_github::{
    Gh,
    proposal::{Applied, apply_proposal},
};

const FAKE_GH: &str = r#"#!/bin/sh
D="__DIR__"
echo "$*" >> "$D/calls.log"
case "$1 $2" in
  "pr list") cat "$D/pr_list.json" 2>/dev/null || echo '[]' ;;
  "pr create")
    cat > "$D/pr_body.md"
    echo "https://github.com/acme/demo/pull/9"
    echo '[{"number":9,"url":"https://github.com/acme/demo/pull/9"}]' > "$D/pr_list.json" ;;
  *) echo "unexpected: $*" >&2; exit 1 ;;
esac
"#;

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git").arg("-C").arg(dir).args(args).output().unwrap();
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

fn commit(repo: &Path, msg: &str) {
    git(repo, &["add", "."]);
    git(repo, &["-c", "user.email=t@t", "-c", "user.name=t", "commit", "-qm", msg]);
}

#[sqlx::test(migrator = "wh_eventstore::MIGRATOR")]
async fn an_approved_proposal_becomes_a_pull_request(pool: PgPool) {
    let dir = tempfile::tempdir().unwrap();
    let (remote, repo, gh_dir) = (dir.path().join("remote.git"), dir.path().join("repo"), dir.path().join("gh"));
    git(dir.path(), &["init", "-q", "--bare", "-b", "main", remote.to_str().unwrap()]);
    std::fs::create_dir_all(repo.join("factory/agents")).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    std::fs::write(repo.join("factory/agents/implement.md"), "ROLE: implement").unwrap();
    std::fs::write(
        repo.join("factory/factory.yaml"),
        "name: pr-test\nrepo: ..\nbase_ref: main\nstages:\n  - { id: implement, agent: implement }\n\
         agents:\n  implement: { prompt: agents/implement.md }\ngithub: { repo: acme/demo }\n",
    )
    .unwrap();
    commit(&repo, "init");
    git(&repo, &["remote", "add", "origin", remote.to_str().unwrap()]);
    git(&repo, &["push", "-q", "origin", "main"]);
    let factory = Factory::load(&repo.join("factory/factory.yaml")).unwrap();

    // What the improver leaves behind: a commit on wh/proposal/<id>.
    let id = ProposalId::new();
    let branch = format!("wh/proposal/{id}");
    git(&repo, &["switch", "-q", "-c", &branch]);
    std::fs::write(repo.join("factory/agents/implement.md"), "ROLE: implement\nBe brief.").unwrap();
    commit(&repo, "proposal: be brief");
    let sha = git(&repo, &["rev-parse", "HEAD"]);
    git(&repo, &["switch", "-q", "main"]);
    let main_before = git(&repo, &["rev-parse", "main"]);

    std::fs::create_dir_all(&gh_dir).unwrap();
    let script = gh_dir.join("gh");
    std::fs::write(&script, FAKE_GH.replace("__DIR__", gh_dir.to_str().unwrap())).unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let gh = Gh::new(&script);

    let store = EventStore::new(pool.clone());
    let actor = Actor::human("thai");
    let evs = [
        ProposalEvent::ImprovementRequested { factory: "pr-test".into(), trigger: "manual".into(), focus: None },
        ProposalEvent::ImprovementStarted { base_factory_version: factory.version.clone(), window_days: 7, sessions_observed: 3 },
        ProposalEvent::ProposalCreated {
            title: "Be brief".into(),
            rationale: "Agents ramble.".into(),
            expected_impact: None,
            evidence: vec![],
            files: vec!["factory/agents/implement.md".into()],
            diff: String::new(),
            branch: branch.clone(),
            commit: sha.clone(),
            proposed_factory_version: "proposed".into(),
            factory_repo: repo.display().to_string(),
            factory_file: "factory/factory.yaml".into(),
            cost_usd: 0.1,
            usage: TokenUsage::default(),
            duration_ms: 1,
            transcript: None,
        },
        ProposalEvent::ProposalDecided { approved: true, reviewer: "thai".into(), comment: None },
    ];
    let new = evs.iter().map(|e| NewEvent::from_domain(e, EventMeta::new(id.0, actor.clone())).unwrap()).collect();
    store.append(&id.stream_id(), ExpectedVersion::NoStream, new).await.unwrap();

    let applied = apply_proposal(&store, Some(&factory), &gh, actor.clone(), id).await.unwrap();
    assert_eq!(applied, Applied::PrOpened { url: "https://github.com/acme/demo/pull/9".into(), created: true });
    assert_eq!(git(&remote, &["rev-parse", &branch]), sha, "the proposal branch is pushed");
    assert_eq!(git(&repo, &["rev-parse", "main"]), main_before, "nothing is committed on the local branch");
    let calls = std::fs::read_to_string(gh_dir.join("calls.log")).unwrap();
    assert!(calls.contains(&format!("pr create --repo acme/demo --head {branch} --title proposal: Be brief")), "{calls}");
    let body = std::fs::read_to_string(gh_dir.join("pr_body.md")).unwrap();
    assert!(body.starts_with("Agents ramble.") && body.contains("approved by thai"), "{body}");

    let s = wh_improver::commands::load(&store, id).await.unwrap();
    assert_eq!((s.status, s.pr_url.as_deref()), (ProposalStatus::Approved, Some("https://github.com/acme/demo/pull/9")));
    let row = wh_metrics::proposals::proposal(&pool, id.0).await.unwrap().unwrap();
    assert_eq!((row.pr_url.as_deref(), row.pr_number), (Some("https://github.com/acme/demo/pull/9"), Some(9)));

    // Again: same PR, nothing new recorded.
    let again = apply_proposal(&store, Some(&factory), &gh, actor.clone(), id).await.unwrap();
    assert_eq!(again, Applied::PrOpened { url: "https://github.com/acme/demo/pull/9".into(), created: false });
    assert_eq!(store.read_stream(&id.stream_id()).await.unwrap().len(), 5);

    // Without github (or with --cherry-pick) it is the old cherry-pick.
    let r = apply_proposal(&store, None, &gh, actor, id).await.unwrap();
    assert!(matches!(r, Applied::RolledOut { .. }), "{r:?}");
    assert_ne!(git(&repo, &["rev-parse", "main"]), main_before);
}

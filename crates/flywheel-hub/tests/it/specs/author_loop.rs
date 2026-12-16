use super::{Agent, TestHub, Work, finding, staged_draft};
use serde_json::{Value, json};
use std::time::Duration;
use tokio::time::Instant;

const FOUND: &str = "there is no such module";

fn found() -> Value {
    json!({"verdict": "findings", "findings": [finding("wrong_fact", "C2", FOUND)]})
}

async fn session_name(hub: &TestHub, id: &str) -> String {
    hub.view(id).await["session"]["name"]
        .as_str()
        .unwrap()
        .to_owned()
}

async fn session_count(hub: &TestHub) -> usize {
    hub.get("/api/sessions").await["sessions"]
        .as_array()
        .unwrap()
        .len()
}

async fn end_own(hub: &TestHub, author: &Agent, name: &str) -> (bool, String) {
    hub.tool(
        author,
        "end_session",
        json!({"to": name, "mode": "at_rest"}),
    )
    .await
}

async fn wait_ended(hub: &TestHub, id: &str) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while hub.view(id).await["session"]["live"] != json!(false) {
        assert!(Instant::now() < deadline, "the session never ended");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn end_refused_while_review_pending() {
    let hub = TestHub::start().await;
    hub.git_repo();
    let (id, session, author, reviewer) = hub.ready_reviewed("held", staged_draft()).await;
    let reviewer = reviewer.unwrap();
    hub.wait_review(&id, 1, "reviewing").await;
    let name = session_name(&hub, &id).await;

    let (failed, said) = end_own(&hub, &author, &name).await;
    assert!(
        failed
            && said.contains("held")
            && said.contains(&format!("watch session={name} state=done")),
        "{said}"
    );
    let (failed, said) = hub
        .tool(
            &author,
            "replace_session",
            json!({"to": name, "name": "next", "prompt": "go on"}),
        )
        .await;
    assert!(failed && said.contains("state=done"), "{said}");
    let (failed, said) = hub
        .tool(
            &reviewer,
            "end_session",
            json!({"to": name, "final_prompt": "stop"}),
        )
        .await;
    assert!(failed && said.contains("state=done"), "{said}");
    let (failed, said) = hub
        .tool(
            &reviewer,
            "replace_session",
            json!({"to": name, "name": "next", "prompt": "go on",
                   "final_prompt": "stop"}),
        )
        .await;
    assert!(failed && said.contains("state=done"), "{said}");
    assert_eq!(hub.view(&id).await["session"]["live"], json!(true));
    assert_eq!(hub.view(&id).await["spec"]["session_id"], session.as_str());
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn end_held_until_revision_reviewed_clean() {
    let hub = TestHub::start().await;
    hub.git_repo();
    let (id, _, author, reviewer) = hub.ready_reviewed("owed", staged_draft()).await;
    let reviewer = reviewer.unwrap();
    hub.wait_review(&id, 1, "reviewing").await;
    let name = session_name(&hub, &id).await;
    let (failed, said) = hub.tool(&reviewer, "spec_review", found()).await;
    assert!(!failed, "{said}");
    let review = hub.wait_review(&id, 1, "done").await;
    assert_eq!(review["reason"], "revising", "{review}");

    let (failed, said) = end_own(&hub, &author, &name).await;
    assert!(failed && said.contains("state=done"), "{said}");

    hub.fresh();
    let reviewer = hub
        .write_draft(&author, staged_draft())
        .await
        .expect("the revised draft's reviewer");
    hub.wait_review(&id, 2, "reviewing").await;
    let (failed, said) = end_own(&hub, &author, &name).await;
    assert!(failed && said.contains("state=done"), "{said}");

    let (failed, said) = hub
        .tool(&reviewer, "spec_review", json!({"verdict": "no_findings"}))
        .await;
    assert!(!failed, "{said}");
    hub.wait_review(&id, 2, "done").await;
    let (failed, said) = end_own(&hub, &author, &name).await;
    assert!(!failed, "{said}");
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn end_allowed_when_review_ends_or_cap_reached() {
    let hub = TestHub::start().await;
    hub.git_repo();
    let (id, _, author, reviewer) = hub.ready_reviewed("capped", staged_draft()).await;
    let mut reviewer = reviewer.unwrap();
    let name = session_name(&hub, &id).await;
    for version in 1..=2 {
        hub.wait_review(&id, version, "reviewing").await;
        let (failed, said) = hub.tool(&reviewer, "spec_review", found()).await;
        assert!(!failed, "{said}");
        hub.wait_review(&id, version, "done").await;
        hub.fresh();
        reviewer = hub
            .write_draft(&author, staged_draft())
            .await
            .expect("the revised draft's reviewer");
    }
    hub.wait_review(&id, 3, "reviewing").await;
    let (failed, said) = hub.tool(&reviewer, "spec_review", found()).await;
    assert!(!failed, "{said}");
    let review = hub.wait_review(&id, 3, "done").await;
    assert_eq!(review["reason"], Value::Null, "{review}");
    let (failed, said) = end_own(&hub, &author, &name).await;
    assert!(!failed, "{said}");
    hub.shutdown().await;

    let hub = TestHub::start().await;
    hub.git_repo();
    let (id, _, author, reviewer) = hub.ready_reviewed("lost", staged_draft()).await;
    reviewer.unwrap();
    let review = hub.wait_review(&id, 1, "reviewing").await;
    let name = session_name(&hub, &id).await;
    let (failed, _) = end_own(&hub, &author, &name).await;
    assert!(failed);
    hub.hub
        .kill_session(review["session"]["id"].as_str().unwrap())
        .unwrap();
    hub.wait_review(&id, 1, "none").await;
    let (failed, said) = end_own(&hub, &author, &name).await;
    assert!(!failed, "{said}");
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn orphan_findings_start_a_reviser() {
    let hub = TestHub::start().await;
    hub.git_repo();
    let (id, session, _, reviewer) = hub.ready_reviewed("orphan", staged_draft()).await;
    let reviewer = reviewer.unwrap();
    hub.wait_review(&id, 1, "reviewing").await;
    hub.hub.kill_session(&session).unwrap();
    wait_ended(&hub, &id).await;
    hub.fresh();
    let (failed, said) = hub.tool(&reviewer, "spec_review", found()).await;
    assert!(!failed, "{said}");
    let review = hub.wait_review(&id, 1, "done").await;
    assert_eq!(review["reason"], "revising", "{review}");
    let view = hub.view(&id).await;
    let new_session = view["spec"]["session_id"].as_str().unwrap().to_owned();
    assert_ne!(new_session, session, "{view}");
    assert_eq!(view["session"]["id"], new_session.as_str(), "{view}");
    let reviser = hub.launched().await;
    let argv = std::fs::read_to_string(hub.dir.path().join("claude.args")).unwrap();
    assert!(argv.contains("build it") && argv.contains(FOUND), "{argv}");
    hub.fresh();
    hub.write_draft(&reviser, staged_draft()).await;
    hub.wait_review(&id, 2, "reviewing").await;
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn no_reviser_past_cap_or_withdrawn() {
    let hub = TestHub::start().await;
    hub.git_repo();
    let (id, session, author, reviewer) = hub.ready_reviewed("pastcap", staged_draft()).await;
    let mut reviewer = reviewer.unwrap();
    for version in 1..=2 {
        hub.wait_review(&id, version, "reviewing").await;
        let (failed, said) = hub.tool(&reviewer, "spec_review", found()).await;
        assert!(!failed, "{said}");
        hub.wait_review(&id, version, "done").await;
        hub.fresh();
        reviewer = hub
            .write_draft(&author, staged_draft())
            .await
            .expect("the revised draft's reviewer");
    }
    hub.wait_review(&id, 3, "reviewing").await;
    hub.hub.kill_session(&session).unwrap();
    wait_ended(&hub, &id).await;
    let before = session_count(&hub).await;
    let (failed, said) = hub.tool(&reviewer, "spec_review", found()).await;
    assert!(!failed, "{said}");
    let review = hub.wait_review(&id, 3, "done").await;
    assert_eq!(review["reason"], Value::Null, "{review}");
    assert_eq!(session_count(&hub).await, before);
    hub.fresh();

    let (id, session, _, reviewer) = hub.ready_reviewed("withdrawn", staged_draft()).await;
    let reviewer = reviewer.unwrap();
    hub.wait_review(&id, 1, "reviewing").await;
    hub.hub
        .spec_approve(&id, Some(4), &Work::new(hub.dir.path()))
        .unwrap();
    hub.post(&format!("/api/specs/{id}/withdraw"), json!({}))
        .await;
    assert_eq!(hub.view(&id).await["spec"]["state"], "withdrawn");
    hub.hub.kill_session(&session).unwrap();
    let before = session_count(&hub).await;
    let (failed, said) = hub.tool(&reviewer, "spec_review", found()).await;
    assert!(!failed, "{said}");
    hub.wait_review(&id, 1, "done").await;
    assert_eq!(session_count(&hub).await, before);
    hub.shutdown().await;
}

use super::{Agent, TestHub, Work, finding, question, spec_id, staged_draft};
use serde_json::{Value, json};
use std::collections::BTreeSet;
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

async fn session_ids(hub: &TestHub) -> BTreeSet<String> {
    hub.get("/api/sessions").await["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["id"].as_str().unwrap().to_owned())
        .collect()
}

async fn assert_none_started(hub: &TestHub, before: &BTreeSet<String>) {
    let now = session_ids(hub).await;
    let started: Vec<&String> = now.difference(before).collect();
    assert!(started.is_empty(), "sessions started: {started:?}");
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
    let before = session_ids(&hub).await;
    let (failed, said) = hub.tool(&reviewer, "spec_review", found()).await;
    assert!(!failed, "{said}");
    let review = hub.wait_review(&id, 3, "done").await;
    assert_eq!(review["reason"], Value::Null, "{review}");
    assert_none_started(&hub, &before).await;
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
    let before = session_ids(&hub).await;
    let (failed, said) = hub.tool(&reviewer, "spec_review", found()).await;
    assert!(!failed, "{said}");
    hub.wait_review(&id, 1, "done").await;
    assert_none_started(&hub, &before).await;
    hub.shutdown().await;
}

async fn orphaned_ready(hub: &TestHub, name: &str) -> (String, String) {
    let (id, session, author, reviewer) = hub.ready_reviewed(name, staged_draft()).await;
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
    wait_ended(hub, &id).await;
    let (failed, said) = hub.tool(&reviewer, "spec_review", found()).await;
    assert!(!failed, "{said}");
    let review = hub.wait_review(&id, 3, "done").await;
    assert_eq!(review["reason"], Value::Null, "{review}");
    assert_eq!(hub.view(&id).await["spec"]["state"], "ready");
    (id, session)
}

#[tokio::test(flavor = "multi_thread")]
async fn resume_carries_findings_that_landed_orphaned() {
    let hub = TestHub::start().await;
    hub.git_repo();
    let (id, session) = orphaned_ready(&hub, "carried").await;
    hub.fresh();
    let view = hub
        .post(&format!("/api/specs/{id}/resume"), json!({}))
        .await;
    let new_session = view["spec"]["session_id"].as_str().unwrap();
    assert_ne!(new_session, session, "{view}");
    hub.launched().await;
    let argv = std::fs::read_to_string(hub.dir.path().join("claude.args")).unwrap();
    assert!(argv.contains("build it") && argv.contains(FOUND), "{argv}");
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn spec_resume_tool_takes_over_only_orphans() {
    let hub = TestHub::start().await;
    hub.git_repo();
    let (_, lead) = hub.spec_session("lead work").await;
    let (id, session) = orphaned_ready(&hub, "taken").await;

    hub.fresh();
    let (failed, said) = hub
        .tool(&lead, "spec_resume", json!({"spec": "taken"}))
        .await;
    assert!(!failed, "{said}");
    let view = hub.view(&id).await;
    let new_session = view["spec"]["session_id"].as_str().unwrap().to_owned();
    assert_ne!(new_session, session, "{view}");
    let new_name = session_name(&hub, &id).await;
    assert!(said.contains(&new_name), "{said}");
    hub.launched().await;
    let argv = std::fs::read_to_string(hub.dir.path().join("claude.args")).unwrap();
    assert!(argv.contains(FOUND), "{argv}");

    let before = session_ids(&hub).await;
    let (failed, said) = hub.tool(&lead, "spec_resume", json!({"spec": id})).await;
    assert!(failed, "{said}");
    assert_none_started(&hub, &before).await;

    hub.fresh();
    let (aid, asession, _, _) = hub.ready_reviewed("approved", staged_draft()).await;
    hub.hub
        .spec_approve(&aid, Some(4), &Work::new(hub.dir.path()))
        .unwrap();
    hub.hub.kill_session(&asession).unwrap();
    wait_ended(&hub, &aid).await;
    let before = session_ids(&hub).await;
    let (failed, said) = hub.tool(&lead, "spec_resume", json!({"spec": aid})).await;
    assert!(failed, "{said}");
    assert_none_started(&hub, &before).await;

    hub.fresh();
    let (wid, wsession, _, _) = hub.ready_reviewed("dropped", staged_draft()).await;
    hub.post(&format!("/api/specs/{wid}/withdraw"), json!({}))
        .await;
    hub.hub.kill_session(&wsession).unwrap();
    wait_ended(&hub, &wid).await;
    let before = session_ids(&hub).await;
    let (failed, said) = hub
        .tool(&lead, "spec_resume", json!({"spec": "dropped"}))
        .await;
    assert!(failed, "{said}");
    assert_none_started(&hub, &before).await;
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn withdraw_unapproved_from_each_state() {
    let hub = TestHub::start().await;
    hub.git_repo();

    let (_, agent) = hub.spec_session("ask first").await;
    let (_, said) = hub
        .tool(
            &agent,
            "spec_ask",
            json!({"name": "asked", "request": "ask first",
                   "questions": [question("q1", "default")]}),
        )
        .await;
    let asking = spec_id(&said);
    assert_eq!(hub.view(&asking).await["spec"]["state"], "asking");
    let holds = |h: Value| h.to_string().contains(&format!("spec:{asking}"));
    assert!(holds(hub.get("/api/holds").await));
    hub.post(&format!("/api/specs/{asking}/withdraw"), json!({}))
        .await;
    assert_eq!(hub.view(&asking).await["spec"]["state"], "withdrawn");
    assert!(!holds(hub.get("/api/holds").await));

    let (writing, _, _) = hub.answered_spec("written").await;
    assert_eq!(hub.view(&writing).await["spec"]["state"], "writing");
    hub.post(&format!("/api/specs/{writing}/withdraw"), json!({}))
        .await;
    assert_eq!(hub.view(&writing).await["spec"]["state"], "withdrawn");

    hub.fresh();
    let (id, _, author, reviewer) = hub.ready_reviewed("readied", staged_draft()).await;
    reviewer.unwrap();
    let review = hub.wait_review(&id, 1, "reviewing").await;
    let reviewer_session = review["session"]["id"].as_str().unwrap().to_owned();
    let name = session_name(&hub, &id).await;
    let (failed, _) = end_own(&hub, &author, &name).await;
    assert!(failed);
    hub.post(&format!("/api/specs/{id}/withdraw"), json!({}))
        .await;
    assert_eq!(hub.view(&id).await["spec"]["state"], "withdrawn");
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let sessions = hub.get("/api/sessions").await;
        let live = sessions["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["id"] == reviewer_session.as_str() && s["state"] == "running");
        if !live {
            break;
        }
        assert!(Instant::now() < deadline, "the reviewer kept running");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let (failed, said) = hub
        .tool(&author, "spec_draft", json!({"draft": staged_draft()}))
        .await;
    assert!(failed, "{said}");
    let (failed, said) = end_own(&hub, &author, &name).await;
    assert!(!failed, "{said}");
    hub.shutdown().await;
}

#[test]
fn withdraw_moves_migrate_and_withdrawn_is_final() {
    use flywheel_hub::specs::{SPECS_FILE, SpecStore, parse_ask, parse_draft};
    let dir = tempfile::tempdir().unwrap();
    let store = SpecStore::new(dir.path());
    let ask = |name: &str| {
        parse_ask(&json!({"name": name, "request": "r", "questions": [question("q1", "t")]}))
            .unwrap()
    };
    let asking = store
        .ask("s-asking", std::path::Path::new("/repo"), &ask("a"), 1)
        .unwrap()
        .spec
        .id;
    let writing = store
        .ask("s-writing", std::path::Path::new("/repo"), &ask("w"), 1)
        .unwrap()
        .spec
        .id;
    store.submit(&writing, 2).unwrap();
    let ready = store
        .ask("s-ready", std::path::Path::new("/repo"), &ask("r"), 1)
        .unwrap()
        .spec
        .id;
    store.submit(&ready, 2).unwrap();
    store
        .draft("s-ready", &parse_draft(&staged_draft()).unwrap(), 3)
        .unwrap();
    drop(store);

    let db_path = dir.path().join(SPECS_FILE);
    let db = rusqlite::Connection::open(&db_path).unwrap();
    let trigger: String = db
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type = 'trigger' AND name = 'spec_state_moves'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let mut old = trigger;
    for from in ["asking", "writing", "ready"] {
        old = old.replace(&format!("'{from}>withdrawn', "), "");
        old = old.replace(&format!(", '{from}>withdrawn'"), "");
    }
    assert!(!old.contains("ready>withdrawn"), "{old}");
    db.execute_batch(&format!(
        "DROP TRIGGER spec_state_moves; {old}; PRAGMA user_version = 10;"
    ))
    .unwrap();
    let blocked = db.execute(
        "UPDATE specs SET state = 'withdrawn' WHERE id = ?1",
        rusqlite::params![asking],
    );
    assert!(
        blocked.is_err(),
        "the forged old store allows asking->withdrawn"
    );
    drop(db);

    let store = SpecStore::new(dir.path());
    assert_eq!(store.get(&ready).unwrap().spec.state.as_str(), "ready");
    drop(store);
    let db = rusqlite::Connection::open(&db_path).unwrap();
    for id in [&asking, &writing, &ready] {
        db.execute(
            "UPDATE specs SET state = 'withdrawn' WHERE id = ?1",
            rusqlite::params![id],
        )
        .unwrap();
    }
    for to in ["asking", "writing", "ready", "approved", "withdrawn"] {
        for id in [&asking, &writing, &ready] {
            let moved = db.execute(
                "UPDATE specs SET state = ?2 WHERE id = ?1",
                rusqlite::params![id, to],
            );
            assert!(moved.is_err(), "withdrawn -> {to} went through");
        }
    }
}

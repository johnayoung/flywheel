use super::*;
use build::TaskState;

fn question(id: &str) -> Value {
    json!({
        "id": id, "theme": format!("theme {id}"), "text": format!("what about {id}?"),
        "why": "the code cannot say", "stakes": "high",
        "options": [
            {"label": "first", "detail": "do the first", "effect": "you see one"},
            {"label": "second", "detail": "do the second"}
        ],
        "recommended": 1
    })
}

fn first_ask(ids: &[&str]) -> Ask {
    parse_ask(&json!({
        "name": "my-spec", "request": "build the thing",
        "questions": ids.iter().map(|i| question(i)).collect::<Vec<_>>()
    }))
    .unwrap()
}

fn more(ids: &[&str]) -> Ask {
    parse_ask(&json!({ "questions": ids.iter().map(|i| question(i)).collect::<Vec<_>>() })).unwrap()
}

fn draft_json() -> Value {
    json!({
        "name": "My spec", "size": "m", "outcome": "it works",
        "scope_in": ["a"], "scope_out": ["b"],
        "criteria": [
            {"id": "C1", "text": "does a", "check": {"kind": "command", "how": "cargo test a"},
             "visibility": "held-out", "milestone": "M1"},
            {"id": "C2", "text": "looks | right", "check": {"kind": "manual", "how": "look"},
             "visibility": "visible"}
        ],
        "decisions": [{"text": "one way", "source": "operator, Q1"}],
        "milestones": [{"name": "M1", "what": "all", "risk": true}]
    })
}

fn store() -> (tempfile::TempDir, SpecStore) {
    let dir = tempfile::tempdir().unwrap();
    let store = SpecStore::new(dir.path());
    (dir, store)
}

fn you(choice: usize) -> Answer {
    Answer {
        choice: Some(choice),
        own: None,
        source: "you".into(),
    }
}

#[test]
fn ask_arguments_are_checked_and_errors_name_the_field() {
    let mut bad = question("q1");
    bad["options"] = json!([{"label": "only", "detail": "one"}]);
    let err = parse_ask(&json!({"questions": [bad]})).unwrap_err();
    assert!(err.contains("questions[0].options"), "{err}");
    let mut bad = question("q1");
    bad["recommended"] = json!(5);
    let err = parse_ask(&json!({"questions": [bad]})).unwrap_err();
    assert!(err.contains("questions[0].recommended"), "{err}");
    let mut bad = question("q1");
    bad["stakes"] = json!("medium");
    assert!(
        parse_ask(&json!({"questions": [bad]}))
            .unwrap_err()
            .contains("stakes")
    );
    let mut bad = question("q1");
    bad["options"][1]["detail"] = json!("");
    assert!(
        parse_ask(&json!({"questions": [bad]}))
            .unwrap_err()
            .contains("questions[0].options[1].detail")
    );
    let six: Vec<Value> = (0..6).map(|i| question(&format!("q{i}"))).collect();
    assert!(
        parse_ask(&json!({"questions": six}))
            .unwrap_err()
            .contains("1-5")
    );
    assert!(
        parse_ask(&json!({"name": "Not A Slug", "questions": [question("q1")]}))
            .unwrap_err()
            .contains("kebab")
    );
    let twice = parse_ask(&json!({"questions": [question("q1"), question("q1")]}));
    assert!(twice.unwrap_err().contains("twice"));
}

#[test]
fn the_first_ask_creates_the_spec_and_later_ones_open_batches_within_the_cap() {
    let (dir, store) = store();
    let folder = dir.path().join("repo");
    let refused = store.ask("s1", &folder, &more(&["q1"]), 1).unwrap_err();
    assert!(refused.to_string().contains("name is missing"), "{refused}");

    let asked = store
        .ask("s1", &folder, &first_ask(&["q1", "q2"]), 10)
        .unwrap();
    assert_eq!(asked.batch, 1);
    assert!(asked.spec.id.starts_with("spec-") && asked.spec.id.len() == 13);
    assert_eq!(asked.spec.state, SpecState::Asking);
    let id = asked.spec.id.clone();

    let err = store.ask("s1", &folder, &more(&["q3"]), 11).unwrap_err();
    assert!(err.to_string().contains("batch 1 is open"), "{err}");

    let err = store
        .ask("s2", &folder, &first_ask(&["x"]), 12)
        .unwrap_err();
    assert!(err.to_string().contains("taken"), "{err}");

    store.answer(&id, "q1", &you(0), 20).unwrap();
    let (spec, batch, sent) = store.submit(&id, 30).unwrap();
    assert_eq!((spec.state, batch), (SpecState::Writing, Some(1)));
    assert_eq!(sent.len(), 2);
    let q2 = sent.iter().find(|q| q.qid == "q2").unwrap();
    assert_eq!(q2.answer.as_ref().unwrap().source, "recommended");
    assert_eq!(q2.answer.as_ref().unwrap().choice, Some(1));

    let err = store.ask("s1", &folder, &more(&["q1"]), 40).unwrap_err();
    assert!(err.to_string().contains("earlier batch"), "{err}");
    let asked = store
        .ask("s1", &folder, &more(&["q3", "q4", "q5", "q6", "q7"]), 41)
        .unwrap();
    assert_eq!(asked.batch, 2);
    store.submit(&id, 42).unwrap();
    let err = store
        .ask("s1", &folder, &more(&["q8", "q9", "q10", "q11"]), 43)
        .unwrap_err();
    assert!(err.to_string().contains("at most 10"), "{err}");

    drop(store);
    let again = SpecStore::new(dir.path());
    let record = again.get(&id).unwrap();
    assert_eq!(record.batches.len(), 2);
    assert_eq!(record.questions.len(), 7);
    assert_eq!(record.questions[0].qid, "q1");
    assert_eq!(record.questions[0].answer, Some(you(0)));
    assert_eq!(again.bound("s1").unwrap().unwrap().id, id);
}

#[test]
fn a_reply_in_the_open_batch_updates_the_question_and_joins_its_discussion() {
    let (dir, store) = store();
    let id = store
        .ask("s1", dir.path(), &first_ask(&["q1", "q2"]), 1)
        .unwrap()
        .spec
        .id;
    store.answer(&id, "q1", &you(0), 2).unwrap();
    store.answer(&id, "q2", &you(1), 2).unwrap();
    let (_, q) = store.discuss(&id, "q1", "  why not both?  ", 3).unwrap();
    assert_eq!(q.messages.len(), 1);
    assert_eq!(q.messages[0].who, "you");
    assert_eq!(q.messages[0].text, "why not both?");
    assert_eq!(q.answer, Some(you(0)));
    let prompt = discussion_prompt(&q, "why not both?");
    assert!(prompt.starts_with("Discussion on spec question q1 (theme q1): why not both?"));
    assert!(prompt.contains("Reply by calling spec_ask"));

    let mut changed = question("q1");
    changed["options"][0]["label"] = json!("both");
    changed["reply"] = json!("both works");
    let reply = parse_ask(&json!({"questions": [changed]})).unwrap();
    let asked = store.ask("s1", dir.path(), &reply, 4).unwrap();
    assert!(asked.updated);
    assert_eq!(asked.batch, 1);
    let record = store.get(&id).unwrap();
    let q1 = &record.questions[0];
    assert_eq!(q1.options[0].label, "both");
    assert_eq!(q1.answer, None);
    assert_eq!(q1.reply.as_deref(), Some("both works"));
    assert_eq!(
        q1.messages
            .iter()
            .map(|m| m.who.as_str())
            .collect::<Vec<_>>(),
        ["you", "agent"]
    );
    assert_eq!(record.questions[1].answer, Some(you(1)));
    assert_eq!(record.open_unanswered(), 1);
}

#[test]
fn drafts_are_versioned_and_refused_when_a_check_is_missing_or_wrong() {
    let (dir, store) = store();
    let id = store
        .ask("s1", dir.path(), &first_ask(&["q1"]), 1)
        .unwrap()
        .spec
        .id;
    let draft = parse_draft(&draft_json()).unwrap();
    assert_eq!(draft.size, "M");
    assert_eq!(draft.milestones[0].risk.as_deref(), Some("risky"));
    let (spec, v1) = store.draft("s1", &draft, 2).unwrap();
    assert_eq!((spec.state, v1), (SpecState::Asking, 1));
    store.submit(&id, 3).unwrap();
    let (spec, v2) = store.draft("s1", &draft, 4).unwrap();
    assert_eq!((spec.state, v2), (SpecState::Ready, 2));
    assert_eq!(spec.size.as_deref(), Some("M"));

    let mut no_check = draft_json();
    no_check["criteria"][1]
        .as_object_mut()
        .unwrap()
        .remove("check");
    let err = parse_draft(&no_check).unwrap_err();
    assert!(err.contains("criterion C2 has no check"), "{err}");
    let mut empty_how = draft_json();
    empty_how["criteria"][0]["check"]["how"] = json!("  ");
    let err = parse_draft(&empty_how).unwrap_err();
    assert!(
        err.contains("criterion C1") && err.contains("check.how"),
        "{err}"
    );
    let mut manual_held_out = draft_json();
    manual_held_out["criteria"][1]["visibility"] = json!("held-out");
    let err = parse_draft(&manual_held_out).unwrap_err();
    assert!(err.contains("criterion C2 is held-out"), "{err}");
    let mut none = draft_json();
    none["criteria"] = json!([]);
    assert!(parse_draft(&none).unwrap_err().contains("criteria"));
    assert_eq!(store.get(&id).unwrap().draft.unwrap().version, 2);
}

#[test]
fn edited_answers_are_sent_again_alone_and_approval_locks_the_spec() {
    let (dir, store) = store();
    let id = store
        .ask("s1", dir.path(), &first_ask(&["q1", "q2"]), 1)
        .unwrap()
        .spec
        .id;
    let err = store.approvable(&id).unwrap_err();
    assert!(err.to_string().contains("open"), "{err}");
    let (spec, batch, sent) = store.submit(&id, 5).unwrap();
    let prompt = answers_prompt(&spec.name, batch, &sent);
    assert!(prompt.starts_with("Spec answers for my-spec, round 1:\n"));
    assert!(prompt.contains("- theme q1: second (recommended)"));
    assert!(prompt.ends_with("else write the spec with spec_draft."));

    let err = store.submit(&id, 6).unwrap_err();
    assert!(err.to_string().contains("no answer changed"), "{err}");
    store
        .answer(
            &id,
            "q2",
            &Answer {
                choice: None,
                own: Some("my way".into()),
                source: "you".into(),
            },
            7,
        )
        .unwrap();
    let (spec, batch, sent) = store.submit(&id, 8).unwrap();
    assert_eq!(batch, None);
    assert_eq!(spec.state, SpecState::Writing);
    let prompt = answers_prompt(&spec.name, batch, &sent);
    assert!(prompt.starts_with("Changed spec answers for my-spec:\n"));
    assert!(prompt.contains("- theme q2: my way (your own words)"));
    assert!(!prompt.contains("theme q1"));
    assert!(store.submit(&id, 9).is_err());

    let err = store.approvable(&id).unwrap_err();
    assert!(err.to_string().contains("no draft"), "{err}");
    store
        .draft("s1", &parse_draft(&draft_json()).unwrap(), 10)
        .unwrap();
    let (record, draft) = store.approvable(&id).unwrap();
    let markdown = render_markdown(&record.spec, &draft, 1_764_720_000_000);
    assert!(markdown.starts_with("# My spec\n"));
    assert!(markdown.contains("| C1 | M1 | does a | command: cargo test a | held-out |"));
    assert!(markdown.contains("looks \\| right"));
    assert!(markdown.contains("| M1 | all | risky |"));
    assert!(
        store
            .approved(
                &id,
                draft.version - 1,
                Path::new("/x/00001-FEATURE-my-spec.md"),
                "abc",
                11
            )
            .is_err()
    );
    let spec = store
        .approved(
            &id,
            draft.version,
            Path::new("/x/00001-FEATURE-my-spec.md"),
            "abc",
            11,
        )
        .unwrap();
    assert_eq!(spec.state, SpecState::Approved);
    assert_eq!(spec.export_sha.as_deref(), Some("abc"));
    let err = store
        .draft("s1", &parse_draft(&draft_json()).unwrap(), 12)
        .unwrap_err();
    assert!(err.to_string().contains("approved"), "{err}");
    assert!(store.ask("s1", dir.path(), &more(&["q9"]), 13).is_err());
    assert!(store.answer(&id, "q1", &you(0), 14).is_err());
}

#[test]
fn the_resume_prompt_carries_the_request_answers_discussion_and_draft() {
    let (dir, store) = store();
    let id = store
        .ask("s1", dir.path(), &first_ask(&["q1", "q2", "q3"]), 1)
        .unwrap()
        .spec
        .id;
    store.answer(&id, "q1", &you(0), 2).unwrap();
    store
        .answer(
            &id,
            "q2",
            &Answer {
                choice: None,
                own: Some("in my words".into()),
                source: "you".into(),
            },
            3,
        )
        .unwrap();
    store.discuss(&id, "q3", "hmm, maybe", 4).unwrap();
    store
        .draft("s1", &parse_draft(&draft_json()).unwrap(), 5)
        .unwrap();
    let record = store.get(&id).unwrap();
    let prompt = resume_prompt(&record);
    assert!(prompt.contains("build the thing"));
    assert!(prompt.contains("answer: first (you)"));
    assert!(prompt.contains("answer: in my words (your own words)"));
    assert!(prompt.contains("you: hmm, maybe"));
    assert!(prompt.contains("The latest draft (version 1)"));
    assert!(prompt.contains("\"outcome\":\"it works\""));
    assert!(prompt.contains("Wait: end your turn now"));
    assert!(store.rebind(&id, Some("s0"), "s3").is_err());
    let rebound = store.rebind(&id, Some("s1"), "s2").unwrap();
    assert_eq!(rebound.session_id.as_deref(), Some("s2"));
    assert!(store.bound("s1").unwrap().is_none());
}

#[test]
fn a_pick_follows_its_option_when_the_session_reorders_them() {
    let opt = |l: &str| QuestionOption {
        label: l.into(),
        detail: String::new(),
        effect: None,
    };
    let old = serde_json::to_string(&vec![opt("A"), opt("B"), opt("C")]).unwrap();
    let picked_b = r#"{"choice":1,"source":"you"}"#;
    let moved = remap_answer(
        Some(picked_b),
        &old,
        &[opt("New"), opt("C"), opt("B"), opt("A")],
    );
    let moved: Answer = serde_json::from_str(&moved.expect("kept")).unwrap();
    assert_eq!(moved.choice, Some(2));
    assert_eq!(moved.source, "you");
    assert_eq!(
        remap_answer(Some(picked_b), &old, &[opt("A"), opt("C")]),
        None
    );
    let own = r#"{"own":"mine","source":"you"}"#;
    assert!(remap_answer(Some(own), &old, &[opt("Z")]).is_some());
    assert_eq!(remap_answer(None, &old, &[opt("A")]), None);
}

#[test]
fn a_schema_1_specs_db_opens_and_keeps_its_specs() {
    let dir = tempfile::tempdir().unwrap();
    {
        let conn = rusqlite::Connection::open(dir.path().join(SPECS_FILE)).unwrap();
        conn.execute_batch(V1_DDL).unwrap();
        conn.execute(
            "INSERT INTO specs (id, name, request, folder, state, size, created_at)
             VALUES ('spec-0000aaaa', 'old-one', 'r', '/tmp', 'approved', 'M', 1)",
            [],
        )
        .unwrap();
        conn.pragma_update(None, "user_version", 1).unwrap();
    }
    let store = SpecStore::new(dir.path());
    let record = store.get("spec-0000aaaa").unwrap();
    assert_eq!(record.spec.name, "old-one");
    let history = store.history("M").unwrap();
    assert_eq!(history.landed, 0);
    store.landed("spec-0000aaaa", 2, 3, 40, 1.5).unwrap();
    assert_eq!(store.history("M").unwrap().landed, 1);
    let again = SpecStore::new(dir.path());
    assert_eq!(again.history("M").unwrap().landed, 1);
}

#[test]
fn a_schema_3_specs_db_opens_without_the_removed_build_tables() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(SPECS_FILE);
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        migrate(&conn, 0).unwrap();
        conn.execute_batch(
            "CREATE TABLE spec_builders (spec_id TEXT, session_id TEXT);
             CREATE INDEX spec_builders_session ON spec_builders (session_id);
             CREATE TABLE spec_writers (spec_id TEXT);
             CREATE TABLE spec_checks (spec_id TEXT);
             CREATE TABLE spec_details (spec_id TEXT);
             CREATE TABLE spec_bases (spec_id TEXT);
             INSERT INTO specs (id, name, request, folder, state, size, created_at)
             VALUES ('spec-0000bbbb', 'kept', 'r', '/tmp', 'approved', 'S', 1);",
        )
        .unwrap();
        conn.pragma_update(None, "user_version", 3).unwrap();
    }
    let store = SpecStore::new(dir.path());
    assert_eq!(store.get("spec-0000bbbb").unwrap().spec.name, "kept");
    let conn = rusqlite::Connection::open(&path).unwrap();
    let left: i64 = conn
        .query_row(
            "SELECT count(*) FROM sqlite_master WHERE name IN
             ('spec_builders', 'spec_writers', 'spec_checks', 'spec_details', 'spec_bases')",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(left, 0);
    let version: i64 = conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(version, SCHEMA);
}

#[test]
fn a_schema_4_specs_db_upgrades_in_place_and_keeps_posters() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(SPECS_FILE);
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        migrate(&conn, 0).unwrap();
        conn.execute_batch(
            "DROP TABLE spec_posters;
             ALTER TABLE specs DROP COLUMN posted_by;
             ALTER TABLE specs DROP COLUMN posted_by_session;
             ALTER TABLE specs DROP COLUMN posted_by_name;
             INSERT INTO specs (id, name, request, folder, state, size, created_at)
             VALUES ('spec-0000cccc', 'before', 'r', '/tmp', 'approved', 'S', 1);",
        )
        .unwrap();
        conn.pragma_update(None, "user_version", 4).unwrap();
    }
    let store = SpecStore::new(dir.path());
    let old = store.get("spec-0000cccc").unwrap().spec;
    assert_eq!((old.name.as_str(), old.posted_by), ("before", None));
    let poster = Poster::Session {
        id: "s1".into(),
        name: "caller".into(),
    };
    store.post("sess", &poster).unwrap();
    let asked = store
        .ask("sess", Path::new("/tmp"), &first_ask(&["q1"]), 5)
        .unwrap();
    assert_eq!(asked.spec.posted_by.as_deref(), Some("session"));
    assert_eq!(asked.spec.posted_by_session.as_deref(), Some("s1"));
    assert_eq!(asked.spec.posted_by_name.as_deref(), Some("caller"));
    store.post("other", &Poster::You).unwrap();
    let mut second = first_ask(&["q1"]);
    second.name = Some("second".into());
    let asked = store.ask("other", Path::new("/tmp"), &second, 6).unwrap();
    assert_eq!(asked.spec.posted_by.as_deref(), Some("you"));
    let mut third = first_ask(&["q1"]);
    third.name = Some("third".into());
    let asked = store.ask("bare", Path::new("/tmp"), &third, 7).unwrap();
    assert_eq!(asked.spec.posted_by, None);
}

#[test]
fn start_prompt_guides_checks() {
    let prompt = start_prompt("build the thing");
    assert!(prompt.contains("command check wherever the behaviour can be tested without a person"));
    assert!(prompt.contains("manual checks for look and feel only"));
    assert!(prompt.contains("a test-name filter that matches nothing is not a check"));
    assert!(prompt.contains("what happens when the feature stalls, fails, or hits a limit"));
    assert!(prompt.contains("name it out of scope"));
    assert!(prompt.contains("which existing policy and limits apply to it"));
}

#[test]
fn a_schema_5_specs_db_opens_and_keeps_tasks_after_the_upgrade() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(SPECS_FILE);
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        migrate(&conn, 0).unwrap();
        conn.execute_batch(
            "DROP TABLE spec_tasks;
             INSERT INTO specs (id, name, request, folder, state, size, created_at)
             VALUES ('spec-0000dddd', 'before', 'r', '/tmp', 'approved', 'S', 1);",
        )
        .unwrap();
        conn.pragma_update(None, "user_version", 5).unwrap();
    }
    let store = SpecStore::new(dir.path());
    assert_eq!(store.get("spec-0000dddd").unwrap().spec.name, "before");
    assert!(store.tasks("spec-0000dddd").unwrap().is_empty());
    let task = build::PlannedTask {
        id: "before-m1".into(),
        milestone: "M1".into(),
        part: None,
        goal: "g".into(),
        notes: String::new(),
        checks: Vec::new(),
        prerequisites: Vec::new(),
    };
    store
        .set_tasks("spec-0000dddd", &[(task, "/t/before-m1.json".into())], 5)
        .unwrap();
    store
        .stop_task(
            "spec-0000dddd",
            "before-m1",
            &[TaskState::Pending],
            (None, None),
            "why",
            6,
        )
        .unwrap();
    let tasks = store.tasks("spec-0000dddd").unwrap();
    assert_eq!(
        (tasks[0].state.as_str(), tasks[0].reason.as_deref()),
        ("stopped", Some("why"))
    );
}

#[test]
fn a_schema_6_specs_db_opens_and_keeps_its_tasks_with_the_build_columns_added() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(SPECS_FILE);
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        migrate(&conn, 0).unwrap();
        conn.execute_batch(
            "DROP TABLE spec_tasks;
             DROP TABLE spec_sessions;
             CREATE TABLE spec_tasks (
                 spec_id TEXT NOT NULL, task_id TEXT NOT NULL, ord INTEGER NOT NULL,
                 milestone TEXT NOT NULL, part TEXT, goal TEXT NOT NULL,
                 checks_json TEXT NOT NULL, prereqs_json TEXT NOT NULL, path TEXT NOT NULL,
                 state TEXT NOT NULL, session_id TEXT, reason TEXT, updated_at INTEGER NOT NULL,
                 PRIMARY KEY (spec_id, task_id)
             );
             INSERT INTO specs (id, name, request, folder, state, size, created_at)
             VALUES ('spec-0000eeee', 'six', 'r', '/tmp', 'approved', 'S', 1);
             INSERT INTO spec_tasks VALUES ('spec-0000eeee', 'six-m1', 0, 'M1', NULL, 'g',
                 '[]', '[]', '/t/six-m1.json', 'building', 's1', NULL, 2);",
        )
        .unwrap();
        conn.pragma_update(None, "user_version", 6).unwrap();
    }
    let store = SpecStore::new(dir.path());
    let tasks = store.tasks("spec-0000eeee").unwrap();
    assert_eq!(tasks.len(), 1);
    assert_eq!(
        (tasks[0].state.as_str(), tasks[0].session_id.as_deref()),
        ("building", Some("s1"))
    );
    assert!(tasks[0].branch.is_none() && tasks[0].reviewer_id.is_none());
    store
        .set_submission(
            "spec-0000eeee",
            "six-m1",
            "s1",
            ("b", "base", "head"),
            "done",
        )
        .unwrap();
    store
        .note_session("spec-0000eeee", "six-m1", "s1", build::BUILDER, 3)
        .unwrap();
    assert_eq!(store.build_sessions("spec-0000eeee").unwrap().len(), 1);
    assert_eq!(
        store.tasks("spec-0000eeee").unwrap()[0].head.as_deref(),
        Some("head")
    );
    assert!(
        store
            .move_task(
                "spec-0000eeee",
                "six-m1",
                &[TaskState::Building],
                TaskState::Review,
                None,
                4
            )
            .unwrap()
    );
    assert!(
        !store
            .move_task(
                "spec-0000eeee",
                "six-m1",
                &[TaskState::Building],
                TaskState::Review,
                None,
                5
            )
            .unwrap()
    );
}

#[test]
fn a_schema_7_specs_db_opens_and_gains_the_draft_review_table() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(SPECS_FILE);
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        migrate(&conn, 0).unwrap();
        conn.execute_batch(
            "DROP TABLE spec_reviews;
             INSERT INTO specs (id, name, request, folder, state, size, created_at)
             VALUES ('spec-0000ffff', 'seven', 'r', '/tmp', 'ready', 'S', 1);
             INSERT INTO spec_drafts VALUES ('spec-0000ffff', 1, '{}', 2);",
        )
        .unwrap();
        conn.pragma_update(None, "user_version", 7).unwrap();
    }
    let store = SpecStore::new(dir.path());
    assert_eq!(store.get("spec-0000ffff").unwrap().spec.name, "seven");
    assert!(store.draft_reviews("spec-0000ffff").unwrap().is_empty());
    let conn = rusqlite::Connection::open(&path).unwrap();
    let version: i64 = conn
        .pragma_query_value(None, "user_version", |r| r.get(0))
        .unwrap();
    assert_eq!(version, SCHEMA);
    conn.execute(
        "INSERT INTO spec_reviews (spec_id, version, state, created_at, updated_at) \
         VALUES ('spec-0000ffff', 1, 'starting', 3, 3)",
        [],
    )
    .unwrap();
    assert!(
        store
            .claim_review("spec-0000ffff", 1, "draftreview:a", 4)
            .unwrap()
    );
    assert!(
        !store
            .claim_review("spec-0000ffff", 1, "draftreview:b", 5)
            .unwrap()
    );
    let linked = store
        .link_review("draftreview:a", "s1", 6)
        .unwrap()
        .unwrap();
    assert_eq!((linked.state.as_str(), linked.version), ("reviewing", 1));
    assert!(
        store
            .link_review("draftreview:a", "s2", 7)
            .unwrap()
            .is_none()
    );
}

#[test]
fn a_check_runs_the_gate_only_when_it_runs_it_whole() {
    use super::build::runs_gate;
    let gate = "scripts/check.sh";
    for how in [
        "scripts/check.sh",
        "CHECK_FULL=1 scripts/check.sh",
        "bash -o pipefail -c 'CHECK_FULL=1 scripts/check.sh | grep \"comment gate\" >/dev/null'",
        "scripts/check.sh > /tmp/out 2>&1",
        "true && scripts/check.sh",
    ] {
        assert!(runs_gate(how, gate), "{how}");
    }
    for how in [
        "grep -q comment scripts/check.sh",
        "test -x scripts/check.sh",
        "shellcheck scripts/check.sh",
        "scripts/check.sh.bak",
        "scripts/test-comment-gate.sh",
        "bash -n scripts/check.sh",
        "grep -cE 'npm test|scripts/check.sh' README.md",
    ] {
        assert!(!runs_gate(how, gate), "{how}");
    }
    assert!(runs_gate("cargo test", "cargo test"));
    assert!(runs_gate(
        "RUST_BACKTRACE=1 cargo test 2>&1 | tail -5",
        "cargo test"
    ));
    assert!(!runs_gate(
        "cargo test -p flywheel-hub --test it specs::one",
        "cargo test"
    ));
    assert!(!runs_gate("pytest tests/test_x.py::test_y", "pytest"));
    assert!(!runs_gate("cmake --build .", "make"));
    assert!(!runs_gate("cargo test 2>&1 specs::one", "cargo test"));
    assert!(runs_gate("cargo test 2>&1", "cargo test"));
    assert!(runs_gate(
        "scripts/check.sh",
        "CHECK_FULL=1 scripts/check.sh"
    ));
    assert!(runs_gate("bash scripts/check.sh", "bash scripts/check.sh"));
    assert!(!runs_gate("cargo test", "cargo fmt --check && cargo test"));
    assert!(!runs_gate("cargo test one", ""));
}

#[test]
fn the_landing_rules_note_names_what_the_project_set_and_nothing_otherwise() {
    use crate::flywheel::LandingRules;
    assert_eq!(review::landing_rules_note(&LandingRules::default()), "");
    let protected = review::landing_rules_note(&LandingRules {
        gate: None,
        protected: vec![".github/**".into(), "*.lock".into()],
    });
    assert!(protected.contains(".github/**, *.lock") && !protected.contains("gate"));
    let gate = review::landing_rules_note(&LandingRules {
        gate: Some("scripts/check.sh".into()),
        protected: Vec::new(),
    });
    assert!(gate.contains("(scripts/check.sh)") && !gate.contains("refuses any change"));
}

const SPEC_STATECHART: &[(&str, &[&str])] = &[
    (
        "asking",
        &["asking", "writing", "ready", "approved", "withdrawn"],
    ),
    (
        "writing",
        &["asking", "writing", "ready", "approved", "withdrawn"],
    ),
    (
        "ready",
        &["asking", "writing", "ready", "approved", "withdrawn"],
    ),
    ("approved", &["writing", "withdrawn"]),
    ("withdrawn", &[]),
];

const TASK_STATECHART: &[(&str, &[&str])] = &[
    (
        "pending",
        &["pending", "starting", "building", "stopped", "withdrawn"],
    ),
    (
        "starting",
        &["starting", "building", "stopped", "withdrawn"],
    ),
    (
        "building",
        &["building", "in_review", "stopped", "withdrawn"],
    ),
    (
        "in_review",
        &["in_review", "building", "landing", "stopped", "withdrawn"],
    ),
    ("landing", &["landing", "landed", "stopped"]),
    ("landed", &[]),
    ("stopped", &["stopped", "pending", "withdrawn"]),
    ("withdrawn", &[]),
];

fn charted(chart: &[(&str, &[&str])], from: &str, to: &str) -> bool {
    chart.iter().any(|(f, tos)| *f == from && tos.contains(&to))
}

#[test]
fn the_move_tables_are_the_statechart_and_the_store_triggers_follow_them() {
    let bump = "the spec or task move table changed: update this statechart, and add a specs.db \
                migration (bump SCHEMA) that runs moves_ddl() again, or stores opened before \
                keep the old triggers";
    for f in SpecState::ALL {
        for t in SpecState::ALL {
            assert_eq!(
                f.can_move(t),
                charted(SPEC_STATECHART, f.as_str(), t.as_str()),
                "spec {} -> {}: {bump}",
                f.as_str(),
                t.as_str()
            );
        }
    }
    for f in TaskState::ALL {
        for t in TaskState::ALL {
            assert_eq!(
                f.can_move(t),
                charted(TASK_STATECHART, f.as_str(), t.as_str()),
                "task {f} -> {t}: {bump}"
            );
        }
    }
    let (_dir, store) = store();
    let stored: String = store
        .with(|c| {
            c.query_row(
                "SELECT group_concat(sql, char(10)) FROM sqlite_master WHERE type = 'trigger' \
                 ORDER BY name",
                [],
                |r| r.get(0),
            )
        })
        .unwrap();
    for name in ["spec_state_moves", "spec_task_state_moves"] {
        assert!(stored.contains(name), "trigger {name} missing: {stored}");
    }
    assert_eq!(SCHEMA, 11, "{bump}");
}

fn approved_spec(store: &SpecStore, dir: &Path, tasks: &[&str], now: i64) -> String {
    let id = store
        .ask("lead", dir, &first_ask(&["q1"]), now)
        .unwrap()
        .spec
        .id;
    store.submit(&id, now).unwrap();
    approve_again(store, &id, tasks, now);
    id
}

fn approve_again(store: &SpecStore, id: &str, tasks: &[&str], now: i64) {
    let (_, version) = store
        .draft("lead", &parse_draft(&draft_json()).unwrap(), now)
        .unwrap();
    store
        .approved(id, version, Path::new("/x/spec.md"), "sha", now)
        .unwrap();
    let planned: Vec<(build::PlannedTask, String)> = tasks
        .iter()
        .map(|t| {
            (
                build::PlannedTask {
                    id: (*t).into(),
                    milestone: "M1".into(),
                    part: None,
                    goal: "g".into(),
                    notes: String::new(),
                    checks: Vec::new(),
                    prerequisites: Vec::new(),
                },
                format!("/t/{t}.json"),
            )
        })
        .collect();
    store.set_tasks(id, &planned, now).unwrap();
}

#[test]
fn the_store_refuses_a_move_outside_the_lifecycle_whoever_writes_it() {
    use TaskState::*;
    let (dir, store) = store();
    let id = approved_spec(&store, dir.path(), &["t1"], 1);
    let err = store
        .move_task(&id, "t1", &[Pending], Landed, None, 2)
        .unwrap_err();
    assert!(
        err.to_string().contains("outside the task lifecycle"),
        "{err}"
    );
    let raw = store.with(|c| {
        c.execute(
            "UPDATE spec_tasks SET state = 'landed' WHERE spec_id = ?1",
            params![id],
        )
    });
    assert!(raw.is_err(), "a raw pending -> landed write went through");
    let raw = store.with(|c| {
        c.execute(
            "UPDATE specs SET state = 'asking' WHERE id = ?1",
            params![id],
        )
    });
    assert!(raw.is_err(), "a raw approved -> asking write went through");
    assert!(store.withdraw(&id, 3).unwrap().is_ok());
    let raw = store.with(|c| {
        c.execute(
            "UPDATE specs SET state = 'approved' WHERE id = ?1",
            params![id],
        )
    });
    assert!(raw.is_err(), "a withdrawn spec came back");
    assert!(
        !store
            .move_task(&id, "t1", &[Stopped], Pending, None, 4)
            .unwrap()
    );
    assert_eq!(store.tasks(&id).unwrap()[0].state, Withdrawn);
}

#[derive(Debug, Clone)]
enum Act {
    StartWaiting(String),
    StartFailed(String),
    Link(String, String),
    Decline(String),
    BuilderGone(String, String),
    Submit(String, String, String),
    ChecksPass(String, String, String),
    ChecksFail(String, String, String),
    ReviewerLinked(String, String),
    ReviewReady(String),
    ReviewNotReady(String),
    SendBack(String, String),
    Landed(String),
    LandFailed(String),
    Retry(String),
    Withdraw,
    Reopen,
    Reapprove,
}

struct Seeded(u64);

impl Seeded {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

fn plan_from(snapshot: &[build::SpecTask], spec: SpecState, rng: &mut Seeded, n: u64) -> Act {
    use TaskState::*;
    match spec {
        SpecState::Writing => return Act::Reapprove,
        SpecState::Withdrawn => return Act::Withdraw,
        _ => {}
    }
    if rng.below(40) == 0 {
        return Act::Withdraw;
    }
    let reopenable = snapshot
        .iter()
        .all(|t| build::REOPENABLE.contains(&t.state));
    if rng.below(if reopenable { 6 } else { 40 }) == 0 {
        return Act::Reopen;
    }
    let t = &snapshot[rng.below(snapshot.len())];
    let task = t.task_id.clone();
    let session = t.session_id.clone().unwrap_or_else(|| format!("none-{n}"));
    let head = t.head.clone().unwrap_or_else(|| format!("none-{n}"));
    match (t.state, rng.below(3)) {
        (Pending, 0) => Act::StartWaiting(task),
        (Pending, 1) => Act::StartFailed(task),
        (Pending | Starting, _) => Act::Link(task, format!("b{n}")),
        (Building, 0) => Act::BuilderGone(task, session),
        (Building, 1) if t.head.is_none() => Act::Submit(task, session, format!("h{n}")),
        (Building, 1) => Act::ChecksPass(task, session, head),
        (Building, _) => Act::ChecksFail(task, session, head),
        (Review, 0) if t.reviewer_id.is_none() => Act::ReviewerLinked(task, format!("r{n}")),
        (Review, 0) => Act::ReviewReady(task),
        (Review, 1) => Act::SendBack(task, session),
        (Review, _) if rng.below(2) == 0 => Act::Decline(task),
        (Review, _) => Act::ReviewNotReady(task),
        (Landing, 0) => Act::LandFailed(task),
        (Landing, _) => Act::Landed(task),
        (Stopped, _) => Act::Retry(task),
        (Landed | Withdrawn, _) => Act::Withdraw,
    }
}

fn run(store: &SpecStore, id: &str, act: &Act, now: i64) {
    use TaskState::*;
    let r = match act {
        Act::StartWaiting(t) => store
            .move_task(id, t, &[Pending], Starting, Some("waiting"), now)
            .map(drop),
        Act::StartFailed(t) => store
            .stop_task(id, t, &[Pending], (None, None), "start failed", now)
            .map(drop),
        Act::Link(t, s) => match store.link_builder(id, t, &[Starting, Pending], s, now) {
            Ok(true) => store.note_session(id, t, s, build::BUILDER, now),
            other => other.map(drop),
        },
        Act::Decline(t) => store
            .stop_task(
                id,
                t,
                &[Starting, Review, Pending],
                (None, None),
                "declined",
                now,
            )
            .map(drop),
        Act::BuilderGone(t, s) => store
            .stop_task(id, t, &[Building], (None, Some(s)), "gone", now)
            .map(drop),
        Act::Submit(t, s, h) => store
            .set_submission(id, t, s, ("br", "base", h), "done")
            .map(drop),
        Act::ChecksPass(t, s, h) => store
            .move_checked(id, t, (s, h), Review, None, now)
            .map(drop),
        Act::ChecksFail(t, s, h) => store
            .move_checked(id, t, (s, h), Building, Some("checks failed"), now)
            .map(drop),
        Act::ReviewerLinked(t, s) => store.link_reviewer(id, t, s, now).map(drop),
        Act::ReviewReady(t) => store
            .move_task(id, t, &[Review], Landing, None, now)
            .map(drop),
        Act::ReviewNotReady(t) => store
            .stop_task(id, t, &[Review], (None, None), "not READY", now)
            .map(drop),
        Act::SendBack(t, s) => store.send_back(id, t, s, 3, "sent back", now).map(drop),
        Act::Landed(t) => store
            .move_task(id, t, &[Landing], Landed, None, now)
            .map(drop),
        Act::LandFailed(t) => store
            .stop_task(id, t, &[Landing], (None, None), "land failed", now)
            .map(drop),
        Act::Retry(t) => store
            .move_task(id, t, &[Stopped], Pending, None, now)
            .map(drop),
        Act::Withdraw => store.withdraw(id, now).map(drop),
        Act::Reopen => store.reopen(id, now).map(drop),
        Act::Reapprove => {
            if store.get(id).unwrap().spec.state == SpecState::Writing {
                approve_again(store, id, &["t1", "t2", "t3"], now);
            }
            Ok(())
        }
    };
    if let Err(e) = r {
        let refused = matches!(e, SpecError::Invalid(_) | SpecError::NotFound(_));
        assert!(refused, "{act:?} broke the store: {e}");
        assert!(
            !e.to_string().contains("outside"),
            "{act:?} asked for a move outside the lifecycle: {e}"
        );
    }
}

#[test]
fn stale_interleavings_of_build_steps_never_break_the_lifecycle() {
    use TaskState::*;
    for seed in 1..=64u64 {
        let (dir, store) = store();
        store
            .with(|c| c.pragma_update(None, "synchronous", "OFF"))
            .unwrap();
        let id = approved_spec(&store, dir.path(), &["t1", "t2", "t3"], 1);
        let mut rng = Seeded(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        let mut planned: Vec<Act> = Vec::new();
        let mut before = store.tasks(&id).unwrap();
        let mut spec_before = store.get(&id).unwrap().spec.state;
        let mut ever_built = false;
        let mut trail: Vec<Act> = Vec::new();
        for step in 0..240u64 {
            let now = 10 + step as i64;
            if planned.is_empty() || rng.below(3) == 0 {
                planned.push(plan_from(&before, spec_before, &mut rng, step));
                continue;
            }
            let act = planned.remove(rng.below(planned.len()));
            trail.push(act.clone());
            run(&store, &id, &act, now);
            let after = store.tasks(&id).unwrap();
            let spec_after = store.get(&id).unwrap().spec.state;
            let why = format!("seed {seed} step {step}, acts {trail:?}");
            assert!(
                spec_before == spec_after
                    || charted(SPEC_STATECHART, spec_before.as_str(), spec_after.as_str()),
                "spec {} -> {}: {why}",
                spec_before.as_str(),
                spec_after.as_str()
            );
            let replaced = matches!(act, Act::Reapprove) && spec_before == SpecState::Writing;
            if spec_before == SpecState::Approved && spec_after == SpecState::Writing {
                assert!(!ever_built, "reopened after a builder started: {why}");
            }
            for t in &after {
                if let Some(b) = before
                    .iter()
                    .find(|b| b.task_id == t.task_id)
                    .filter(|_| !replaced)
                {
                    assert!(
                        b.state == t.state
                            || charted(TASK_STATECHART, b.state.as_str(), t.state.as_str()),
                        "task {} {} -> {}: {why}",
                        t.task_id,
                        b.state,
                        t.state
                    );
                    if b.state.is_final() {
                        assert_eq!(b.state, t.state, "final task {} moved: {why}", t.task_id);
                    }
                }
                if t.state.is_active() && t.state != Starting {
                    assert_eq!(
                        spec_after,
                        SpecState::Approved,
                        "{} active on an unapproved spec: {why}",
                        t.task_id
                    );
                    assert!(
                        t.session_id.is_some(),
                        "{} active without a builder: {why}",
                        t.task_id
                    );
                    ever_built = true;
                }
                if spec_after == SpecState::Withdrawn {
                    assert!(
                        t.state.is_final(),
                        "{} is {} on a withdrawn spec: {why}",
                        t.task_id,
                        t.state
                    );
                }
            }
            if spec_after == SpecState::Withdrawn {
                break;
            }
            before = after;
            spec_before = spec_after;
        }
    }
}

#[test]
fn a_schema_9_specs_db_gains_the_move_triggers() {
    use TaskState::*;
    let (dir, store) = store();
    let id = approved_spec(&store, dir.path(), &["t1"], 1);
    store
        .with(|c| {
            c.execute_batch(
                "DROP TRIGGER spec_state_moves; DROP TRIGGER spec_task_state_moves;
                 PRAGMA user_version = 9;",
            )
        })
        .unwrap();
    drop(store);
    let store = SpecStore::new(dir.path());
    let raw = store.with(|c| {
        c.execute(
            "UPDATE spec_tasks SET state = ?2 WHERE spec_id = ?1",
            params![id, Landed],
        )
    });
    assert!(
        raw.is_err(),
        "the upgrade left spec_tasks without its trigger"
    );
    let raw = store.with(|c| {
        c.execute(
            "UPDATE specs SET state = 'asking' WHERE id = ?1",
            params![id],
        )
    });
    assert!(raw.is_err(), "the upgrade left specs without its trigger");
    assert_eq!(store.tasks(&id).unwrap()[0].state, Pending);
}

#[test]
fn a_lost_reviewer_start_is_dropped_only_as_it_was_seen() {
    use build::TaskState::*;
    let dir = tempfile::tempdir().unwrap();
    let store = SpecStore::new(dir.path());
    let id = approved_spec(&store, dir.path(), &["t1", "t2"], 1);
    assert!(
        store
            .move_task(&id, "t1", &[Pending], Building, None, 2)
            .unwrap()
    );
    assert!(
        store
            .move_task(&id, "t1", &[Building], Review, None, 3)
            .unwrap()
    );
    assert!(
        store
            .set_start(&id, "t1", Review, Some("reviewer:a"))
            .unwrap()
    );
    assert!(!store.drop_lost_reviewer_start(&id, "t1", None).unwrap());
    assert!(
        !store
            .drop_lost_reviewer_start(&id, "t1", Some("reviewer:b"))
            .unwrap()
    );
    assert!(store.link_reviewer(&id, "t1", "r1", 4).unwrap());
    assert!(!store.drop_lost_reviewer_start(&id, "t1", None).unwrap());
    assert!(
        !store
            .drop_lost_reviewer_start(&id, "t1", Some("reviewer:a"))
            .unwrap()
    );
    assert_eq!(
        store.tasks(&id).unwrap()[0].reviewer_id.as_deref(),
        Some("r1")
    );
    assert!(
        store
            .move_task(&id, "t2", &[Pending], Building, None, 2)
            .unwrap()
    );
    assert!(
        store
            .move_task(&id, "t2", &[Building], Review, None, 3)
            .unwrap()
    );
    assert!(
        store
            .set_start(&id, "t2", Review, Some("reviewer:a"))
            .unwrap()
    );
    assert!(
        store
            .drop_lost_reviewer_start(&id, "t2", Some("reviewer:a"))
            .unwrap()
    );
    assert_eq!(store.tasks(&id).unwrap()[1].start_id, None);
    assert!(
        !store
            .drop_lost_reviewer_start(&id, "t2", Some("reviewer:a"))
            .unwrap()
    );
    assert!(store.drop_lost_reviewer_start(&id, "t2", None).unwrap());
}

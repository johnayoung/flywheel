use super::*;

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
        "name": "My spec", "outcome": "  it works  ",
        "scope_in": ["a", "  "], "scope_out": ["b"],
        "criteria": [
            {"id": "C1", "text": "does a"},
            {"id": "C2", "text": "looks | right"}
        ]
    })
}

fn store() -> (tempfile::TempDir, SpecStore) {
    let dir = tempfile::tempdir().unwrap();
    let store = SpecStore::new(dir.path());
    (dir, store)
}

fn redraft(store: &SpecStore, session: &str, draft: &Draft, now: i64) -> Res<(Spec, i64)> {
    store
        .draft(session, Path::new("/"), &Opening::default(), draft, now)
        .map(|d| (d.spec, d.version))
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
    let none = parse_ask(&json!({"questions": []})).unwrap_err();
    assert!(none.contains("spec_draft"), "{none}");
    let thirty: Vec<Value> = (0..30).map(|i| question(&format!("q{i}"))).collect();
    let ask = parse_ask(&json!({"questions": thirty})).unwrap();
    assert_eq!(ask.questions.len(), 30);
    assert!(
        parse_ask(&json!({"name": "Not A Slug", "questions": [question("q1")]}))
            .unwrap_err()
            .contains("kebab")
    );
    let twice = parse_ask(&json!({"questions": [question("q1"), question("q1")]}));
    assert!(twice.unwrap_err().contains("twice"));
}

#[test]
fn the_first_ask_creates_the_spec_and_later_ones_open_batches() {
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
    let ids: Vec<String> = (8..=37).map(|i| format!("q{i}")).collect();
    let ids: Vec<&str> = ids.iter().map(String::as_str).collect();
    let asked = store.ask("s1", &folder, &more(&ids), 43).unwrap();
    assert_eq!(asked.batch, 3);
    let (_, _, sent) = store.submit(&id, 44).unwrap();
    assert_eq!(sent.len(), 30);

    drop(store);
    let again = SpecStore::new(dir.path());
    let record = again.get(&id).unwrap();
    assert_eq!(record.batches.len(), 3);
    assert_eq!(record.questions.len(), 37);
    assert_eq!(record.questions[0].qid, "q1");
    assert_eq!(record.questions[0].answer, Some(you(0)));
    assert_eq!(again.bound("s1").unwrap().unwrap().id, id);
}

#[test]
fn a_first_draft_opens_the_spec_ready_without_a_question() {
    let (dir, store) = store();
    let draft = parse_draft(&draft_json()).unwrap();
    let refused = redraft(&store, "s1", &draft, 1).unwrap_err();
    assert!(refused.to_string().contains("name is missing"), "{refused}");
    let opening = parse_opening(&json!({"name": "my-spec"})).unwrap();
    let refused = store
        .draft("s1", dir.path(), &opening, &draft, 1)
        .unwrap_err();
    assert!(
        refused.to_string().contains("request is missing"),
        "{refused}"
    );
    assert!(store.list().unwrap().is_empty());

    let opening = parse_opening(&json!({"name": "my-spec", "request": "build it"})).unwrap();
    let first = store.draft("s1", dir.path(), &opening, &draft, 2).unwrap();
    assert_eq!((first.version, first.created), (1, true));
    assert_eq!(first.spec.state, SpecState::Ready);
    assert_eq!(first.spec.name, "my-spec");
    assert_eq!(first.spec.request, "build it");
    assert_eq!(first.spec.folder, dir.path());
    let again = store.draft("s1", dir.path(), &opening, &draft, 3).unwrap();
    assert_eq!((again.version, again.created), (2, false));
    let (record, _) = store.approvable(&first.spec.id).unwrap();
    assert!(record.batches.is_empty() && record.questions.is_empty());
    assert!(!resume_prompt(&record).contains("Answers so far"));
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
    assert!(prompt.contains("Reply with spec_ask"));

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
fn drafts_are_versioned_and_only_a_thin_what_draft_is_taken() {
    let (dir, store) = store();
    let id = store
        .ask("s1", dir.path(), &first_ask(&["q1"]), 1)
        .unwrap()
        .spec
        .id;
    let draft = parse_draft(&draft_json()).unwrap();
    assert_eq!(draft.outcome, "it works");
    assert_eq!(draft.scope_in, ["a"]);
    let (spec, v1) = redraft(&store, "s1", &draft, 2).unwrap();
    assert_eq!((spec.state, v1), (SpecState::Asking, 1));
    store.submit(&id, 3).unwrap();
    let (spec, v2) = redraft(&store, "s1", &draft, 4).unwrap();
    assert_eq!((spec.state, v2), (SpecState::Ready, 2));

    let mut many = draft_json();
    many["criteria"] = json!(
        (1..=20)
            .map(|i| json!({"id": format!("C{i}"), "text": format!("does {i}")}))
            .collect::<Vec<_>>()
    );
    assert_eq!(parse_draft(&many).unwrap().criteria.len(), 20);
    many["criteria"] = json!(
        (1..=500)
            .map(
                |i| json!({"id": format!("C{i}"), "text": format!("does {i} {}", "x".repeat(1000))})
            )
            .collect::<Vec<_>>()
    );
    assert_eq!(parse_draft(&many).unwrap().criteria.len(), 500);
    many["outcome"] = json!("x".repeat(MAX_DRAFT_BYTES));
    let err = parse_draft(&many).unwrap_err();
    assert!(
        err.contains("at most 1048576 are taken") && err.contains("nothing was recorded"),
        "{err}"
    );
    let mut checked = draft_json();
    checked["criteria"][0]["check"] = json!({"kind": "command", "how": "cargo test"});
    let err = parse_draft(&checked).unwrap_err();
    assert!(err.contains("criterion 1 has check"), "{err}");
    for extra in [
        "decisions",
        "milestones",
        "size",
        "estimate",
        "background",
        "mockup",
    ] {
        let mut more = draft_json();
        more[extra] = json!("x");
        let err = parse_draft(&more).unwrap_err();
        assert!(
            err.contains(&format!("draft has {extra}")),
            "{extra}: {err}"
        );
    }
    let mut twice = draft_json();
    twice["criteria"][1]["id"] = json!("C1");
    assert!(parse_draft(&twice).unwrap_err().contains("twice"));
    let mut none = draft_json();
    none["criteria"] = json!([]);
    assert!(parse_draft(&none).unwrap_err().contains("criteria"));
    let mut empty = draft_json();
    empty["outcome"] = json!(" ");
    assert!(parse_draft(&empty).unwrap_err().contains("outcome"));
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
    redraft(&store, "s1", &parse_draft(&draft_json()).unwrap(), 10).unwrap();
    let (record, draft) = store.approvable(&id).unwrap();
    let markdown = render_markdown(&record.spec, &draft, 1_764_720_000_000);
    assert!(markdown.starts_with("# My spec\n"));
    assert!(markdown.contains("## Outcome\n\nit works\n"));
    assert!(markdown.contains("## In scope\n\n- a\n"));
    assert!(markdown.contains("## Out of scope\n\n- b\n"));
    assert!(markdown.contains("## Done when\n\n- **C1**: does a\n- **C2**: looks | right\n"));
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
    let err = redraft(&store, "s1", &parse_draft(&draft_json()).unwrap(), 12).unwrap_err();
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
    redraft(&store, "s1", &parse_draft(&draft_json()).unwrap(), 5).unwrap();
    let record = store.get(&id).unwrap();
    let prompt = resume_prompt(&record);
    assert!(prompt.contains("build the thing"));
    assert!(prompt.contains("- theme q1 [q1]: first"));
    assert!(prompt.contains("- theme q2 [q2]: in my words"));
    assert!(prompt.contains("- theme q3 [q3]: not answered yet"));
    assert!(prompt.contains("Latest draft (v1)"));
    assert!(prompt.contains("\"outcome\":\"it works\""));
    assert!(prompt.contains("A batch of questions is open: end your turn"));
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
    assert_eq!(record.spec.build_session_id, None);
    let again = SpecStore::new(dir.path());
    assert_eq!(again.get("spec-0000aaaa").unwrap().spec.name, "old-one");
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
    second.opening.name = Some("second".into());
    let asked = store.ask("other", Path::new("/tmp"), &second, 6).unwrap();
    assert_eq!(asked.spec.posted_by.as_deref(), Some("you"));
    let mut third = first_ask(&["q1"]);
    third.opening.name = Some("third".into());
    let asked = store.ask("bare", Path::new("/tmp"), &third, 7).unwrap();
    assert_eq!(asked.spec.posted_by, None);
}

#[test]
fn start_prompt_asks_for_a_thin_what_spec() {
    let prompt = start_prompt("build the thing");
    assert!(prompt.contains("build the thing"));
    assert!(prompt.contains("work out what is truly ambiguous"));
    assert!(prompt.contains("until it is very clear what is being built"));
    assert!(prompt.contains("at once if nothing is ambiguous"));
    assert!(prompt.contains("as many criteria as the outcome needs"));
    assert!(!prompt.contains(|c: char| c.is_ascii_digit()), "{prompt}");
    assert!(prompt.contains("simplest option"));
    assert!(prompt.contains("no claims about code, no file paths, no test commands"));
    for gone in [
        "held-out",
        "command check",
        "milestone",
        "estimate",
        "decision",
    ] {
        assert!(!prompt.contains(gone), "{gone}: {prompt}");
    }
}

#[test]
fn a_schema_11_specs_db_drops_the_build_tables_and_renders_old_drafts() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(SPECS_FILE);
    let old_draft = json!({
        "name": "Old spec", "size": "L", "outcome": "it worked",
        "background": "long", "scope_in": ["x"], "scope_out": [],
        "criteria": [
            {"id": "C1", "text": "does x", "check": {"kind": "command", "how": "cargo test x"},
             "visibility": "held-out", "milestone": "M1", "limits": true}
        ],
        "decisions": [{"text": "one way", "source": "operator"}],
        "milestones": [{"name": "M1", "what": "all", "risk": true,
                        "parts": [{"name": "p", "what": "w", "criteria": ["C1"]}]}],
        "mockup": "m", "interactions": [{"what": "click", "criterion": "C1"}],
        "estimate": {"sessions": 3, "hours": 2.0, "cost_usd": 9.5}
    });
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch(V1_DDL).unwrap();
        conn.execute_batch(
            "ALTER TABLE specs ADD COLUMN landed_at INTEGER;
             CREATE TABLE spec_posters (session_id TEXT PRIMARY KEY, posted_by TEXT NOT NULL, \
             posted_by_session TEXT, posted_by_name TEXT);",
        )
        .unwrap();
        conn.execute_batch(
            "ALTER TABLE specs ADD COLUMN posted_by TEXT;
             ALTER TABLE specs ADD COLUMN posted_by_session TEXT;
             ALTER TABLE specs ADD COLUMN posted_by_name TEXT;
             CREATE TABLE spec_tasks (spec_id TEXT, task_id TEXT, state TEXT);
             CREATE TABLE spec_sessions (spec_id TEXT, session_id TEXT);
             CREATE TABLE spec_reviews (spec_id TEXT, version INTEGER);
             CREATE TABLE spec_leftovers (spec_id TEXT, item TEXT);
             CREATE TRIGGER spec_task_state_moves BEFORE UPDATE OF state ON spec_tasks
             BEGIN SELECT 1; END;
             INSERT INTO specs (id, name, request, folder, state, size, created_at, approved_at)
             VALUES ('spec-0000dddd', 'old-spec', 'r', '/tmp', 'approved', 'L', 1, 2);
             INSERT INTO specs (id, name, request, folder, state, size, created_at)
             VALUES ('spec-0000eeee', 'old-draft', 'r', '/tmp', 'writing', 'S', 3);",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO spec_drafts (spec_id, version, body_json, at) VALUES (?1, 3, ?2, 2)",
            params!["spec-0000dddd", old_draft.to_string()],
        )
        .unwrap();
        conn.pragma_update(None, "user_version", 11).unwrap();
    }
    let store = SpecStore::new(dir.path());
    let record = store.get("spec-0000dddd").unwrap();
    let draft = record.draft.clone().expect("the old draft loads");
    assert_eq!(draft.version, 3);
    assert_eq!(draft.body.outcome, "it worked");
    assert_eq!(draft.body.criteria[0].text, "does x");
    let markdown = render_markdown(&record.spec, &draft, 2);
    assert!(markdown.contains("- **C1**: does x"), "{markdown}");
    assert!(!markdown.contains("held-out") && !markdown.contains("cargo test"));
    assert!(
        record.spec.legacy,
        "an approved spec from the old pipeline is legacy"
    );
    assert_eq!(record.spec.build_session_id, None);
    assert!(!store.get("spec-0000eeee").unwrap().spec.legacy);
    assert_eq!(store.list().unwrap().len(), 2);
    let conn = rusqlite::Connection::open(&path).unwrap();
    let left: i64 = conn
        .query_row(
            "SELECT count(*) FROM sqlite_master WHERE name IN ('spec_tasks', 'spec_sessions', \
             'spec_reviews', 'spec_leftovers', 'spec_task_state_moves')",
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

const SPEC_STATECHART: &[(&str, &[&str])] = &[
    ("asking", &["asking", "writing", "ready", "approved"]),
    ("writing", &["asking", "writing", "ready", "approved"]),
    ("ready", &["asking", "writing", "ready", "approved"]),
    ("approved", &["writing"]),
];

fn charted(chart: &[(&str, &[&str])], from: &str, to: &str) -> bool {
    chart.iter().any(|(f, tos)| *f == from && tos.contains(&to))
}

#[test]
fn the_move_table_is_the_statechart_and_the_store_trigger_follows_it() {
    let bump = "the spec move table changed: update this statechart, and add a specs.db \
                migration (bump SCHEMA) that runs moves_ddl() again, or stores opened before \
                keep the old trigger";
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
    let (_dir, store) = store();
    let stored: String = store
        .with(|c| {
            c.query_row(
                "SELECT group_concat(sql, char(10)) FROM sqlite_master WHERE type = 'trigger'",
                [],
                |r| r.get(0),
            )
        })
        .unwrap();
    assert!(stored.contains("spec_state_moves"), "{stored}");
    assert_eq!(SCHEMA, 13, "{bump}");
}

fn approved_spec(store: &SpecStore, dir: &Path, now: i64) -> String {
    let id = store
        .ask("lead", dir, &first_ask(&["q1"]), now)
        .unwrap()
        .spec
        .id;
    store.submit(&id, now).unwrap();
    let (_, version) = redraft(store, "lead", &parse_draft(&draft_json()).unwrap(), now).unwrap();
    store
        .approved(&id, version, Path::new("/x/spec.md"), "sha", now)
        .unwrap();
    id
}

#[test]
fn the_store_refuses_a_move_outside_the_lifecycle_whoever_writes_it() {
    let (dir, store) = store();
    let id = approved_spec(&store, dir.path(), 1);
    let raw = store.with(|c| {
        c.execute(
            "UPDATE specs SET state = 'asking' WHERE id = ?1",
            params![id],
        )
    });
    assert!(raw.is_err(), "a raw approved -> asking write went through");
}

fn rows_of(store: &SpecStore, id: &str) -> i64 {
    store
        .with(|c| {
            let mut n = c.query_row(
                "SELECT count(*) FROM specs WHERE id = ?1",
                params![id],
                |r| r.get(0),
            )?;
            for table in SPEC_ROWS {
                n += c.query_row(
                    &format!("SELECT count(*) FROM {table} WHERE spec_id = ?1"),
                    params![id],
                    |r| r.get::<_, i64>(0),
                )?;
            }
            Ok(n)
        })
        .unwrap()
}

#[test]
fn scrap_deletes_every_row_of_one_unapproved_spec_and_frees_its_name() {
    let (dir, store) = store();
    let ask = |session: &str| {
        store
            .ask(session, dir.path(), &first_ask(&["q1"]), 1)
            .unwrap()
            .spec
            .id
    };
    let id = ask("s1");
    store.discuss(&id, "q1", "why?", 2).unwrap();
    store.submit(&id, 3).unwrap();
    redraft(&store, "s1", &parse_draft(&draft_json()).unwrap(), 4).unwrap();
    assert!(rows_of(&store, &id) >= 5);
    store.scrap(&id).unwrap();
    assert_eq!(rows_of(&store, &id), 0);
    assert!(matches!(store.scrap(&id), Err(SpecError::NotFound(_))));

    let again = ask("s2");
    assert_ne!(again, id);
    store.scrap(&again).unwrap();
    let approved = approved_spec(&store, dir.path(), 5);
    let before = rows_of(&store, &approved);
    assert!(matches!(store.scrap(&approved), Err(SpecError::Invalid(_))));
    assert_eq!(rows_of(&store, &approved), before);
}

#[test]
fn a_schema_12_specs_db_loses_its_withdrawn_specs_and_keeps_the_rest() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(SPECS_FILE);
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        migrate(&conn, 0).unwrap();
        conn.execute_batch(
            "INSERT INTO specs (id, name, request, folder, state, created_at)
             VALUES ('gone', 'gone', 'r', '/tmp', 'withdrawn', 1),
                    ('kept', 'kept', 'r', '/tmp', 'writing', 2);
             INSERT INTO spec_batches (spec_id, batch, opened_at) VALUES ('gone', 1, 1), ('kept', 1, 1);
             INSERT INTO spec_messages (spec_id, qid, seq, who, text, at)
             VALUES ('gone', 'q1', 1, 'you', 't', 1);
             INSERT INTO spec_drafts (spec_id, version, body_json, at) VALUES ('gone', 1, '{}', 1);",
        )
        .unwrap();
        conn.pragma_update(None, "user_version", 12).unwrap();
    }
    let store = SpecStore::new(dir.path());
    assert_eq!(rows_of(&store, "gone"), 0);
    assert_eq!(rows_of(&store, "kept"), 2);
    assert_eq!(store.get("kept").unwrap().spec.state, SpecState::Writing);
}

#[test]
fn a_build_session_is_recorded_on_an_approved_spec_and_reopen_clears_it() {
    let (dir, store) = store();
    let id = approved_spec(&store, dir.path(), 1);
    let spec = store.set_build(&id, "b1").unwrap();
    assert_eq!(spec.build_session_id.as_deref(), Some("b1"));
    assert_eq!(summary(&store.get(&id).unwrap())["build"], "b1");
    assert!(store.reopen(&id, None).is_err(), "reopen saw a stale build");
    let spec = store.reopen(&id, Some("b1")).unwrap();
    assert_eq!(spec.state, SpecState::Writing);
    assert_eq!(spec.build_session_id, None);
    assert_eq!(spec.export_path, None);
    assert!(store.set_build(&id, "b2").is_err());
    assert!(store.reopen(&id, None).is_err());
    assert_eq!(store.open_spec_sessions().unwrap(), vec!["lead".to_owned()]);
    let prompt = build_prompt("my-spec", "/x/spec.md");
    assert!(prompt.contains("/x/spec.md") && prompt.contains("use workers"));
}

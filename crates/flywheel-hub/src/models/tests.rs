use super::*;
use SessionKind::{Claude, Codex, Gemini};
use std::sync::atomic::{AtomicUsize, Ordering};

const CLAUDE: &str = include_str!("../../tests/fixtures/models/claude.jsonl");
const CODEX: &str = include_str!("../../tests/fixtures/models/codex.json");
const AGY: &str = include_str!("../../tests/fixtures/models/agy.txt");

fn pairs(models: &[Model]) -> Vec<(&str, &str)> {
    models
        .iter()
        .map(|m| (m.id.as_str(), m.label.as_str()))
        .collect()
}

#[test]
fn claude_lists_its_aliases_with_the_version_each_runs() {
    let text = format!("{{\"type\":\"system\"}}\nnot json\n{CLAUDE}");
    let models = parse(Claude, &text).unwrap();
    assert_eq!(
        pairs(&models),
        [
            ("opus", "Opus 5.6"),
            ("fable", "Fable 5.2"),
            ("sonnet", "Sonnet 5.6"),
            ("haiku", "Haiku 5.5"),
        ]
    );
    assert_eq!(models[0].efforts.as_deref().unwrap(), claude::EFFORTS);
}

#[test]
fn claude_models_without_a_version_or_efforts_still_list() {
    let line = |models: &str| {
        format!(
            r#"{{"type":"control_response","response":{{"response":{{"models":[{models}]}}}}}}"#
        )
    };
    let models = parse(
        Claude,
        &line(
            r#"{"value":"nova","displayName":"Nova","description":"Fast · cheap","supportsEffort":false},{"value":"bare"},{"displayName":"no id"},{"value":"--flag"}"#,
        ),
    )
    .unwrap();
    assert_eq!(pairs(&models), [("nova", "Nova"), ("bare", "bare")]);
    assert_eq!(models[0].efforts, Some(Vec::new()));
    assert_eq!(models[1].efforts, None);
}

#[test]
fn codex_lists_what_it_shows_in_its_own_order_with_efforts_the_hub_takes() {
    let models = parse(Codex, CODEX).unwrap();
    assert_eq!(
        pairs(&models),
        [
            ("gpt-6.3-astra", "GPT-6.3-Astra"),
            ("gpt-6.2-sol", "GPT-6.2-Sol"),
            ("gpt-6-luna", "GPT-6-Luna"),
        ]
    );
    assert_eq!(models[0].efforts.as_deref().unwrap(), codex::EFFORTS);
    assert!(
        !models[2]
            .efforts
            .as_ref()
            .unwrap()
            .contains(&"ultra".to_owned())
    );
}

#[test]
fn gemini_lists_its_tabbed_lines_only() {
    let models = parse(Gemini, AGY).unwrap();
    assert_eq!(models.len(), 7);
    assert_eq!(
        pairs(&models)[0],
        ("gemini-4-neon-high", "Gemini Neon (High)")
    );
    assert!(models.iter().all(|m| m.efforts.is_none()));
}

#[test]
fn malformed_answers_are_errors_that_repeat_nothing_of_the_output() {
    let cut = &CLAUDE[..CLAUDE.len() / 2];
    let account = r#"{"type":"control_response","response":{"response":{"account":{"email":"someone@example.com"}}}}"#;
    for (kind, text) in [
        (Claude, ""),
        (Claude, cut),
        (Claude, account),
        (Claude, "[1,2]"),
        (Codex, ""),
        (Codex, &CODEX[..CODEX.len() / 2]),
        (Codex, r#"{"models":"none"}"#),
        (Codex, r#"{"models":[]}"#),
        (Gemini, "Fetching available models...\nnot signed in\n"),
        (Gemini, "\t\n"),
    ] {
        let error = parse(kind, text).unwrap_err();
        assert!(error.contains("without a model list"), "{error}");
        assert!(!error.contains('@'), "{error}");
    }
}

fn stamp(version: u32) -> Stamp {
    Stamp {
        program: PathBuf::from("/bin/agent"),
        modified: None,
        bytes: 1,
        version: Some((version, 0, 0)),
    }
}

fn catalog(fresh_for: Duration, retry_after: Duration) -> Arc<Catalog> {
    Arc::new(Catalog::with_times(fresh_for, retry_after))
}

const HOUR: Duration = Duration::from_secs(3600);

fn found(id: &str) -> Result<Vec<Model>, String> {
    Ok(vec![model(id, None, None)])
}

fn unasked() -> Result<Vec<Model>, String> {
    panic!("looked up again")
}

fn settled(catalog: &Arc<Catalog>, key: &Key) -> Listed {
    let entries = catalog.lock();
    let (entries, timeout) = catalog
        .settled
        .wait_timeout_while(entries, Duration::from_secs(20), |all| {
            all.get(key).is_some_and(|e| e.running)
        })
        .unwrap();
    assert!(!timeout.timed_out());
    entries[key].view()
}

fn first(listed: &Listed) -> &str {
    &listed.models[0].id
}

#[test]
fn a_fresh_list_is_kept_per_login_until_the_cli_changes() {
    let catalog = catalog(HOUR, HOUR);
    let own: Key = (Claude, None);
    let work: Key = (Claude, Some("work".into()));
    assert_eq!(
        first(&catalog.get(own.clone(), stamp(1), || found("one"))),
        "one"
    );
    assert_eq!(
        first(&catalog.get(work.clone(), stamp(1), || found("theirs"))),
        "theirs"
    );
    assert_eq!(first(&catalog.get(own.clone(), stamp(1), unasked)), "one");
    let stale = catalog.get(own.clone(), stamp(2), || found("two"));
    assert_eq!(first(&stale), "one", "the last good list is served at once");
    assert!(stale.refreshing);
    let now = settled(&catalog, &own);
    assert_eq!((first(&now), now.refreshing), ("two", false));
    assert_eq!(first(&catalog.get(work, stamp(1), unasked)), "theirs");
}

#[test]
fn an_old_list_is_refreshed_and_survives_a_failed_refresh() {
    let catalog = catalog(Duration::ZERO, HOUR);
    let key: Key = (Codex, None);
    catalog.get(key.clone(), stamp(1), || found("one"));
    catalog.get(key.clone(), stamp(1), || Err("offline".into()));
    let kept = settled(&catalog, &key);
    assert_eq!(first(&kept), "one");
    assert_eq!(kept.error.as_deref(), Some("offline"));
    let waits = catalog.get(key.clone(), stamp(1), unasked);
    assert_eq!(first(&waits), "one", "a failure is not retried at once");
    catalog.get(key.clone(), stamp(2), || found("two"));
    let back = settled(&catalog, &key);
    assert_eq!((first(&back), &back.error), ("two", &None));
}

#[test]
fn a_first_lookup_that_fails_says_why_and_is_tried_again_later() {
    let catalog = catalog(HOUR, Duration::ZERO);
    let key: Key = (Gemini, None);
    let failed = catalog.get(key.clone(), stamp(1), || Err("not signed in".into()));
    assert_eq!(failed.error.as_deref(), Some("not signed in"));
    assert!(failed.models.is_empty() && !failed.refreshing);
    let now = catalog.get(key, stamp(1), || found("one"));
    assert_eq!((first(&now), &now.error), ("one", &None));
}

#[test]
fn a_refresh_that_dies_does_not_leave_the_list_refreshing() {
    let catalog = catalog(Duration::ZERO, HOUR);
    let key: Key = (Claude, None);
    catalog.get(key.clone(), stamp(1), || found("one"));
    catalog.get(key.clone(), stamp(1), unasked);
    let after = settled(&catalog, &key);
    assert_eq!((first(&after), after.refreshing), ("one", false));
    assert!(after.error.unwrap().contains("stopped before"));
}

#[test]
fn requests_at_the_same_time_share_one_lookup() {
    let catalog = catalog(HOUR, HOUR);
    let asked = Arc::new(AtomicUsize::new(0));
    let (arrived, arrivals) = std::sync::mpsc::channel();
    let arrivals = Arc::new(Mutex::new(arrivals));
    std::thread::scope(|scope| {
        for _ in 0..6 {
            let (asked, arrivals) = (Arc::clone(&asked), Arc::clone(&arrivals));
            let (catalog, arrived) = (&catalog, arrived.clone());
            scope.spawn(move || {
                arrived.send(()).unwrap();
                let listed = catalog.get((Claude, None), stamp(1), move || {
                    asked.fetch_add(1, Ordering::SeqCst);
                    let arrivals = arrivals.lock().unwrap();
                    for _ in 0..6 {
                        arrivals.recv_timeout(Duration::from_secs(20)).unwrap();
                    }
                    found("one")
                });
                assert_eq!(first(&listed), "one");
            });
        }
    });
    assert_eq!(asked.load(Ordering::SeqCst), 1);
}

#[cfg(unix)]
#[test]
fn the_cli_is_asked_with_the_logins_environment_and_a_failure_hides_its_output() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let program = dir.path().join("agy");
    let script = |body: &str| {
        std::fs::write(&program, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
    };
    let env = EnvChange {
        set: vec![("LOGIN".into(), "work".into())],
        remove: vec!["HOME".into()],
    };
    script(r#"printf '%s\t%s\n' "gemini-$LOGIN" "Home ${HOME-unset} in $PWD""#);
    let models = look_up(Gemini, &program, &env).unwrap();
    assert_eq!(pairs(&models), [("gemini-work", "Home unset in /")]);
    script("echo someone@example.com >&2; echo someone@example.com; exit 3");
    let error = look_up(Gemini, &program, &env).unwrap_err();
    assert_eq!(error, "Gemini did not list its models (exit code 3)");
    let missing = look_up(Gemini, &dir.path().join("none"), &env).unwrap_err();
    assert!(missing.contains("not installed"), "{missing}");
}

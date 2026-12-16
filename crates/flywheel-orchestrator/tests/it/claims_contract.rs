use crate::pg_container;

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::{Arc, Barrier};
use std::thread;

use chrono::{DateTime, Duration, TimeZone, Utc};
use rusqlite::Connection;

use flywheel_orchestrator::claims::{
    CURRENT_ORCH_SCHEMA_VERSION, ClaimStore, ClaimStoreError, DEFAULT_PAUSE_ACCOUNT,
    EVENT_ACQUIRED, EVENT_EXPIRED, EVENT_RELEASED, EVENT_RENEWED, EVENT_STOLEN, GraphSnapshotItem,
    InMemoryClaimStore, ORCH_PARTITIONED_TABLES, ORCH_PAUSE_CLEARS_TABLE, PAUSE_CLEAR_VIA_CLI,
    PAUSE_CLEAR_VIA_HUB, REASON_AWAITING_APPROVAL, REASON_PREREQUISITE_MISSING,
    STOP_DANGLING_PREREQUISITE, STOP_NO_OP_CYCLE, STOP_PREPARE_SKIP, SessionPauseClear,
    SqliteClaimStore, WorkItemObservation, conflict_keys,
};
use flywheel_orchestrator::claims_postgres::PostgresClaimStore;
use pg_container::Postgres;

fn t(second: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 5, 28, 12, 0, second).unwrap()
}

fn none() -> BTreeSet<String> {
    BTreeSet::new()
}

struct Backend {
    name: &'static str,
    store: Box<dyn ClaimStore>,
    _dir: Option<tempfile::TempDir>,
    _pg: Option<Postgres>,
}

fn backends() -> Vec<Backend> {
    let dir = tempfile::tempdir().unwrap();
    let sqlite = SqliteClaimStore::open(dir.path().join("claims.db")).unwrap();
    let mut all = vec![
        Backend {
            name: "memory",
            store: Box::new(InMemoryClaimStore::new()),
            _dir: None,
            _pg: None,
        },
        Backend {
            name: "sqlite",
            store: Box::new(sqlite),
            _dir: Some(dir),
            _pg: None,
        },
    ];
    if let Some(pg) = Postgres::acquire() {
        let schema = pg.fresh_schema("fw_claims");
        let store = PostgresClaimStore::connect(&pg.dsn(), &schema).unwrap();
        all.push(Backend {
            name: "postgres",
            store: Box::new(store),
            _dir: None,
            _pg: Some(pg),
        });
    }
    all
}

fn each(case: impl Fn(&dyn ClaimStore)) {
    for backend in backends() {
        let name = backend.name;
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            case(backend.store.as_ref())
        }));
        if let Err(payload) = result {
            let message = payload
                .downcast_ref::<String>()
                .cloned()
                .or_else(|| payload.downcast_ref::<&str>().map(|s| (*s).to_owned()))
                .unwrap_or_else(|| "non-string panic".to_owned());
            panic!("[{name}] {message}");
        }
    }
}

fn types(store: &dyn ClaimStore, task_id: &str) -> Vec<String> {
    store
        .list_task_events(task_id)
        .unwrap()
        .into_iter()
        .map(|e| e.event_type)
        .collect()
}

#[test]
fn acquire_claim_on_free_task_succeeds() {
    each(|store| {
        let claim = store
            .acquire_claim("task-a", "worker-1", t(0), 30.0, &none())
            .unwrap()
            .expect("free task is claimable");
        assert_eq!(claim.task_id, "task-a");
        assert_eq!(claim.worker_id, "worker-1");
        assert_eq!(claim.claimed_at, t(0));
        assert_eq!(claim.lease_expires_at, t(30));
        assert_eq!(claim.version, 1);
        assert_eq!(store.load_claim("task-a").unwrap(), Some(claim));
    });
}

#[test]
fn acquire_claim_held_by_live_other_worker_returns_none() {
    each(|store| {
        let first = store
            .acquire_claim("task-a", "worker-1", t(0), 30.0, &none())
            .unwrap();
        assert!(first.is_some());
        let refused = store
            .acquire_claim("task-a", "worker-2", t(10), 30.0, &none())
            .unwrap();
        assert!(refused.is_none());
        let at_expiry = store
            .acquire_claim("task-a", "worker-2", t(30), 30.0, &none())
            .unwrap();
        assert!(at_expiry.is_some());
        assert_eq!(
            store.load_claim("task-a").unwrap().unwrap().worker_id,
            "worker-2"
        );
    });
}

#[test]
fn acquire_claim_reacquires_own_live_claim_with_version_bump() {
    each(|store| {
        let first = store
            .acquire_claim("task-a", "worker-1", t(0), 30.0, &none())
            .unwrap()
            .unwrap();
        let again = store
            .acquire_claim("task-a", "worker-1", t(10), 30.0, &none())
            .unwrap()
            .expect("same worker re-acquires idempotently");
        assert_eq!(again.version, first.version + 1);
        assert_eq!(again.lease_expires_at, t(40));
        assert_eq!(types(store, "task-a"), vec![EVENT_ACQUIRED, EVENT_ACQUIRED]);
    });
}

#[test]
fn acquire_claim_steals_expired_lease_and_records_stolen() {
    each(|store| {
        let a = store
            .acquire_claim("task-a", "worker-1", t(0), 30.0, &none())
            .unwrap()
            .unwrap();
        let b = store
            .acquire_claim("task-a", "worker-2", t(31), 30.0, &none())
            .unwrap()
            .expect("lapsed lease is stolen");
        assert_eq!(b.worker_id, "worker-2");
        assert_eq!(b.version, a.version + 1);
        assert_eq!(b.claimed_at, t(31));
        let timeline = store.list_task_events("task-a").unwrap();
        assert_eq!(types(store, "task-a"), vec![EVENT_ACQUIRED, EVENT_STOLEN]);
        assert_eq!(timeline[1].worker_id, "worker-2");
        assert_eq!(timeline[1].version, b.version);
        assert_eq!(timeline[1].lease_expires_at, b.lease_expires_at);
        assert_eq!(timeline[1].occurred_at, t(31));
    });
}

#[test]
fn renew_extends_lease_bumps_version_and_records_renewed() {
    each(|store| {
        let claim = store
            .acquire_claim("task-a", "worker-1", t(0), 30.0, &none())
            .unwrap()
            .unwrap();
        let renewed = store.renew_claim(&claim, t(20), 30.0).unwrap();
        assert_eq!(renewed.version, 2);
        assert_eq!(renewed.lease_expires_at, t(50));
        assert_eq!(renewed.claimed_at, t(0));
        assert_eq!(store.load_claim("task-a").unwrap(), Some(renewed.clone()));
        let timeline = store.list_task_events("task-a").unwrap();
        assert_eq!(types(store, "task-a"), vec![EVENT_ACQUIRED, EVENT_RENEWED]);
        assert_eq!(timeline[1].version, 2);
        assert_eq!(timeline[1].lease_expires_at, t(50));
        assert_eq!(timeline[1].occurred_at, t(20));
        let stale = store.renew_claim(&claim, t(25), 30.0);
        assert!(matches!(stale, Err(ClaimStoreError::ClaimLost(_))));
    });
}

#[test]
fn renew_after_steal_fails_with_claim_lost_and_records_no_event() {
    each(|store| {
        let a = store
            .acquire_claim("task-a", "worker-1", t(0), 30.0, &none())
            .unwrap()
            .unwrap();
        store
            .acquire_claim("task-a", "worker-2", t(31), 30.0, &none())
            .unwrap()
            .unwrap();
        let err = store.renew_claim(&a, t(32), 30.0).err().unwrap();
        match err {
            ClaimStoreError::ClaimLost(lost) => assert_eq!(lost.task_id, "task-a"),
            other => panic!("expected ClaimLost, got {other:?}"),
        }
        assert_eq!(types(store, "task-a"), vec![EVENT_ACQUIRED, EVENT_STOLEN]);
        assert_eq!(
            store.load_claim("task-a").unwrap().unwrap().worker_id,
            "worker-2"
        );
    });
}

#[test]
fn release_frees_the_task_and_records_released() {
    each(|store| {
        let claim = store
            .acquire_claim("task-a", "worker-1", t(0), 30.0, &none())
            .unwrap()
            .unwrap();
        store.release_claim(&claim, Some(t(5))).unwrap();
        assert_eq!(store.load_claim("task-a").unwrap(), None);
        let other = store
            .acquire_claim("task-a", "worker-2", t(6), 30.0, &none())
            .unwrap();
        assert!(other.is_some());
        let timeline = store.list_task_events("task-a").unwrap();
        assert_eq!(
            types(store, "task-a"),
            vec![EVENT_ACQUIRED, EVENT_RELEASED, EVENT_ACQUIRED]
        );
        assert_eq!(timeline[1].occurred_at, t(5));
        assert_eq!(timeline[1].version, claim.version);
        assert_eq!(timeline[1].lease_expires_at, claim.lease_expires_at);
    });
}

#[test]
fn release_without_clock_stamps_the_lease_expiry() {
    each(|store| {
        let claim = store
            .acquire_claim("task-a", "worker-1", t(0), 30.0, &none())
            .unwrap()
            .unwrap();
        store.release_claim(&claim, None).unwrap();
        let timeline = store.list_task_events("task-a").unwrap();
        assert_eq!(timeline[1].occurred_at, t(30));
    });
}

#[test]
fn release_with_stale_token_is_a_noop_with_no_event() {
    each(|store| {
        let a = store
            .acquire_claim("task-a", "worker-1", t(0), 30.0, &none())
            .unwrap()
            .unwrap();
        let b = store
            .acquire_claim("task-a", "worker-2", t(31), 30.0, &none())
            .unwrap()
            .unwrap();
        store.release_claim(&a, Some(t(32))).unwrap();
        assert_eq!(store.load_claim("task-a").unwrap(), Some(b.clone()));
        assert_eq!(types(store, "task-a"), vec![EVENT_ACQUIRED, EVENT_STOLEN]);
        store.release_claim(&b, Some(t(33))).unwrap();
        store.release_claim(&b, Some(t(34))).unwrap();
        assert_eq!(
            types(store, "task-a"),
            vec![EVENT_ACQUIRED, EVENT_STOLEN, EVENT_RELEASED]
        );
    });
}

#[test]
fn claims_are_independent_per_task() {
    each(|store| {
        store
            .acquire_claim("task-a", "worker-1", t(0), 30.0, &none())
            .unwrap()
            .unwrap();
        let b = store
            .acquire_claim("task-b", "worker-2", t(0), 30.0, &none())
            .unwrap();
        assert!(b.is_some());
        assert_eq!(
            store.load_claim("task-a").unwrap().unwrap().worker_id,
            "worker-1"
        );
        assert_eq!(
            store.load_claim("task-b").unwrap().unwrap().worker_id,
            "worker-2"
        );
    });
}

#[test]
fn load_missing_claim_returns_none_and_empty_store_lists_nothing() {
    each(|store| {
        assert_eq!(store.load_claim("nope").unwrap(), None);
        assert!(store.list_claims().unwrap().is_empty());
        assert!(store.list_events().unwrap().is_empty());
        assert!(store.list_task_events("nope").unwrap().is_empty());
    });
}

#[test]
fn list_claims_enumerates_held_rows_and_drops_released() {
    each(|store| {
        let a = store
            .acquire_claim("task-a", "worker-1", t(0), 30.0, &none())
            .unwrap()
            .unwrap();
        let b = store
            .acquire_claim("task-b", "worker-2", t(0), 30.0, &none())
            .unwrap()
            .unwrap();
        let listed = store.list_claims().unwrap();
        assert_eq!(listed, vec![a.clone(), b.clone()]);
        store.release_claim(&a, Some(t(1))).unwrap();
        assert_eq!(store.list_claims().unwrap(), vec![b.clone()]);
        let listed_late = store.list_claims().unwrap();
        assert_eq!(listed_late, vec![b]);
    });
}

#[test]
fn conflict_key_overlap_with_a_different_live_claim_is_refused_without_event() {
    each(|store| {
        let held = store
            .acquire_claim(
                "task-a",
                "worker-1",
                t(0),
                30.0,
                &conflict_keys(["resource-x"]),
            )
            .unwrap();
        assert!(held.is_some());
        let refused = store
            .acquire_claim(
                "task-b",
                "worker-2",
                t(5),
                30.0,
                &conflict_keys(["resource-x", "resource-y"]),
            )
            .unwrap();
        assert!(refused.is_none());
        assert!(store.list_task_events("task-b").unwrap().is_empty());
        assert_eq!(store.load_claim("task-b").unwrap(), None);
        let disjoint = store
            .acquire_claim(
                "task-c",
                "worker-2",
                t(5),
                30.0,
                &conflict_keys(["resource-z"]),
            )
            .unwrap();
        assert!(disjoint.is_some());
        let empty = store
            .acquire_claim("task-d", "worker-3", t(5), 30.0, &none())
            .unwrap();
        assert!(empty.is_some());
    });
}

#[test]
fn conflict_refusal_clears_on_release() {
    each(|store| {
        let held = store
            .acquire_claim(
                "task-a",
                "worker-1",
                t(0),
                30.0,
                &conflict_keys(["resource-x"]),
            )
            .unwrap()
            .unwrap();
        assert!(
            store
                .acquire_claim(
                    "task-b",
                    "worker-2",
                    t(5),
                    30.0,
                    &conflict_keys(["resource-x"])
                )
                .unwrap()
                .is_none()
        );
        store.release_claim(&held, Some(t(6))).unwrap();
        let after = store
            .acquire_claim(
                "task-b",
                "worker-2",
                t(7),
                30.0,
                &conflict_keys(["resource-x"]),
            )
            .unwrap();
        assert!(after.is_some());
        assert_eq!(types(store, "task-b"), vec![EVENT_ACQUIRED]);
    });
}

#[test]
fn conflict_refusal_clears_once_the_other_lease_lapses() {
    each(|store| {
        store
            .acquire_claim(
                "task-a",
                "worker-1",
                t(0),
                30.0,
                &conflict_keys(["resource-x"]),
            )
            .unwrap()
            .unwrap();
        assert!(
            store
                .acquire_claim(
                    "task-b",
                    "worker-2",
                    t(29),
                    30.0,
                    &conflict_keys(["resource-x"])
                )
                .unwrap()
                .is_none()
        );
        let after = store
            .acquire_claim(
                "task-b",
                "worker-2",
                t(30),
                30.0,
                &conflict_keys(["resource-x"]),
            )
            .unwrap();
        assert!(after.is_some());
        assert!(store.load_claim("task-a").unwrap().is_some());
    });
}

#[test]
fn conflict_check_excludes_the_tasks_own_row() {
    each(|store| {
        let own = store
            .acquire_claim(
                "task-a",
                "worker-1",
                t(0),
                30.0,
                &conflict_keys(["resource-x"]),
            )
            .unwrap()
            .unwrap();
        let again = store
            .acquire_claim(
                "task-a",
                "worker-1",
                t(1),
                30.0,
                &conflict_keys(["resource-x"]),
            )
            .unwrap();
        assert!(again.is_some(), "own live row must not self-conflict");
        assert_eq!(again.unwrap().version, own.version + 1);
        let stolen = store
            .acquire_claim(
                "task-a",
                "worker-2",
                t(40),
                30.0,
                &conflict_keys(["resource-x"]),
            )
            .unwrap();
        assert!(stolen.is_some());
    });
}

#[test]
fn sweep_reaps_only_lapsed_claims_and_records_one_expired_each() {
    each(|store| {
        let a = store
            .acquire_claim("task-a", "worker-dead", t(0), 30.0, &none())
            .unwrap()
            .unwrap();
        let b = store
            .acquire_claim("task-b", "worker-dead", t(5), 30.0, &none())
            .unwrap()
            .unwrap();
        let live = store
            .acquire_claim("task-c", "worker-live", t(20), 30.0, &none())
            .unwrap()
            .unwrap();
        assert!(store.sweep_expired_claims(t(29)).unwrap().is_empty());
        assert_eq!(store.list_claims().unwrap().len(), 3);
        let reaped = store.sweep_expired_claims(t(35)).unwrap();
        assert_eq!(reaped, vec!["task-a", "task-b"]);
        assert_eq!(store.list_claims().unwrap(), vec![live.clone()]);
        for (claim, task) in [(&a, "task-a"), (&b, "task-b")] {
            let timeline = store.list_task_events(task).unwrap();
            assert_eq!(types(store, task), vec![EVENT_ACQUIRED, EVENT_EXPIRED]);
            let expired = &timeline[1];
            assert_eq!(expired.worker_id, "worker-dead");
            assert_eq!(expired.version, claim.version);
            assert_eq!(expired.lease_expires_at, claim.lease_expires_at);
            assert_eq!(expired.occurred_at, t(35));
        }
        assert_eq!(types(store, "task-c"), vec![EVENT_ACQUIRED]);
        assert!(
            store
                .acquire_claim("task-a", "worker-new", t(36), 30.0, &none())
                .unwrap()
                .is_some()
        );
        assert!(
            store
                .acquire_claim("task-c", "worker-new", t(36), 30.0, &none())
                .unwrap()
                .is_none()
        );
        assert!(store.sweep_expired_claims(t(35)).unwrap().is_empty());
        let _ = live;
    });
}

#[test]
fn sweep_frees_conflict_keys_held_by_lapsed_claims() {
    each(|store| {
        store
            .acquire_claim("task-a", "worker-1", t(0), 30.0, &conflict_keys(["k"]))
            .unwrap()
            .unwrap();
        assert_eq!(store.sweep_expired_claims(t(30)).unwrap(), vec!["task-a"]);
        let after = store
            .acquire_claim("task-b", "worker-2", t(30), 30.0, &conflict_keys(["k"]))
            .unwrap();
        assert!(after.is_some());
    });
}

#[test]
fn ledger_is_append_only_in_id_order_with_one_row_per_committed_transition() {
    each(|store| {
        let a = store
            .acquire_claim("task-a", "worker-1", t(0), 30.0, &none())
            .unwrap()
            .unwrap();
        let b = store
            .acquire_claim("task-b", "worker-2", t(1), 30.0, &none())
            .unwrap()
            .unwrap();
        let a = store.renew_claim(&a, t(2), 30.0).unwrap();
        assert!(
            store
                .acquire_claim("task-a", "worker-3", t(3), 30.0, &none())
                .unwrap()
                .is_none()
        );
        assert!(store.renew_claim(&b.clone(), t(3), 30.0).is_ok());
        let stale_b = b;
        assert!(store.renew_claim(&stale_b, t(4), 30.0).is_err());
        store.release_claim(&stale_b, Some(t(4))).unwrap();
        assert!(store.sweep_expired_claims(t(4)).unwrap().is_empty());
        store.release_claim(&a, Some(t(5))).unwrap();
        let events = store.list_events().unwrap();
        let ids: Vec<i64> = events.iter().map(|e| e.id).collect();
        assert_eq!(ids, vec![1, 2, 3, 4, 5]);
        let shape: Vec<(&str, &str)> = events
            .iter()
            .map(|e| (e.task_id.as_str(), e.event_type.as_str()))
            .collect();
        assert_eq!(
            shape,
            vec![
                ("task-a", EVENT_ACQUIRED),
                ("task-b", EVENT_ACQUIRED),
                ("task-a", EVENT_RENEWED),
                ("task-b", EVENT_RENEWED),
                ("task-a", EVENT_RELEASED),
            ]
        );
        let a_ids: Vec<i64> = store
            .list_task_events("task-a")
            .unwrap()
            .iter()
            .map(|e| e.id)
            .collect();
        assert_eq!(a_ids, vec![1, 3, 5]);
        let b_ids: Vec<i64> = store
            .list_task_events("task-b")
            .unwrap()
            .iter()
            .map(|e| e.id)
            .collect();
        assert_eq!(b_ids, vec![2, 4]);
    });
}

#[test]
fn stop_events_append_to_global_and_subject_streams_without_dedupe() {
    each(|store| {
        store
            .record_stop_event(
                STOP_DANGLING_PREREQUISITE,
                "task-a",
                "needs task-z",
                t(0),
                "",
            )
            .unwrap();
        store
            .record_stop_event(STOP_NO_OP_CYCLE, "/repo", "no candidates", t(1), "")
            .unwrap();
        store
            .record_stop_event(
                STOP_DANGLING_PREREQUISITE,
                "task-a",
                "needs task-z",
                t(2),
                "",
            )
            .unwrap();
        let all = store.list_stop_events().unwrap();
        assert_eq!(all.iter().map(|e| e.id).collect::<Vec<_>>(), vec![1, 2, 3]);
        assert_eq!(all[1].kind, STOP_NO_OP_CYCLE);
        assert_eq!(all[1].subject, "/repo");
        assert_eq!(all[1].run_id, "");
        assert_eq!(all[1].attribution, "");
        let for_a = store.list_subject_stop_events("task-a").unwrap();
        assert_eq!(for_a.len(), 2, "recurrence is the signal: no dedupe");
        assert_eq!(for_a[0].occurred_at, t(0));
        assert_eq!(for_a[1].occurred_at, t(2));
        assert!(store.list_subject_stop_events("task-q").unwrap().is_empty());
    });
}

#[test]
fn stop_event_attribution_is_persisted_as_its_own_field() {
    each(|store| {
        store
            .record_stop_event("stop-resolved", "task-a", "landed per probe", t(0), "probe")
            .unwrap();
        let row = &store.list_subject_stop_events("task-a").unwrap()[0];
        assert_eq!(row.attribution, "probe");
        assert_eq!(row.kind, "stop-resolved");
    });
}

#[test]
fn record_prepare_skip_releases_the_claim_and_records_the_stop_together() {
    each(|store| {
        let claim = store
            .acquire_claim("task-a", "worker-1", t(0), 30.0, &none())
            .unwrap()
            .unwrap();
        store
            .record_prepare_skip(&claim, "docker daemon unreachable", t(3))
            .unwrap();
        assert_eq!(store.load_claim("task-a").unwrap(), None);
        assert_eq!(types(store, "task-a"), vec![EVENT_ACQUIRED, EVENT_RELEASED]);
        let stops = store.list_subject_stop_events("task-a").unwrap();
        assert_eq!(stops.len(), 1);
        assert_eq!(stops[0].kind, STOP_PREPARE_SKIP);
        assert_eq!(stops[0].detail, "docker daemon unreachable");
        assert_eq!(stops[0].occurred_at, t(3));
        store.record_prepare_skip(&claim, "again", t(4)).unwrap();
        assert_eq!(types(store, "task-a"), vec![EVENT_ACQUIRED, EVENT_RELEASED]);
        assert_eq!(store.list_subject_stop_events("task-a").unwrap().len(), 2);
    });
}

fn assert_nul_preserved_or_replaced(stored: &str, written: &str) {
    assert!(
        stored == written || stored == written.replace('\0', "\u{fffd}"),
        "{stored:?} is neither {written:?} nor its NUL-replaced form"
    );
}

#[test]
fn nul_bytes_in_free_form_stop_and_sync_text_never_refuse_the_write() {
    each(|store| {
        let claim = store
            .acquire_claim("task-a", "worker-1", t(0), 30.0, &none())
            .unwrap()
            .unwrap();
        let skip = "PrepareError: sandbox setup failed (exit 1): bin\0ary";
        store.record_prepare_skip(&claim, skip, t(1)).unwrap();
        assert_eq!(
            store.load_claim("task-a").unwrap(),
            None,
            "the release commits with the stop row"
        );
        assert_eq!(types(store, "task-a"), vec![EVENT_ACQUIRED, EVENT_RELEASED]);
        store
            .record_stop_event(STOP_NO_OP_CYCLE, "/repo", "\0", t(2), "")
            .unwrap();
        store
            .record_human_review(
                REASON_PREREQUISITE_MISSING,
                "task-b",
                t(3),
                "run-1",
                "tail: x\0y",
            )
            .unwrap();
        let stops = store.list_stop_events().unwrap();
        assert_eq!(stops.len(), 3);
        assert_eq!(stops[0].kind, STOP_PREPARE_SKIP);
        assert_nul_preserved_or_replaced(&stops[0].detail, skip);
        assert_nul_preserved_or_replaced(&stops[1].detail, "\0");
        let queue = store.list_human_review_queue().unwrap();
        assert_eq!(queue.len(), 1);
        assert_nul_preserved_or_replaced(&queue[0].detail, "tail: x\0y");

        let sync = store
            .record_source_sync_start("github", "owner/repo", t(4))
            .unwrap();
        store
            .record_source_sync_finish(sync, "error", 0, Some("gh: \0"), t(5))
            .unwrap();
        let row = store.load_source_sync(sync).unwrap().unwrap();
        assert_eq!(row.status, "error");
        assert_nul_preserved_or_replaced(row.error.as_deref().unwrap(), "gh: \0");
    });
}

#[test]
fn human_review_queue_projects_only_review_reasons() {
    each(|store| {
        store
            .record_stop_event(STOP_DANGLING_PREREQUISITE, "task-a", "pre-run", t(0), "")
            .unwrap();
        store
            .record_human_review(
                REASON_PREREQUISITE_MISSING,
                "task-a",
                t(1),
                "",
                "task-z gone",
            )
            .unwrap();
        store
            .record_human_review(REASON_AWAITING_APPROVAL, "task-b", t(2), "run-7", "")
            .unwrap();
        store
            .record_human_review("uncommitted-work", "task-c", t(3), "run-8", "dirty tree")
            .unwrap();
        let queue = store.list_human_review_queue().unwrap();
        assert_eq!(queue.len(), 3, "the pre-run stop is not a queue entry");
        assert_eq!(queue[0].task_id, "task-a");
        assert_eq!(queue[0].reason, REASON_PREREQUISITE_MISSING);
        assert_eq!(queue[0].run_id, "");
        assert_eq!(queue[0].detail, "task-z gone");
        assert_eq!(queue[1].run_id, "run-7");
        assert_eq!(queue[2].reason, "uncommitted-work");
        assert_eq!(queue[2].occurred_at, t(3));
        assert_eq!(
            queue.iter().map(|e| e.id).collect::<Vec<_>>(),
            vec![2, 3, 4]
        );
        assert_eq!(store.list_stop_events().unwrap().len(), 4);
    });
}

#[test]
fn human_review_with_free_text_reason_is_refused_and_writes_nothing() {
    each(|store| {
        let err = store
            .record_human_review("the build was flaky", "task-a", t(0), "", "")
            .err()
            .unwrap();
        assert!(
            matches!(err, ClaimStoreError::UnknownReviewReason { .. }),
            "{err}"
        );
        assert!(err.to_string().contains("the build was flaky"));
        assert!(store.list_stop_events().unwrap().is_empty());
        assert!(store.list_human_review_queue().unwrap().is_empty());
    });
}

#[test]
fn session_pause_records_clamped_horizon_and_lifts_on_its_own() {
    each(|store| {
        assert_eq!(store.session_pause_until(t(0), "").unwrap(), None);
        assert_eq!(
            store
                .record_session_pause(t(20), t(0), 60.0, "run-1", "")
                .unwrap(),
            Some(t(20))
        );
        assert_eq!(
            store
                .record_session_pause(t(50), t(0), 30.0, "run-2", "")
                .unwrap(),
            Some(t(30))
        );
        assert_eq!(
            store
                .record_session_pause(t(0), t(5), 30.0, "", "")
                .unwrap(),
            None
        );
        assert_eq!(
            store
                .record_session_pause(t(50), t(5), 0.0, "", "")
                .unwrap(),
            None
        );
        let rows = store.list_session_pauses().unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].id, 1);
        assert_eq!(rows[0].run_id, "run-1");
        assert_eq!(rows[0].reset_at, t(20));
        assert_eq!(rows[0].pause_until, t(20));
        assert_eq!(rows[0].recorded_at, t(0));
        assert_eq!(rows[1].pause_until, t(30));
        assert_eq!(store.session_pause_until(t(10), "").unwrap(), Some(t(30)));
        assert_eq!(store.session_pause_until(t(25), "").unwrap(), Some(t(30)));
        assert_eq!(store.session_pause_until(t(30), "").unwrap(), None);
    });
}

#[test]
fn session_pause_recorded_twice_does_not_accumulate() {
    each(|store| {
        store
            .record_session_pause(t(50), t(0), 30.0, "r", "")
            .unwrap();
        store
            .record_session_pause(t(50), t(0), 30.0, "r", "")
            .unwrap();
        assert_eq!(store.list_session_pauses().unwrap().len(), 2);
        assert_eq!(store.session_pause_until(t(1), "").unwrap(), Some(t(30)));
    });
}

#[test]
fn pause_account_records_carry_their_account_and_match_only_it() {
    each(|store| {
        store
            .record_session_pause(t(50), t(0), 30.0, "run-a", "alice")
            .unwrap();
        store
            .record_session_pause(t(50), t(0), 20.0, "run-d", DEFAULT_PAUSE_ACCOUNT)
            .unwrap();
        let rows = store.list_session_pauses().unwrap();
        assert_eq!(rows[0].account.as_deref(), Some("alice"));
        assert_eq!(rows[1].account.as_deref(), Some(""));
        assert!(rows.iter().all(|r| r.cleared.is_none()));
        assert_eq!(
            store.session_pause_until(t(1), "alice").unwrap(),
            Some(t(30))
        );
        assert_eq!(store.session_pause_until(t(1), "").unwrap(), Some(t(20)));
        assert_eq!(store.session_pause_until(t(1), "bob").unwrap(), None);
        assert!(rows[0].applies_to("alice") && !rows[0].applies_to("bob"));
        assert!(!rows[1].applies_to("alice"));
    });
}

#[test]
fn pause_account_two_active_pauses_on_one_account_return_the_later_horizon() {
    each(|store| {
        store
            .record_session_pause(t(50), t(0), 20.0, "r1", "alice")
            .unwrap();
        store
            .record_session_pause(t(50), t(0), 40.0, "r2", "alice")
            .unwrap();
        store
            .record_session_pause(t(10), t(0), 30.0, "r3", "alice")
            .unwrap();
        assert_eq!(
            store.session_pause_until(t(1), "alice").unwrap(),
            Some(t(40))
        );
        assert_eq!(
            store.session_pause_until(t(39), "alice").unwrap(),
            Some(t(40))
        );
        assert_eq!(store.session_pause_until(t(40), "alice").unwrap(), None);
    });
}

#[test]
fn pause_account_clear_appends_an_attributed_record_and_deactivates_only_that_pause() {
    each(|store| {
        store
            .record_session_pause(t(50), t(0), 30.0, "run-a", "alice")
            .unwrap();
        store
            .record_session_pause(t(50), t(0), 20.0, "run-b", "bob")
            .unwrap();
        let before = store.list_session_pauses().unwrap();
        let reason = "token rotated  -- verbatim, with \"quotes\"";
        assert!(
            store
                .clear_session_pause(before[0].id, t(5), PAUSE_CLEAR_VIA_CLI, reason)
                .unwrap()
        );
        let after = store.list_session_pauses().unwrap();
        assert_eq!(after.len(), 2);
        assert_eq!(
            after[0].cleared,
            Some(SessionPauseClear {
                at: t(5),
                via: PAUSE_CLEAR_VIA_CLI.to_owned(),
                reason: reason.to_owned(),
            })
        );
        assert!(!after[0].is_active(t(6)));
        assert!(after[1].is_active(t(6)));
        assert_eq!(after[1], before[1]);
        assert_eq!(store.session_pause_until(t(6), "alice").unwrap(), None);
        assert_eq!(store.session_pause_until(t(6), "bob").unwrap(), Some(t(20)));
        assert!(
            store
                .clear_session_pause(before[1].id, t(6), PAUSE_CLEAR_VIA_HUB, "r")
                .unwrap()
        );
        assert_eq!(
            store.list_session_pauses().unwrap()[1]
                .cleared
                .as_ref()
                .unwrap()
                .via,
            "hub"
        );
    });
}

#[test]
fn pause_account_clear_does_not_alter_the_pause_row() {
    each(|store| {
        store
            .record_session_pause(t(50), t(0), 30.0, "run-a", "alice")
            .unwrap();
        let before = store.list_session_pauses().unwrap().remove(0);
        store
            .clear_session_pause(before.id, t(5), PAUSE_CLEAR_VIA_CLI, "why")
            .unwrap();
        let after = store.list_session_pauses().unwrap().remove(0);
        assert!(after.cleared.is_some());
        assert_eq!(
            (
                after.id,
                &after.account,
                &after.run_id,
                after.reset_at,
                after.pause_until,
                after.recorded_at
            ),
            (
                before.id,
                &before.account,
                &before.run_id,
                before.reset_at,
                before.pause_until,
                before.recorded_at
            ),
        );
    });
}

#[test]
fn pause_account_clear_of_a_cleared_expired_or_missing_pause_records_nothing() {
    each(|store| {
        store
            .record_session_pause(t(50), t(0), 30.0, "run-a", "alice")
            .unwrap();
        store
            .record_session_pause(t(10), t(0), 30.0, "run-e", "alice")
            .unwrap();
        let rows = store.list_session_pauses().unwrap();
        let (live, short) = (rows[0].id, rows[1].id);
        assert!(
            !store
                .clear_session_pause(short, t(10), PAUSE_CLEAR_VIA_CLI, "late")
                .unwrap()
        );
        assert!(
            !store
                .clear_session_pause(9999, t(1), PAUSE_CLEAR_VIA_CLI, "ghost")
                .unwrap()
        );
        assert!(
            store
                .clear_session_pause(live, t(1), PAUSE_CLEAR_VIA_CLI, "first")
                .unwrap()
        );
        let once = store.list_session_pauses().unwrap();
        assert!(
            !store
                .clear_session_pause(live, t(2), PAUSE_CLEAR_VIA_HUB, "second")
                .unwrap()
        );
        assert_eq!(store.list_session_pauses().unwrap(), once);
        assert_eq!(once[0].cleared.as_ref().unwrap().reason, "first");
        assert!(once[1].cleared.is_none());
    });
}

#[test]
fn pause_account_clear_with_an_empty_reason_or_unknown_via_is_rejected() {
    each(|store| {
        store
            .record_session_pause(t(50), t(0), 30.0, "run-a", "alice")
            .unwrap();
        let id = store.list_session_pauses().unwrap()[0].id;
        for reason in ["", "   \t"] {
            let err = store
                .clear_session_pause(id, t(1), PAUSE_CLEAR_VIA_CLI, reason)
                .unwrap_err();
            assert!(
                matches!(err, ClaimStoreError::EmptyPauseClearReason),
                "{err}"
            );
        }
        let err = store
            .clear_session_pause(id, t(1), "shell", "why")
            .unwrap_err();
        assert!(
            matches!(err, ClaimStoreError::UnknownPauseClearVia { .. }),
            "{err}"
        );
        assert!(store.list_session_pauses().unwrap()[0].cleared.is_none());
        assert_eq!(
            store.session_pause_until(t(1), "alice").unwrap(),
            Some(t(30))
        );
    });
}

#[test]
fn pause_account_repause_after_clear_holds() {
    each(|store| {
        store
            .record_session_pause(t(50), t(0), 30.0, "run-1", "alice")
            .unwrap();
        let id = store.list_session_pauses().unwrap()[0].id;
        store
            .clear_session_pause(id, t(5), PAUSE_CLEAR_VIA_CLI, "cleared")
            .unwrap();
        assert_eq!(store.session_pause_until(t(6), "alice").unwrap(), None);
        assert_eq!(
            store
                .record_session_pause(t(50), t(7), 20.0, "run-2", "alice")
                .unwrap(),
            Some(t(27))
        );
        assert_eq!(
            store.session_pause_until(t(8), "alice").unwrap(),
            Some(t(27))
        );
        let rows = store.list_session_pauses().unwrap();
        assert_eq!(rows.len(), 2);
        assert!(rows[0].cleared.is_some() && rows[1].cleared.is_none());
    });
}

fn item_a() -> GraphSnapshotItem {
    GraphSnapshotItem {
        task_id: "task-a".to_owned(),
        source_kind: Some("directory".to_owned()),
        source_ref: Some("/tasks/a.json".to_owned()),
        source_url: Some("/tasks/a.json".to_owned()),
        source_version: Some("hash-a".to_owned()),
        priority: 5,
        required_capabilities: conflict_keys(["gpu", "linux"]),
        conflict_keys: conflict_keys(["resource-x"]),
        state: "pending".to_owned(),
        ready: true,
        claim_holder: Some("worker-1".to_owned()),
        resolved_prerequisites: BTreeSet::new(),
    }
}

fn item_b() -> GraphSnapshotItem {
    GraphSnapshotItem {
        task_id: "task-b".to_owned(),
        source_kind: Some("github_issue".to_owned()),
        source_ref: Some("owner/repo#7".to_owned()),
        source_url: Some("https://example/7".to_owned()),
        source_version: Some("hash-b".to_owned()),
        priority: 0,
        required_capabilities: BTreeSet::new(),
        conflict_keys: BTreeSet::new(),
        state: "blocked".to_owned(),
        ready: false,
        claim_holder: None,
        resolved_prerequisites: conflict_keys(["task-z", "task-a"]),
    }
}

#[test]
fn snapshot_round_trips_full_per_item_state_in_task_id_order() {
    each(|store| {
        let record = store
            .record_graph_snapshot(&[item_b(), item_a()], t(0))
            .unwrap();
        assert_eq!(record.id, 1);
        assert_eq!(record.item_count, 2);
        assert_eq!(record.captured_at, t(0));
        assert_eq!(record.last_event_id, 0);
        let items = store.list_graph_snapshot_items(record.id).unwrap();
        assert_eq!(items, vec![item_a(), item_b()]);
        assert!(items[0].ready);
        assert!(!items[1].ready);
        assert_eq!(items[1].claim_holder, None);
        assert_eq!(items[1].state, "blocked");
    });
}

#[test]
fn snapshot_item_count_equals_rows_and_input_size_including_empty() {
    each(|store| {
        for (n, size) in [0usize, 1, 3].into_iter().enumerate() {
            let items: Vec<GraphSnapshotItem> = (0..size)
                .map(|i| GraphSnapshotItem::new(format!("t{n}-{i}"), "pending", false))
                .collect();
            let record = store.record_graph_snapshot(&items, t(n as u32)).unwrap();
            assert_eq!(record.item_count, size as i64);
            assert_eq!(
                store.list_graph_snapshot_items(record.id).unwrap().len(),
                size
            );
        }
        assert_eq!(store.list_graph_snapshots().unwrap().len(), 3);
        assert!(store.list_graph_snapshot_items(99).unwrap().is_empty());
    });
}

#[test]
fn snapshot_cursor_tracks_the_event_high_water_mark() {
    each(|store| {
        let first = store.record_graph_snapshot(&[], t(0)).unwrap();
        assert_eq!(first.last_event_id, 0);
        let claim = store
            .acquire_claim("task-a", "worker-1", t(1), 30.0, &none())
            .unwrap()
            .unwrap();
        let claim = store.renew_claim(&claim, t(5), 30.0).unwrap();
        let latest = store.list_events().unwrap().last().unwrap().id;
        let second = store.record_graph_snapshot(&[], t(6)).unwrap();
        assert_eq!(second.last_event_id, latest);
        assert!(second.last_event_id > first.last_event_id);
        store.release_claim(&claim, Some(t(7))).unwrap();
        let third = store.record_graph_snapshot(&[], t(8)).unwrap();
        assert_eq!(
            third.last_event_id,
            store.list_events().unwrap().last().unwrap().id
        );
        assert!(third.last_event_id > second.last_event_id);
        assert_eq!(store.latest_graph_snapshot().unwrap(), Some(third));
    });
}

#[test]
fn snapshot_stream_is_append_only_and_latest_is_the_last() {
    each(|store| {
        assert_eq!(store.latest_graph_snapshot().unwrap(), None);
        let one = store.record_graph_snapshot(&[item_a()], t(0)).unwrap();
        let two = store.record_graph_snapshot(&[item_b()], t(1)).unwrap();
        assert_eq!(one.id, 1);
        assert_eq!(two.id, 2);
        assert_eq!(
            store.list_graph_snapshots().unwrap(),
            vec![one.clone(), two.clone()]
        );
        assert_eq!(store.latest_graph_snapshot().unwrap(), Some(two));
        assert_eq!(
            store.list_graph_snapshot_items(one.id).unwrap(),
            vec![item_a()]
        );
    });
}

#[test]
fn snapshot_with_duplicate_task_is_refused_atomically() {
    each(|store| {
        let before = store.list_graph_snapshots().unwrap().len();
        let mut dup = item_a();
        dup.state = "running".to_owned();
        let err = store
            .record_graph_snapshot(&[item_a(), item_b(), dup], t(0))
            .err()
            .unwrap();
        assert!(
            matches!(err, ClaimStoreError::DuplicateSnapshotItem { .. }),
            "{err}"
        );
        assert_eq!(store.list_graph_snapshots().unwrap().len(), before);
        assert_eq!(store.latest_graph_snapshot().unwrap(), None);
        assert!(store.list_graph_snapshot_items(1).unwrap().is_empty());
        let ok = store.record_graph_snapshot(&[item_a()], t(1)).unwrap();
        assert_eq!(ok.id, 1);
    });
}

fn observation(task_id: &str, keys: &[&str]) -> WorkItemObservation {
    WorkItemObservation {
        task_id: task_id.to_owned(),
        source_kind: Some("directory".to_owned()),
        source_ref: Some(format!("/tasks/{task_id}.json")),
        source_url: None,
        source_version: Some("v1".to_owned()),
        task_content_hash: format!("hash-{task_id}"),
        priority: 2,
        required_capabilities: conflict_keys(["linux"]),
        conflict_keys: conflict_keys(keys.iter().copied()),
    }
}

#[test]
fn work_item_upsert_pins_first_seen_advances_last_seen_and_clears_disappeared() {
    each(|store| {
        assert_eq!(store.load_work_item("task-a").unwrap(), None);
        store
            .upsert_work_item(&observation("task-a", &["k2", "k1"]), t(0))
            .unwrap();
        let first = store.load_work_item("task-a").unwrap().unwrap();
        assert_eq!(first.first_seen_at, t(0));
        assert_eq!(first.last_seen_at, t(0));
        assert_eq!(first.disappeared_at, None);
        assert_eq!(first.priority, 2);
        assert_eq!(first.task_content_hash.as_deref(), Some("hash-task-a"));
        assert_eq!(first.conflict_keys_json, "[\"k1\", \"k2\"]");
        assert_eq!(first.required_capabilities_json, "[\"linux\"]");
        assert_eq!(first.metadata_json, "{}");
        assert_eq!(first.source_ref.as_deref(), Some("/tasks/task-a.json"));

        store.mark_work_items_disappeared(&[], t(5)).unwrap();
        assert_eq!(
            store
                .load_work_item("task-a")
                .unwrap()
                .unwrap()
                .disappeared_at,
            Some(t(5))
        );
        store.mark_work_items_disappeared(&[], t(6)).unwrap();
        assert_eq!(
            store
                .load_work_item("task-a")
                .unwrap()
                .unwrap()
                .disappeared_at,
            Some(t(5))
        );

        let mut changed = observation("task-a", &["k3"]);
        changed.priority = 9;
        changed.task_content_hash = "hash-2".to_owned();
        store.upsert_work_item(&changed, t(10)).unwrap();
        let again = store.load_work_item("task-a").unwrap().unwrap();
        assert_eq!(again.first_seen_at, t(0));
        assert_eq!(again.last_seen_at, t(10));
        assert_eq!(again.disappeared_at, None);
        assert_eq!(again.priority, 9);
        assert_eq!(again.task_content_hash.as_deref(), Some("hash-2"));
        assert_eq!(again.conflict_keys_json, "[\"k3\"]");
    });
}

#[test]
fn mark_disappeared_spares_observed_items() {
    each(|store| {
        store
            .upsert_work_item(&observation("task-a", &[]), t(0))
            .unwrap();
        store
            .upsert_work_item(&observation("task-b", &[]), t(0))
            .unwrap();
        store
            .mark_work_items_disappeared(&["task-b".to_owned()], t(1))
            .unwrap();
        let items = store.list_work_items().unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].task_id, "task-a");
        assert_eq!(items[0].disappeared_at, Some(t(1)));
        assert_eq!(items[1].task_id, "task-b");
        assert_eq!(items[1].disappeared_at, None);
    });
}

#[test]
fn dependencies_replace_wholesale_and_collapse_duplicates() {
    each(|store| {
        store
            .replace_work_item_dependencies(
                "task-c",
                &[
                    "task-b".to_owned(),
                    "task-a".to_owned(),
                    "task-b".to_owned(),
                ],
                t(0),
            )
            .unwrap();
        assert_eq!(
            store.load_work_item_dependencies("task-c").unwrap(),
            vec!["task-a", "task-b"]
        );
        store
            .replace_work_item_dependencies("task-d", &["task-c".to_owned()], t(0))
            .unwrap();
        store
            .replace_work_item_dependencies("task-c", &["task-z".to_owned()], t(1))
            .unwrap();
        assert_eq!(
            store.list_work_item_dependencies().unwrap(),
            vec![
                ("task-c".to_owned(), "task-z".to_owned()),
                ("task-d".to_owned(), "task-c".to_owned()),
            ]
        );
        store
            .replace_work_item_dependencies("task-c", &[], t(2))
            .unwrap();
        assert!(
            store
                .load_work_item_dependencies("task-c")
                .unwrap()
                .is_empty()
        );
        assert!(
            store
                .load_work_item_dependencies("unknown")
                .unwrap()
                .is_empty()
        );
    });
}

#[test]
fn source_syncs_open_running_and_settle_ok_or_error() {
    each(|store| {
        let ok_id = store
            .record_source_sync_start("directory", "/tasks", t(0))
            .unwrap();
        let err_id = store
            .record_source_sync_start("github", "owner/repo", t(1))
            .unwrap();
        assert_eq!((ok_id, err_id), (1, 2));
        let running = store.load_source_sync(ok_id).unwrap().unwrap();
        assert_eq!(running.status, "running");
        assert_eq!(running.finished_at, None);
        assert_eq!(running.observed_count, 0);
        assert_eq!(running.error, None);
        assert_eq!(running.metadata_json, "{}");
        store
            .record_source_sync_finish(ok_id, "ok", 4, None, t(2))
            .unwrap();
        store
            .record_source_sync_finish(err_id, "error", 0, Some("rate limited"), t(3))
            .unwrap();
        let all = store.list_source_syncs().unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].status, "ok");
        assert_eq!(all[0].observed_count, 4);
        assert_eq!(all[0].finished_at, Some(t(2)));
        assert_eq!(all[1].status, "error");
        assert_eq!(all[1].error.as_deref(), Some("rate limited"));
        assert_eq!(all[1].started_at, t(1));
        assert_eq!(store.load_source_sync(42).unwrap(), None);
    });
}

#[test]
fn a_recycled_version_never_lets_a_stale_holder_renew_or_release_the_new_claim() {
    each(|store| {
        let stale = store
            .acquire_claim("task-a", "worker-1", t(0), 30.0, &none())
            .unwrap()
            .unwrap();
        assert_eq!(store.sweep_expired_claims(t(30)).unwrap(), vec!["task-a"]);
        let current = store
            .acquire_claim("task-a", "worker-2", t(31), 30.0, &none())
            .unwrap()
            .unwrap();
        assert_eq!(current.version, stale.version, "row was recreated at v1");

        let err = store.renew_claim(&stale, t(32), 30.0).err().unwrap();
        assert!(err.is_claim_lost(), "stale renew must be lost, got {err:?}");
        store.release_claim(&stale, Some(t(33))).unwrap();

        assert_eq!(store.load_claim("task-a").unwrap(), Some(current));
        assert_eq!(
            types(store, "task-a"),
            vec![EVENT_ACQUIRED, EVENT_EXPIRED, EVENT_ACQUIRED]
        );
        store
            .record_prepare_skip(&stale, "stale holder dead-end", t(34))
            .unwrap();
        assert_eq!(
            store.load_claim("task-a").unwrap().unwrap().worker_id,
            "worker-2"
        );
    });
}

#[test]
fn reacquiring_a_task_replaces_its_conflict_keys() {
    each(|store| {
        store
            .acquire_claim("task-a", "worker-1", t(0), 30.0, &conflict_keys(["old"]))
            .unwrap()
            .unwrap();
        store
            .acquire_claim("task-a", "worker-2", t(31), 30.0, &conflict_keys(["new"]))
            .unwrap()
            .expect("lapsed lease is stolen");
        let freed = store
            .acquire_claim("task-b", "worker-3", t(32), 30.0, &conflict_keys(["old"]))
            .unwrap();
        assert!(freed.is_some(), "the stolen row no longer holds 'old'");
        let blocked = store
            .acquire_claim("task-c", "worker-4", t(32), 30.0, &conflict_keys(["new"]))
            .unwrap();
        assert!(blocked.is_none(), "the stolen row now holds 'new'");

        store
            .acquire_claim("task-a", "worker-2", t(33), 30.0, &conflict_keys(["newer"]))
            .unwrap()
            .unwrap();
        let unblocked = store
            .acquire_claim("task-c", "worker-4", t(34), 30.0, &conflict_keys(["new"]))
            .unwrap();
        assert!(unblocked.is_some(), "'new' was replaced by 'newer'");
    });
}

#[test]
fn fractional_lease_seconds_round_to_the_nearest_microsecond() {
    each(|store| {
        let claim = store
            .acquire_claim("task-a", "worker-1", t(0), 1.005, &none())
            .unwrap()
            .unwrap();
        assert_eq!(
            claim.lease_expires_at,
            t(0) + Duration::microseconds(1_005_000)
        );
        assert_eq!(
            store
                .load_claim("task-a")
                .unwrap()
                .unwrap()
                .lease_expires_at,
            claim.lease_expires_at
        );
        let renewed = store.renew_claim(&claim, t(1), 1.005).unwrap();
        assert_eq!(
            renewed.lease_expires_at,
            t(1) + Duration::microseconds(1_005_000)
        );
    });
}

#[test]
fn a_nan_lease_is_refused_without_writing_anything() {
    each(|store| {
        let err = store
            .acquire_claim("task-a", "worker-1", t(0), f64::NAN, &none())
            .expect_err("NaN lease refused");
        assert!(
            matches!(err, ClaimStoreError::LeaseOutOfRange { .. }),
            "{err:?}"
        );
        assert_eq!(store.load_claim("task-a").unwrap(), None);
        assert!(store.list_events().unwrap().is_empty());

        let claim = store
            .acquire_claim("task-a", "worker-1", t(0), 30.0, &none())
            .unwrap()
            .unwrap();
        let err = store.renew_claim(&claim, t(5), f64::NAN).err().unwrap();
        assert!(
            matches!(err, ClaimStoreError::LeaseOutOfRange { .. }),
            "{err:?}"
        );
        assert_eq!(store.load_claim("task-a").unwrap(), Some(claim));
        assert_eq!(types(store, "task-a"), vec![EVENT_ACQUIRED]);
    });
}

#[test]
fn concurrent_acquire_on_one_file_admits_exactly_one_winner() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("race.db");
    let workers = 8;
    let barrier = Arc::new(Barrier::new(workers));
    let handles: Vec<_> = (0..workers)
        .map(|i| {
            let path = path.clone();
            let barrier = barrier.clone();
            thread::spawn(move || {
                let store = SqliteClaimStore::open(&path);
                barrier.wait();
                let store = store.unwrap();
                let won = store
                    .acquire_claim("task-hot", &format!("worker-{i}"), t(0), 30.0, &none())
                    .unwrap()
                    .is_some();
                let keyed = store
                    .acquire_claim(
                        &format!("task-{i}"),
                        &format!("worker-{i}"),
                        t(0),
                        30.0,
                        &conflict_keys(["shared-resource"]),
                    )
                    .unwrap()
                    .is_some();
                (won, keyed)
            })
        })
        .collect();
    let results: Vec<(bool, bool)> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    assert_eq!(results.iter().filter(|(won, _)| *won).count(), 1);
    assert_eq!(results.iter().filter(|(_, keyed)| *keyed).count(), 1);
    let store = SqliteClaimStore::open(&path).unwrap();
    assert_eq!(store.list_task_events("task-hot").unwrap().len(), 1);
    assert_eq!(store.list_events().unwrap().len(), 2);
    assert_eq!(store.list_claims().unwrap().len(), 2);
}

#[test]
fn a_failed_ledger_write_rolls_back_the_claim_it_journals() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("claims.db");
    let store = SqliteClaimStore::open(&path).unwrap();
    let held = store
        .acquire_claim("task-held", "worker-1", t(0), 30.0, &none())
        .unwrap()
        .unwrap();
    Connection::open(&path)
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER refuse_ledger BEFORE INSERT ON orchestrator_events \
             BEGIN SELECT RAISE(ABORT, 'ledger refused'); END;",
        )
        .unwrap();

    let err = store
        .acquire_claim("task-a", "worker-1", t(1), 30.0, &none())
        .expect_err("ledger failure surfaces");
    assert!(err.to_string().contains("ledger refused"), "{err}");
    assert_eq!(store.load_claim("task-a").unwrap(), None);

    assert!(store.renew_claim(&held, t(2), 30.0).is_err());
    assert_eq!(store.load_claim("task-held").unwrap(), Some(held.clone()));

    assert!(store.release_claim(&held, Some(t(3))).is_err());
    assert!(store.sweep_expired_claims(t(59)).is_err());
    assert_eq!(store.load_claim("task-held").unwrap(), Some(held));
    assert_eq!(store.list_events().unwrap().len(), 1);
}

#[test]
fn sqlite_state_survives_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("durable.db");
    {
        let store = SqliteClaimStore::open(&path).unwrap();
        store
            .acquire_claim("task-a", "worker-1", t(0), 30.0, &conflict_keys(["k"]))
            .unwrap()
            .unwrap();
        store
            .record_session_pause(t(50), t(0), 30.0, "run-1", "")
            .unwrap();
        store.record_graph_snapshot(&[item_a()], t(1)).unwrap();
    }
    let store = SqliteClaimStore::open(&path).unwrap();
    assert_eq!(
        store.load_claim("task-a").unwrap().unwrap().worker_id,
        "worker-1"
    );
    assert_eq!(store.session_pause_until(t(10), "").unwrap(), Some(t(30)));
    assert_eq!(store.list_graph_snapshot_items(1).unwrap(), vec![item_a()]);
    assert!(
        store
            .acquire_claim("task-b", "worker-2", t(5), 30.0, &conflict_keys(["k"]))
            .unwrap()
            .is_none()
    );
}

fn build_v3_store(path: &Path) {
    let conn = Connection::open(path).unwrap();
    conn.execute_batch(
        "CREATE TABLE task_claims (
           task_id            TEXT PRIMARY KEY,
           worker_id          TEXT NOT NULL,
           claimed_at         DATETIME NOT NULL,
           lease_expires_at   DATETIME NOT NULL,
           version            INTEGER NOT NULL,
           conflict_keys_json TEXT NOT NULL DEFAULT '[]'
         );
         CREATE TABLE orchestrator_schema_version (
           id      INTEGER PRIMARY KEY CHECK (id = 1),
           version INTEGER NOT NULL
         );
         CREATE TABLE work_items (
           task_id                    TEXT PRIMARY KEY,
           source_kind                TEXT,
           source_ref                 TEXT,
           source_url                 TEXT,
           source_version             TEXT,
           task_content_hash          TEXT,
           priority                   INTEGER NOT NULL DEFAULT 0,
           required_capabilities_json TEXT NOT NULL DEFAULT '[]',
           conflict_keys_json         TEXT NOT NULL DEFAULT '[]',
           first_seen_at              TEXT NOT NULL,
           last_seen_at               TEXT NOT NULL,
           disappeared_at             TEXT,
           metadata_json              TEXT NOT NULL DEFAULT '{}'
         );
         INSERT INTO task_claims (task_id, worker_id, claimed_at, lease_expires_at, version, \
           conflict_keys_json) VALUES ('task-a', 'worker-1', '2026-05-28T12:00:00+00:00', \
           '2026-05-28T12:00:30+00:00', 1, '[]');
         INSERT INTO work_items (task_id, first_seen_at, last_seen_at) VALUES ('task-a', \
           '2026-05-28T12:00:00+00:00', '2026-05-28T12:00:00+00:00');
         INSERT INTO orchestrator_schema_version (id, version) VALUES (1, 3);",
    )
    .unwrap();
}

fn build_v6_stop_table_without_later_columns(conn: &Connection) {
    conn.execute_batch(
        "CREATE TABLE orchestrator_stop_events (
           id          INTEGER PRIMARY KEY AUTOINCREMENT,
           kind        TEXT NOT NULL,
           subject     TEXT NOT NULL,
           detail      TEXT NOT NULL,
           occurred_at TEXT NOT NULL
         );
         INSERT INTO orchestrator_stop_events (kind, subject, detail, occurred_at) VALUES \
           ('no-op-cycle', '/repo', 'nothing', '2026-05-28T12:00:00+00:00');",
    )
    .unwrap();
}

#[test]
fn v3_store_is_refused_then_upgrades_keeping_rows_with_empty_ledgers() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("v3.db");
    build_v3_store(&path);
    {
        let conn = Connection::open(&path).unwrap();
        build_v6_stop_table_without_later_columns(&conn);
    }
    let err = SqliteClaimStore::open(&path).unwrap_err();
    assert!(err.is_schema_mismatch(), "{err}");
    assert!(err.to_string().contains("fw db upgrade"), "{err}");
    let upgrade = SqliteClaimStore::upgrade(&path, "proj").unwrap();
    assert_eq!(upgrade.from, Some(3));
    assert_eq!(upgrade.to, CURRENT_ORCH_SCHEMA_VERSION);
    let store = SqliteClaimStore::open_partition(&path, "proj").unwrap();
    let claim = store.load_claim("task-a").unwrap().unwrap();
    assert_eq!(claim.worker_id, "worker-1");
    assert_eq!(claim.lease_expires_at, t(30));
    assert!(store.load_work_item("task-a").unwrap().is_some());
    assert!(store.list_events().unwrap().is_empty());
    assert!(store.list_graph_snapshots().unwrap().is_empty());
    assert!(store.list_session_pauses().unwrap().is_empty());
    let stops = store.list_stop_events().unwrap();
    assert_eq!(stops.len(), 1);
    assert_eq!(stops[0].run_id, "");
    assert_eq!(stops[0].attribution, "");
    store
        .record_human_review(REASON_AWAITING_APPROVAL, "task-a", t(1), "run-1", "")
        .unwrap();
    assert_eq!(store.list_human_review_queue().unwrap().len(), 1);
    drop(store);
    let conn = Connection::open(&path).unwrap();
    let version: i64 = conn
        .query_row(
            "SELECT version FROM orchestrator_schema_version WHERE id = 1",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(version, i64::from(CURRENT_ORCH_SCHEMA_VERSION));
}

fn dump_table(conn: &Connection, table: &str, skip: &[&str]) -> Vec<String> {
    let columns: Vec<String> = conn
        .prepare(&format!(
            "SELECT name FROM pragma_table_info('{table}') ORDER BY cid"
        ))
        .unwrap()
        .query_map([], |r| r.get::<_, String>(0))
        .unwrap()
        .map(Result::unwrap)
        .filter(|c| !skip.contains(&c.as_str()))
        .collect();
    assert!(!columns.is_empty(), "{table} missing");
    let select = columns
        .iter()
        .map(|c| format!("quote({c})"))
        .collect::<Vec<_>>()
        .join(" || '|' || ");
    let mut rows: Vec<String> = conn
        .prepare(&format!("SELECT {select} FROM {table}"))
        .unwrap()
        .query_map([], |r| r.get::<_, String>(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    rows.sort();
    rows
}

#[test]
fn pause_account_sqlite_v10_store_upgrades_in_place_keeping_every_row() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("v10.db");
    let before: Vec<Vec<String>> = {
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(include_str!("../fixtures/orchestrator-schema-v10.sql"))
            .unwrap();
        ORCH_PARTITIONED_TABLES
            .iter()
            .map(|table| dump_table(&conn, table, &[]))
            .collect()
    };
    assert!(
        before.iter().all(|rows| !rows.is_empty()),
        "every table seeded"
    );
    let err = SqliteClaimStore::open_partition(&path, "proj").unwrap_err();
    assert!(err.is_schema_mismatch(), "{err}");
    assert!(err.to_string().contains("fw db upgrade"), "{err}");

    let upgrade = SqliteClaimStore::upgrade(&path, "proj").unwrap();
    assert_eq!(upgrade.from, Some(10));
    assert_eq!(upgrade.to, CURRENT_ORCH_SCHEMA_VERSION);
    assert_eq!(CURRENT_ORCH_SCHEMA_VERSION, 11);
    assert!(upgrade.partitioned.is_empty());
    {
        let conn = Connection::open(&path).unwrap();
        for (table, rows) in ORCH_PARTITIONED_TABLES.iter().zip(&before) {
            assert_eq!(&dump_table(&conn, table, &["account"]), rows, "{table}");
        }
        let nulls: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM orchestrator_session_pauses WHERE account IS NULL",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(nulls, 2, "legacy pauses read back NULL, never backfilled");
        let clears: i64 = conn
            .query_row(
                &format!("SELECT COUNT(*) FROM {ORCH_PAUSE_CLEARS_TABLE}"),
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(clears, 0);
    }

    let store = SqliteClaimStore::open_partition(&path, "proj").unwrap();
    let pauses = store.list_session_pauses().unwrap();
    assert_eq!(pauses.len(), 2);
    assert!(
        pauses
            .iter()
            .all(|p| p.account.is_none() && p.cleared.is_none())
    );
    assert_eq!(pauses[1].run_id, "run-limit");
    assert_eq!(pauses[1].pause_until, t(30));
    for account in ["alice", "bob", DEFAULT_PAUSE_ACCOUNT] {
        assert_eq!(
            store.session_pause_until(t(10), account).unwrap(),
            Some(t(30)),
            "{account:?}"
        );
    }
    store
        .record_session_pause(t(50), t(10), 35.0, "run-a", "alice")
        .unwrap();
    assert_eq!(
        store.session_pause_until(t(11), "bob").unwrap(),
        Some(t(30))
    );
    assert_eq!(
        store.session_pause_until(t(11), "alice").unwrap(),
        Some(t(45))
    );
    assert!(
        store
            .clear_session_pause(pauses[1].id, t(12), PAUSE_CLEAR_VIA_CLI, "legacy")
            .unwrap()
    );
    assert_eq!(store.session_pause_until(t(13), "bob").unwrap(), None);
    assert_eq!(
        store.session_pause_until(t(13), "alice").unwrap(),
        Some(t(45))
    );
    assert_eq!(store.load_claim("t1").unwrap().unwrap().version, 2);
    assert_eq!(store.load_work_item_dependencies("t1").unwrap(), vec!["t0"]);
    assert_eq!(store.list_human_review_queue().unwrap().len(), 1);
    drop(store);
    assert!(SqliteClaimStore::upgrade(&path, "proj").unwrap().is_noop());
}

#[test]
fn a_taken_over_holder_can_neither_renew_release_nor_prepare_skip_the_new_owners_claim() {
    each(|store| {
        let stale = store
            .acquire_claim("task-a", "worker-1", t(0), 30.0, &conflict_keys(["k"]))
            .unwrap()
            .unwrap();
        let owner = store
            .acquire_claim("task-a", "worker-2", t(31), 30.0, &conflict_keys(["k"]))
            .unwrap()
            .expect("lapsed lease is taken over");

        let err = store.renew_claim(&stale, t(32), 30.0).err().unwrap();
        assert!(err.is_claim_lost(), "stale renew must be lost, got {err:?}");
        store.release_claim(&stale, Some(t(33))).unwrap();
        store
            .record_prepare_skip(&stale, "stale holder dead-end", t(34))
            .unwrap();

        assert_eq!(
            store.load_claim("task-a").unwrap(),
            Some(owner.clone()),
            "the new owner's row is untouched: same worker, version and lease"
        );
        assert_eq!(types(store, "task-a"), vec![EVENT_ACQUIRED, EVENT_STOLEN]);
        assert!(
            store
                .acquire_claim("task-b", "worker-3", t(35), 30.0, &conflict_keys(["k"]))
                .unwrap()
                .is_none(),
            "the new owner still holds its conflict key"
        );
        let renewed = store.renew_claim(&owner, t(36), 30.0).unwrap();
        assert_eq!(renewed.version, owner.version + 1);
    });
}

#[test]
fn claim_versions_rise_while_the_row_lives_and_restart_at_one_once_it_is_deleted() {
    each(|store| {
        let v1 = store
            .acquire_claim("task-a", "worker-1", t(0), 30.0, &none())
            .unwrap()
            .unwrap();
        let v2 = store.renew_claim(&v1, t(10), 30.0).unwrap();
        let v3 = store
            .acquire_claim("task-a", "worker-2", t(40), 30.0, &none())
            .unwrap()
            .expect("lapsed lease is taken over");
        let v4 = store.renew_claim(&v3, t(41), 30.0).unwrap();
        let v5 = store
            .acquire_claim("task-a", "worker-2", t(42), 30.0, &none())
            .unwrap()
            .expect("the holder re-acquires its own live claim");
        let versions: Vec<i64> = [&v1, &v2, &v3, &v4, &v5]
            .iter()
            .map(|c| c.version)
            .collect();
        assert_eq!(versions, vec![1, 2, 3, 4, 5]);
        for earlier in [&v1, &v2, &v3, &v4] {
            let err = store.renew_claim(earlier, t(43), 30.0).err().unwrap();
            assert!(
                err.is_claim_lost(),
                "superseded token v{} must be lost, got {err:?}",
                earlier.version
            );
        }
        assert_eq!(store.load_claim("task-a").unwrap(), Some(v5.clone()));

        store.release_claim(&v5, Some(t(44))).unwrap();
        let fresh = store
            .acquire_claim("task-a", "worker-1", t(45), 30.0, &none())
            .unwrap()
            .unwrap();
        assert_eq!(
            fresh.version, 1,
            "a deleted row restarts its version: versions order one row's lifetime only"
        );
        assert_eq!(
            types(store, "task-a"),
            vec![
                EVENT_ACQUIRED,
                EVENT_RENEWED,
                EVENT_STOLEN,
                EVENT_RENEWED,
                EVENT_ACQUIRED,
                EVENT_RELEASED,
                EVENT_ACQUIRED
            ]
        );
    });
}

#[test]
fn conflict_keys_taken_over_or_reacquired_after_a_sweep_keep_excluding_overlaps() {
    each(|store| {
        store
            .acquire_claim("task-a", "worker-1", t(0), 10.0, &conflict_keys(["k"]))
            .unwrap()
            .unwrap();
        assert_eq!(store.sweep_expired_claims(t(10)).unwrap(), vec!["task-a"]);
        let after_sweep = store
            .acquire_claim("task-a", "worker-2", t(11), 10.0, &conflict_keys(["k"]))
            .unwrap()
            .expect("the swept task is free");
        assert!(
            store
                .acquire_claim("task-b", "worker-3", t(12), 10.0, &conflict_keys(["k"]))
                .unwrap()
                .is_none(),
            "the claim taken after the sweep holds k"
        );

        let taken_over = store
            .acquire_claim(
                "task-a",
                "worker-4",
                t(21),
                10.0,
                &conflict_keys(["k", "j"]),
            )
            .unwrap()
            .expect("lapsed lease is taken over");
        assert_eq!(taken_over.version, after_sweep.version + 1);
        for (task, key) in [("task-b", "k"), ("task-c", "j")] {
            assert!(
                store
                    .acquire_claim(task, "worker-3", t(22), 10.0, &conflict_keys([key]))
                    .unwrap()
                    .is_none(),
                "the taken-over claim holds {key}"
            );
            assert!(store.load_claim(task).unwrap().is_none());
        }
        assert!(
            store
                .acquire_claim("task-b", "worker-3", t(31), 10.0, &conflict_keys(["k"]))
                .unwrap()
                .is_some(),
            "k frees once the taken-over lease lapses"
        );
    });
}

#[test]
fn renewing_a_lapsed_unswept_claim_never_leaves_two_live_claims_with_overlapping_keys() {
    each(|store| {
        let t1 = store
            .acquire_claim("task-1", "worker-1", t(0), 10.0, &conflict_keys(["k"]))
            .unwrap()
            .unwrap();
        let t2 = store
            .acquire_claim("task-2", "worker-2", t(11), 10.0, &conflict_keys(["k"]))
            .unwrap()
            .expect("task-1's lease lapsed at t(10) and is unswept, so k does not block task-2");
        let renew = store.renew_claim(&t1, t(12), 10.0);
        let live: Vec<_> = store
            .list_claims()
            .unwrap()
            .into_iter()
            .filter(|c| c.lease_expires_at > t(12))
            .map(|c| (c.task_id, c.worker_id, c.version, c.lease_expires_at))
            .collect();
        assert!(
            live.len() < 2,
            "PROMISE VIOLATED: task-1 and task-2 both hold conflict key k and both claims are \
             live at t(12): {live:?}. worker-1's lease on task-1 lapsed at t(10) unswept, \
             worker-2 acquired task-2 with k at t(11) (version {}), then worker-1 renewed its \
             lapsed claim at t(12): {renew:?}",
            t2.version
        );
    });
}

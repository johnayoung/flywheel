use super::deciding::{
    Decision, Facts, Presence, Steering, Submit, decide, mid_turn_key, normalized, unacked,
};
use super::runtime::Draft;
use super::*;
use crate::status::{AgentStatus, StatusView};
use std::sync::Arc;

fn at(secs: i64) -> DateTime<Utc> {
    DateTime::from_timestamp(1_800_000_000 + secs, 0).unwrap()
}

fn item(id: &str, when: When) -> QueueItem {
    QueueItem {
        id: id.to_owned(),
        text: format!("prompt {id}"),
        when,
        added_at: at(0),
        blocked_at: None,
        from: None,
        priority: false,
        watch: None,
        topic: None,
        state: ItemState::Pending,
    }
}

fn queue(items: Vec<QueueItem>) -> SessionQueue {
    SessionQueue {
        items,
        ..SessionQueue::default()
    }
}

fn status(status: AgentStatus, since: i64) -> Option<StatusView> {
    Some(StatusView {
        status,
        state: crate::status::shown_state(status, false, None),
        screen: false,
        detail: None,
        since: at(since),
        questions: Vec::new(),
    })
}

/// An agent at rest since t=10, looked at t=20: nobody typing, nothing
/// holding it.
fn facts(status_now: Option<StatusView>) -> Facts {
    Facts {
        now: at(20),
        presence: Presence::Ready,
        status: status_now,
        typed_ago: None,
        draft: 0,
        editing: false,
        quiet: Duration::from_secs(8),
        ack: ACK_TIMEOUT,
        owner: None,
        steering: None,
        prompted: None,
    }
}

fn waits(decision: &Decision, needle: &str) {
    match decision {
        Decision::Wait(why) => assert!(why.contains(needle), "{why:?} lacks {needle:?}"),
        other => panic!("expected a wait ({needle}), got {other:?}"),
    }
}

#[test]
fn a_done_item_goes_once_the_agent_rests_and_waits_while_it_works() {
    let q = queue(vec![item("a1", When::Done), item("b2", When::Done)]);
    assert_eq!(
        decide(&q, &facts(status(AgentStatus::Done, 10))),
        Decision::Deliver("a1".into())
    );
    assert_eq!(
        decide(&q, &facts(status(AgentStatus::Idle, 10))),
        Decision::Deliver("a1".into()),
        "a seen turn (or a fresh agent) is at rest too"
    );
    waits(
        &decide(&q, &facts(status(AgentStatus::Working, 10))),
        "working",
    );
    waits(
        &decide(&q, &facts(status(AgentStatus::Unknown, 10))),
        "report",
    );
    waits(&decide(&q, &facts(None)), "report");
}

#[test]
fn never_while_blocked_whatever_the_trigger() {
    for when in [When::Done, When::Idle] {
        let q = queue(vec![item("a1", when)]);
        waits(
            &decide(&q, &facts(status(AgentStatus::Blocked, 10))),
            "blocked",
        );
    }
    let q = queue(vec![item("a1", When::BlockedCleared)]);
    assert_eq!(
        decide(&q, &facts(status(AgentStatus::Blocked, 12))),
        Decision::NoteBlocked {
            item: "a1".into(),
            at: at(12)
        }
    );
    let mut noted = q.clone();
    noted.items[0].blocked_at = Some(at(12));
    waits(
        &decide(&noted, &facts(status(AgentStatus::Blocked, 12))),
        "blocked",
    );
}

#[test]
fn the_next_item_waits_for_a_rest_after_the_last_delivery() {
    let mut q = queue(vec![item("b2", When::Done)]);
    q.last_delivered_at = Some(at(15));
    // Still the rest from before the delivery: the prompt was not taken up.
    waits(
        &decide(&q, &facts(status(AgentStatus::Done, 10))),
        "take up",
    );
    // It worked and finished again.
    assert_eq!(
        decide(&q, &facts(status(AgentStatus::Done, 17))),
        Decision::Deliver("b2".into())
    );
    // A prompt that never started a turn stalls the queue.
    let mut late = facts(status(AgentStatus::Done, 10));
    late.now = at(15) + chrono::Duration::from_std(ACK_TIMEOUT).unwrap();
    assert!(matches!(decide(&q, &late), Decision::Stall(why) if why.contains("did not start")));
}

#[test]
fn a_retry_after_a_lost_prompt_delivers_instead_of_stalling_again() {
    // A prompt delivered at t=15 that the agent never took up (its
    // process was replaced, say): its rest still dates from t=10.
    let mut q = queue(vec![item("b2", When::Done)]);
    q.last_delivered_at = Some(at(15));
    let mut late = facts(status(AgentStatus::Done, 10));
    late.now = at(15) + chrono::Duration::from_std(ACK_TIMEOUT).unwrap();
    let Decision::Stall(reason) = decide(&q, &late) else {
        panic!("expected a stall");
    };
    q.stalled = Some(Stall {
        at: late.now,
        reason,
        item: Some("b2".into()),
    });
    // Resumed (or relaunched): the next item goes, it does not stall again.
    q.retry();
    assert_eq!(decide(&q, &late), Decision::Deliver("b2".into()));
}

#[test]
fn idle_waits_until_someone_has_seen_the_answer() {
    let q = queue(vec![item("a1", When::Idle)]);
    waits(&decide(&q, &facts(status(AgentStatus::Done, 10))), "looked");
    assert_eq!(
        decide(&q, &facts(status(AgentStatus::Idle, 10))),
        Decision::Deliver("a1".into())
    );
}

#[test]
fn blocked_cleared_waits_for_a_block_then_the_rest_after_it() {
    let mut q = queue(vec![item("a1", When::BlockedCleared)]);
    waits(
        &decide(&q, &facts(status(AgentStatus::Done, 10))),
        "block on",
    );
    q.items[0].blocked_at = Some(at(12));
    waits(
        &decide(&q, &facts(status(AgentStatus::Done, 10))),
        "after the block",
    );
    assert_eq!(
        decide(&q, &facts(status(AgentStatus::Done, 14))),
        Decision::Deliver("a1".into())
    );
}

#[test]
fn typing_owners_and_a_fresh_rest_hold_it_back() {
    let q = queue(vec![item("a1", When::Done)]);
    let mut typing = facts(status(AgentStatus::Done, 10));
    typing.typed_ago = Some(Duration::from_secs(3));
    waits(&decide(&q, &typing), "typed 3s ago");
    typing.typed_ago = Some(Duration::from_secs(9));
    assert_eq!(decide(&q, &typing), Decision::Deliver("a1".into()));

    let mut owned = facts(status(AgentStatus::Done, 10));
    owned.owner = Some("a fan-out grading".into());
    waits(&decide(&q, &owned), "a fan-out grading is using");

    let mut fresh = facts(status(AgentStatus::Done, 10));
    fresh.now = at(10) + chrono::Duration::milliseconds(500);
    waits(&decide(&q, &fresh), "settling");
}

#[test]
fn paused_stalled_gone_and_starting_sessions() {
    let mut q = queue(vec![item("a1", When::Done)]);
    q.paused = true;
    waits(&decide(&q, &facts(status(AgentStatus::Done, 10))), "paused");
    q.paused = false;
    q.stalled = Some(Stall {
        at: at(1),
        reason: "boom".into(),
        item: None,
    });
    waits(
        &decide(&q, &facts(status(AgentStatus::Done, 10))),
        "stalled: boom",
    );
    q.stalled = None;
    let mut gone = facts(status(AgentStatus::Done, 10));
    gone.presence = Presence::Gone("its agent exited (exit code 1)".into());
    assert_eq!(
        decide(&q, &gone),
        Decision::Stall("its agent exited (exit code 1)".into())
    );
    let mut starting = facts(None);
    starting.presence = Presence::Starting("waiting for the hub to restore it");
    waits(&decide(&q, &starting), "restore");
    q.items[0].state = ItemState::Sending { sending_at: at(5) };
    waits(
        &decide(&q, &facts(status(AgentStatus::Done, 10))),
        "being delivered",
    );
}

#[test]
fn stored_queues_round_trip_and_keep_their_order() {
    let mut q = queue(vec![
        item("p1", When::Idle),
        item("p2", When::BlockedCleared),
    ]);
    q.items.insert(
        0,
        QueueItem {
            state: ItemState::Delivered {
                delivered_at: at(3),
                reconciled: true,
            },
            ..item("d1", When::Done)
        },
    );
    q.last_delivered_at = Some(at(3));
    let text = serde_json::to_string(&q).unwrap();
    assert!(text.contains(r#""state":"delivered""#), "{text}");
    assert!(text.contains(r#""when":"blocked-cleared""#), "{text}");
    let back: SessionQueue = serde_json::from_str(&text).unwrap();
    assert_eq!(back, q);
    assert_eq!(back.pending_count(), 2);
    assert_eq!(back.head().unwrap().id, "p1");
    // A queue written without the optional fields loads.
    let minimal: SessionQueue = serde_json::from_str(
        r#"{"items":[{"id":"x1","text":"t","added_at":"2027-01-15T08:00:00Z","state":"pending"}]}"#,
    )
    .unwrap();
    assert_eq!(minimal.items[0].when, When::Done);
    assert!(!minimal.paused);
}

#[test]
fn history_is_bounded_and_delivered_items_stay_first() {
    let mut q = SessionQueue::default();
    for n in 0..(MAX_DELIVERED_KEPT + 5) {
        q.items.push(QueueItem {
            state: ItemState::Delivered {
                delivered_at: at(i64::try_from(n).unwrap()),
                reconciled: false,
            },
            ..item(&format!("d{n}"), When::Done)
        });
    }
    q.items.insert(3, item("p1", When::Done));
    q.settle_order();
    q.trim_history();
    assert_eq!(q.items.len(), MAX_DELIVERED_KEPT + 1);
    assert_eq!(q.items.last().unwrap().id, "p1");
    assert_eq!(q.items[0].id, "d5", "the oldest went first");
}

#[test]
fn triggers_and_quiet_windows_parse() {
    assert_eq!(When::parse("done").unwrap(), When::Done);
    assert_eq!(
        When::parse("blocked_cleared").unwrap(),
        When::BlockedCleared
    );
    assert_eq!(When::parse(" IDLE ").unwrap(), When::Idle);
    assert!(When::parse("soon").is_err());
    assert_eq!(parse_quiet("8").unwrap(), Duration::from_secs(8));
    assert_eq!(parse_quiet("1m30s").unwrap(), Duration::from_secs(90));
    assert!(parse_quiet("0s").is_err());
    assert!(parse_quiet("11m").is_err());
    assert!(parse_quiet("5h").is_err());
    assert!(parse_quiet("5").is_ok());
}

#[test]
fn prompts_are_trimmed_and_bounded() {
    assert_eq!(validate_text("do it\n\n").unwrap(), "do it");
    assert!(validate_text(" \n ").is_err());
    assert!(validate_text(&"x".repeat(MAX_TEXT_BYTES + 1)).is_err());
    assert_eq!(normalized("a\n  b\tc "), "a b c");
}

#[test]
fn a_draft_left_in_the_input_or_an_open_editor_holds_it_back() {
    let q = queue(vec![item("a1", When::Done)]);
    let mut f = facts(status(AgentStatus::Done, 10));
    // Typed long ago, but never sent: pasting now would merge into it.
    f.typed_ago = Some(Duration::from_secs(600));
    f.draft = 1;
    waits(&decide(&q, &f), "never sent");
    f.draft = 0;
    assert_eq!(decide(&q, &f), Decision::Deliver("a1".into()));
    f.editing = true;
    waits(&decide(&q, &f), "editor");
}

#[test]
fn the_draft_model_follows_typing_editing_and_sending() {
    let mut d = Draft::default();
    d.feed(b"x");
    assert_eq!(d.chars(), 1);
    // Backspace (DEL and ^H) takes a character, multi-byte ones whole.
    d.feed("\u{e9}".as_bytes());
    assert_eq!(d.chars(), 2);
    d.feed(b"\x7f\x08");
    assert_eq!(d.chars(), 0);
    // Arrows, focus, and SGR mouse reports are not text.
    d.feed(b"\x1b[A\x1b[I\x1b[<0;3;4M\x1bOB");
    assert_eq!(d.chars(), 0);
    // Enter sends it; ^U and ^C clear it; ^W takes a word.
    d.feed(b"fix the bug\x17");
    assert_eq!(d.text(), "fix the ");
    d.feed(b"\x15");
    assert_eq!(d.chars(), 0);
    d.feed(b"abc\x03");
    assert_eq!(d.chars(), 0);
    d.feed(b"run it\r");
    assert_eq!(d.chars(), 0);
    // Escape twice running (one key per feed, as a browser sends them).
    d.feed(b"draft");
    d.feed(b"\x1b");
    assert_eq!(d.chars(), 5);
    d.feed(b"\x1b");
    assert_eq!(d.chars(), 0);
    d.feed(b"a\x1bb\x1b");
    assert_eq!(d.text(), "a");
    d.feed(b"\x15");
    // A bracketed paste is text, its line breaks included; Enter after
    // it sends it.
    d.feed(b"\x1b[200~one\rtwo\x1b[201~");
    assert_eq!(d.text(), "one\rtwo");
    d.feed(b"\r");
    assert_eq!(d.chars(), 0);
}

#[test]
fn typing_and_drafts_carry_across_a_handoff() {
    let old = QueueRuntime::default();
    old.note("s1", b"half a prom", true);
    old.note("s2", b"sent\r", true);
    let exported = old.typing_export();
    let json = serde_json::to_string(&exported).unwrap();
    let new = QueueRuntime::default();
    new.typing_import(serde_json::from_str(&json).unwrap());
    assert_eq!(new.draft_chars("s1"), 11);
    assert_eq!(new.draft_chars("s2"), 0);
    assert!(new.typed_ago("s1").unwrap() < Duration::from_secs(5));
    assert!(new.typed_ago("s2").is_some());
    new.clear_draft("s1");
    assert_eq!(new.draft_chars("s1"), 0);
    new.forget("s1");
    assert!(new.typed_ago("s1").is_none());
}

#[test]
fn an_editor_lease_lapses_or_is_let_go() {
    let rt = QueueRuntime::default();
    assert!(!rt.is_editing("i1"));
    rt.set_editing("i1", true);
    assert!(rt.is_editing("i1"));
    rt.set_editing("i1", false);
    assert!(!rt.is_editing("i1"));
}

/// The delivery thread's wakeup: a nudge sent while it is busy is kept
/// for its next wait, a resume or stop nudges, and dropping the runtime
/// (the hub) ends a wait with no timeout.
#[test]
fn the_delivery_wakeup_keeps_nudges_and_closes_with_the_runtime() {
    let rt = QueueRuntime::default();
    let wakeup = Arc::clone(&rt.wakeup);
    // Nothing pending: a bounded wait times out (still open).
    let started = std::time::Instant::now();
    assert!(wakeup.wait(Some(Duration::from_millis(20))));
    assert!(started.elapsed() >= Duration::from_millis(20));
    // A nudge before the wait is not lost, and is consumed by it.
    wakeup.nudge();
    assert!(wakeup.wait(None));
    rt.resume();
    assert!(wakeup.wait(None));
    rt.stop(Duration::ZERO);
    assert!(wakeup.wait(None));
    // Blocked with no timeout, the thread is let go when the hub goes.
    let waiter = {
        let wakeup = Arc::clone(&wakeup);
        std::thread::spawn(move || wakeup.wait(None))
    };
    std::thread::sleep(Duration::from_millis(50));
    drop(rt);
    assert!(!waiter.join().unwrap(), "a closed wakeup ends the wait");
}

#[test]
fn a_priority_item_goes_behind_earlier_priority_items_and_never_ahead_of_one_being_sent() {
    let sending = QueueItem {
        state: ItemState::Sending { sending_at: at(1) },
        ..item("s1", When::Done)
    };
    let delivered = QueueItem {
        state: ItemState::Delivered {
            delivered_at: at(0),
            reconciled: false,
        },
        ..item("d1", When::Done)
    };
    let mut q = queue(vec![
        delivered,
        sending,
        item("p1", When::Done),
        item("p2", When::Done),
    ]);
    q.items[2].blocked_at = Some(at(2));
    let urgent = |id: &str| QueueItem {
        priority: true,
        watch: None,
        from: Some("lead".into()),
        ..item(id, When::Done)
    };
    q.insert_pending(urgent("u1"));
    q.insert_pending(urgent("u2"));
    q.insert_pending(item("p3", When::Done));
    let order: Vec<&str> = q.items.iter().map(|i| i.id.as_str()).collect();
    assert_eq!(order, ["d1", "s1", "u1", "u2", "p1", "p2", "p3"]);
    // The item being sent stays the head.
    assert_eq!(q.head().unwrap().id, "s1");
    // With nothing being sent, a priority item takes the front, and the
    // old head forgets the block it saw.
    let mut q = queue(vec![
        item("p1", When::BlockedCleared),
        item("p2", When::Done),
    ]);
    q.items[0].blocked_at = Some(at(2));
    q.insert_pending(urgent("u1"));
    let order: Vec<&str> = q.items.iter().map(|i| i.id.as_str()).collect();
    assert_eq!(order, ["u1", "p1", "p2"]);
    assert_eq!(q.items[1].blocked_at, None);
    // Stored items from before senders were kept read as the operator's.
    let old: QueueItem = serde_json::from_str(
        r#"{"id":"x1","text":"t","added_at":"2027-01-15T08:00:00Z","state":"pending"}"#,
    )
    .unwrap();
    assert_eq!(old.from, None);
    assert!(!old.priority);
}

fn from(id: &str, sender: &str, topic: Option<&str>) -> QueueItem {
    QueueItem {
        from: Some(sender.to_owned()),
        topic: topic.map(str::to_owned),
        ..item(id, When::Done)
    }
}

#[test]
fn a_topic_replaces_the_senders_waiting_item_in_place() {
    let mut q = queue(vec![
        from("a", "lead", Some("t")),
        from("b", "other", Some("t")),
        from("c", "lead", None),
        from("d", "lead", Some("t")),
    ]);
    let got = q.supersede(Some("lead"), "t", false, |read| {
        assert_eq!(read, None, "nothing was read");
        "new".to_owned()
    });
    assert_eq!(
        got,
        Supersede::Replaced {
            item: "a".into(),
            place: 1,
            was: vec!["prompt a".into(), "prompt d".into()]
        }
    );
    let ids: Vec<&str> = q.items.iter().map(|i| i.id.as_str()).collect();
    assert_eq!(ids, ["a", "b", "c"], "the older duplicate went");
    assert_eq!(q.items[0].text, "new");
    assert_eq!(q.items[1].text, "prompt b", "another sender's stays");
}

#[test]
fn raising_priority_moves_the_replaced_item_up() {
    let mut q = queue(vec![from("a", "other", None), from("b", "lead", Some("t"))]);
    let got = q.supersede(Some("lead"), "t", true, |_| "urgent".to_owned());
    assert_eq!(
        got,
        Supersede::Replaced {
            item: "b".into(),
            place: 1,
            was: vec!["prompt b".into()]
        }
    );
    assert!(q.items[0].priority && q.items[0].id == "b");
}

#[test]
fn a_read_topic_is_remembered_and_reported() {
    let mut q = queue(vec![]);
    assert_eq!(
        q.supersede(Some("lead"), "t", false, |_| unreachable!()),
        Supersede::None
    );
    q.note_topic(Some("lead"), "t", None, at(5));
    assert_eq!(
        q.supersede(Some("lead"), "t", false, |_| unreachable!()),
        Supersede::AfterRead { at: at(5) }
    );
    assert_eq!(q.topic_read_at(None, "t"), None, "the operator's are apart");
    // Sending counts as read; a pending one on top takes the line.
    let mut sending = from("s", "lead", Some("u"));
    sending.state = ItemState::Sending { sending_at: at(9) };
    q.items = vec![sending, from("p", "lead", Some("u"))];
    let mut seen = None;
    q.supersede(Some("lead"), "u", false, |read| {
        seen = read;
        "x".to_owned()
    });
    assert_eq!(seen, Some(at(9)));
    assert!(!q.is_vacant(), "a remembered topic keeps the queue");
}

#[test]
fn topics_seen_keep_only_the_newest() {
    let mut q = queue(vec![]);
    for n in 0..(MAX_TOPICS_SEEN as i64 + 3) {
        q.note_topic(Some("lead"), &format!("t{n}"), None, at(n));
    }
    assert_eq!(q.topics_seen.len(), MAX_TOPICS_SEEN);
    assert!(q.topic_read_at(Some("lead"), "t0").is_none());
    assert!(q.topic_read_at(Some("lead"), "t3").is_some());
}

#[test]
fn topics_are_checked() {
    assert_eq!(
        validate_topic(" ruling:schema/v2 ").unwrap(),
        "ruling:schema/v2"
    );
    for bad in ["", "has space", "x".repeat(65).as_str(), "emoji\u{2603}"] {
        assert!(validate_topic(bad).is_err(), "{bad:?}");
    }
    assert!(superseded_line("t", at(0)).starts_with("superseded: t ("));
}

#[test]
fn an_item_without_a_topic_reads_and_writes_as_before() {
    let json = serde_json::to_value(item("a", When::Done)).unwrap();
    assert!(json.get("topic").is_none());
    let q = queue(vec![item("a", When::Done)]);
    assert!(
        serde_json::to_value(&q)
            .unwrap()
            .get("topics_seen")
            .is_none()
    );
}

fn message(id: &str, from: &str, text: &str) -> QueueItem {
    QueueItem {
        from: Some(from.to_owned()),
        text: text.to_owned(),
        ..item(id, When::Done)
    }
}

#[test]
fn a_senders_burst_joins_its_unread_message_once() {
    let head = "From lead in r: a message from that agent session";
    let mut q = queue(vec![message("a", "lead", &format!("{head}\n\nfirst"))]);
    assert_eq!(
        q.join_unread("lead", &format!("{head}\n\nsecond")),
        Some(Joined::Appended { item: "a".into() })
    );
    assert_eq!(
        q.items[0].text,
        format!("{head}\n\nfirst\n\n{JOINED_LINE}\n\nsecond")
    );
    // An exact repeat of either part adds nothing.
    for again in ["first", "second"] {
        assert_eq!(
            q.join_unread("lead", &format!("{head}\n\n{again}")),
            Some(Joined::Repeat { item: "a".into() })
        );
    }
    // A message that only contains an earlier one is not a repeat.
    assert_eq!(
        q.join_unread("lead", &format!("{head}\n\nfirst, then more")),
        Some(Joined::Appended { item: "a".into() })
    );
    assert_eq!(q.items.len(), 1);
    // Another header (a successor's) is kept in full.
    q.join_unread("lead", "From lead-2 in r: x\n\nthird");
    assert!(q.items[0].text.ends_with("From lead-2 in r: x\n\nthird"));
}

#[test]
fn only_a_plain_unread_message_from_the_same_sender_is_joined() {
    let text = "From s in r: m\n\nbody";
    let mut topical = message("t", "lead", text);
    topical.topic = Some("ruling".into());
    let mut urgent = message("p", "lead", text);
    urgent.priority = true;
    let mut sent = message("d", "lead", text);
    sent.state = ItemState::Sending { sending_at: at(1) };
    let mut watched = message("w", "lead", text);
    watched.watch = Some("w1".into());
    let mut q = queue(vec![
        topical,
        urgent,
        sent,
        watched,
        message("o", "other", text),
        item("op", When::Done),
    ]);
    assert_eq!(q.join_unread("lead", "From s in r: m\n\nnew"), None);
    // Past the size limit: queued on its own.
    let mut big = queue(vec![message("b", "lead", &"x".repeat(MAX_TEXT_BYTES - 10))]);
    assert_eq!(
        big.join_unread("lead", "From s in r: m\n\nmore than ten bytes"),
        None
    );
}

/// Facts for an agent working since `since` whose lead is `lead`, Claude
/// Code's keys: Enter for its lead, send-now for priority.
fn working(since: i64) -> Facts {
    Facts {
        steering: Some(Steering {
            lead: Some("lead".into()),
            plain: Some(Submit::Enter),
            urgent: Some(Submit::SendNow),
        }),
        ..facts(status(AgentStatus::Working, since))
    }
}

fn sent_by(id: &str, sender: Option<&str>, priority: bool) -> QueueItem {
    QueueItem {
        from: sender.map(str::to_owned),
        priority,
        ..item(id, When::Done)
    }
}

#[test]
fn its_leads_message_and_a_priority_one_go_into_a_running_turn() {
    let lead = sent_by("a1", Some("lead"), false);
    let f = working(10);
    assert_eq!(
        decide(&queue(vec![lead.clone()]), &f),
        Decision::Deliver("a1".into())
    );
    assert_eq!(mid_turn_key(&lead, &f), Some(Submit::Enter));
    let urgent = sent_by("b2", Some("peer"), true);
    assert_eq!(
        decide(&queue(vec![urgent.clone()]), &f),
        Decision::Deliver("b2".into())
    );
    assert_eq!(mid_turn_key(&urgent, &f), Some(Submit::SendNow));
    // A peer's plain message, the operator's prompt, and a watch's wake
    // wait for the turn to finish.
    let watch = QueueItem {
        watch: Some("w1".into()),
        ..sent_by("d4", Some("lead"), false)
    };
    for other in [
        sent_by("c3", Some("peer"), false),
        sent_by("e5", None, true),
        watch,
        QueueItem {
            when: When::Idle,
            ..sent_by("f6", Some("lead"), false)
        },
    ] {
        waits(&decide(&queue(vec![other]), &f), "working");
    }
    // An agent that takes nothing mid-turn (a Haiku model on a CLI without
    // send-now): after its turn.
    let none = Facts {
        steering: Some(Steering {
            lead: Some("lead".into()),
            plain: None,
            urgent: None,
        }),
        ..working(10)
    };
    waits(&decide(&queue(vec![lead]), &none), "working");
}

#[test]
fn never_into_a_turn_while_compacting_or_someone_types() {
    let q = queue(vec![sent_by("a1", Some("lead"), false)]);
    let mut compacting = working(10);
    if let Some(s) = compacting.status.as_mut() {
        s.state = crate::status::State::Compacting;
    }
    waits(&decide(&q, &compacting), "compacting");
    let typing = Facts {
        typed_ago: Some(Duration::from_secs(1)),
        ..working(10)
    };
    waits(&decide(&q, &typing), "typed");
    let draft = Facts {
        draft: 3,
        ..working(10)
    };
    waits(&decide(&q, &draft), "never sent");
    let held = Facts {
        owner: Some("a review".into()),
        ..working(10)
    };
    waits(&decide(&q, &held), "a review");
}

#[test]
fn a_message_sent_into_a_turn_is_taken_up_when_the_agent_takes_a_prompt_in() {
    let mut q = queue(vec![sent_by("b2", Some("lead"), false)]);
    q.last_delivered_at = Some(at(15));
    q.mid_turn = true;
    // Working since before it, no prompt taken in since: the next waits.
    waits(&decide(&q, &working(10)), "take up");
    let taken = Facts {
        prompted: Some(at(16)),
        ..working(10)
    };
    assert_eq!(decide(&q, &taken), Decision::Deliver("b2".into()));
    // Its turn ended without taking it in: not taken up, whatever the
    // status did; past the ack timeout it is the lost one.
    let mut rest = facts(status(AgentStatus::Done, 18));
    waits(&decide(&q, &rest), "take up");
    rest.now = at(15) + chrono::Duration::from_std(ACK_TIMEOUT).unwrap();
    assert!(unacked(&q, &rest).is_some());
    rest.prompted = Some(at(17));
    assert_eq!(unacked(&q, &rest), None);
    assert_eq!(decide(&q, &rest), Decision::Deliver("b2".into()));
}

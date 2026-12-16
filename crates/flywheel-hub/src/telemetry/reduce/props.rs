use super::*;
use crate::telemetry::event::{Event, Outcome, What};
use std::collections::HashMap;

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

    fn pick<'a>(&mut self, from: &[&'a str]) -> &'a str {
        from[self.below(from.len())]
    }
}

struct Gen {
    rng: Seeded,
    n: u64,
    tools: Vec<(String, String, Option<String>)>,
    agents: Vec<String>,
    tasks: Vec<String>,
    conversation: u32,
}

impl Gen {
    fn agent(&mut self) -> Option<String> {
        (self.rng.below(3) == 0 && !self.agents.is_empty())
            .then(|| self.agents[self.rng.below(self.agents.len())].clone())
    }

    fn turn_started(&self) -> What {
        What::TurnStarted {
            title: format!("turn {}", self.n),
            relayed: false,
            from: None,
            fyi: false,
        }
    }

    fn what(&mut self) -> (Option<String>, What) {
        self.n += 1;
        let n = self.n;
        match self.rng.below(19) {
            0 => {
                let source = self
                    .rng
                    .pick(&["startup", "resume", "compact", "clear", ""]);
                if self.rng.below(3) == 0 {
                    self.conversation += 1;
                }
                let harness = self.rng.pick(&["claude", "claude", "codex"]);
                (
                    None,
                    What::SessionStarted {
                        harness: harness.into(),
                        conversation: Some(format!("c{}", self.conversation)),
                        model: None,
                        label: None,
                        dir: None,
                        links: None,
                        source: (!source.is_empty()).then(|| source.to_owned()),
                    },
                )
            }
            1 | 2 => (
                None,
                What::TurnStarted {
                    title: format!("turn {n}"),
                    relayed: self.rng.below(4) == 0,
                    from: None,
                    fyi: false,
                },
            ),
            3 | 4 => (
                None,
                What::TurnFinished {
                    ending: None,
                    quiet_for: None,
                },
            ),
            5 => (
                None,
                What::TurnFailed {
                    error: "boom".into(),
                    detail: None,
                },
            ),
            6..=8 => {
                let name = self.rng.pick(&["Bash", "Read", "Agent", "Task", "Edit"]);
                let id = format!("u{n}");
                let by = self.agent();
                let kind = SPAWNING
                    .contains(&name)
                    .then(|| self.rng.pick(&["Explore", "general", "Plan"]).to_owned());
                self.tools.push((id.clone(), name.to_owned(), by.clone()));
                (
                    by,
                    What::ToolStarted {
                        id,
                        name: name.to_owned(),
                        summary: Some(format!("call {n}")),
                        subagent: kind,
                    },
                )
            }
            9 | 10 if !self.tools.is_empty() => {
                let (id, name, by) = self.tools.remove(self.rng.below(self.tools.len()));
                let outcome = match self.rng.below(6) {
                    0 => Outcome::Error,
                    1 => Outcome::Interrupted,
                    2 => Outcome::Denied,
                    _ => Outcome::Ok,
                };
                (
                    by,
                    What::ToolFinished {
                        id,
                        name,
                        summary: None,
                        outcome,
                        duration_ms: None,
                        error: None,
                        tokens: None,
                    },
                )
            }
            11 | 12 => {
                let id = if self.agents.is_empty() || self.rng.below(3) == 0 {
                    let id = format!("s{n}");
                    self.agents.push(id.clone());
                    id
                } else {
                    self.agents[self.rng.below(self.agents.len())].clone()
                };
                let kind = (self.rng.below(2) == 0)
                    .then(|| self.rng.pick(&["Explore", "general", "Plan"]).to_owned());
                (None, What::SubagentStarted { id, kind })
            }
            13 | 14 if !self.agents.is_empty() => {
                let id = self.agents[self.rng.below(self.agents.len())].clone();
                (
                    None,
                    What::SubagentFinished {
                        id,
                        stopped: self.rng.below(3) == 0,
                    },
                )
            }
            16 | 17 => {
                let task = if self.tasks.is_empty() || self.rng.below(4) != 0 {
                    let task = format!("b{n}");
                    self.tasks.push(task.clone());
                    task
                } else {
                    self.tasks[self.rng.below(self.tasks.len())].clone()
                };
                let tool = self.rng.pick(&["Bash", "Monitor"]);
                (
                    self.agent(),
                    What::BackgroundStarted {
                        task,
                        tool: tool.to_owned(),
                        summary: Some(format!("cmd {n} &")),
                        timeout_ms: (tool == "Monitor").then_some(600_000),
                    },
                )
            }
            18 => {
                let task = if self.tasks.is_empty() || self.rng.below(5) == 0 {
                    format!("b{}", n + 1)
                } else {
                    self.tasks[self.rng.below(self.tasks.len())].clone()
                };
                (
                    None,
                    What::BackgroundFinished {
                        task,
                        status: self
                            .rng
                            .pick(&["completed", "failed", "killed", "stopped", "lost"])
                            .to_owned(),
                        queued: self.rng.below(2) == 0,
                    },
                )
            }
            15 => (
                None,
                What::SessionFinished {
                    reason: None,
                    by: None,
                },
            ),
            _ => (None, self.turn_started()),
        }
    }
}

type Settled = HashMap<(String, i64), (WorkStatus, Option<i64>)>;

fn check(state: &SessionState, settled: &mut Settled) {
    for item in &state.work {
        assert_eq!(
            item.status == WorkStatus::Active,
            item.finished.is_none(),
            "{} is {:?} with finished {:?}",
            item.id,
            item.status,
            item.finished
        );
        if let Some(finished) = item.finished {
            assert!(
                finished >= item.started,
                "{} ends before it starts",
                item.id
            );
        }
        let key = (item.id.clone(), item.started);
        if item.status == WorkStatus::Active {
            assert!(
                !settled.contains_key(&key),
                "{} came back to active after it ended {:?}",
                item.id,
                settled.get(&key)
            );
        } else {
            let now = (item.status, item.finished);
            let was = *settled.entry(key).or_insert(now);
            assert_eq!(was, now, "{} changed after it ended", item.id);
        }
        if item.source != WorkSource::Turn {
            let parent = item.parent.as_deref().expect("a subagent run has a parent");
            assert!(
                state.work.iter().any(|p| p.id == parent),
                "{} hangs off {parent}, which does not exist",
                item.id
            );
        }
    }
    let active_turns: Vec<&str> = state
        .work
        .iter()
        .filter(|i| i.source == WorkSource::Turn && i.status == WorkStatus::Active)
        .map(|i| i.id.as_str())
        .collect();
    assert!(
        active_turns.len() <= 1,
        "two turns run at once: {active_turns:?}"
    );
    assert_eq!(
        state.turn.as_deref(),
        active_turns.first().copied(),
        "the current turn and the active turn disagree"
    );
    let snapshot = state.snapshot();
    assert!(snapshot.subagents_active <= snapshot.subagents_total);
    let running: Vec<&str> = state
        .work
        .iter()
        .filter(|i| i.source != WorkSource::Turn && i.status == WorkStatus::Active)
        .map(|i| i.id.as_str())
        .collect();
    if matches!(snapshot.status.as_str(), "done" | "idle") {
        assert!(
            running.is_empty(),
            "{} while {running:?} still run",
            snapshot.status
        );
    }
    assert_eq!(snapshot.background as usize, running.len());
}

fn step_once(state: &mut SessionState, event: &mut Event, settled: &mut Settled) {
    if event.seq <= state.seq {
        return;
    }
    let restarted = match &event.what {
        What::SessionStarted { source, .. } => {
            new_process(source.as_deref()) && !state.ended && state.harness.is_some()
        }
        What::SessionFinished { .. } => true,
        _ => false,
    };
    state.apply(event);
    check(state, settled);
    if restarted {
        assert!(
            state.work.iter().all(|i| i.status != WorkStatus::Active),
            "a run outlives the process that ran it"
        );
        assert!(state.open.is_empty(), "a tool call outlives its process");
    }
    if let Some(work) = &event.work {
        assert!(
            state.work.iter().any(|i| &i.id == work),
            "the event names work {work} that does not exist"
        );
    }
}

#[test]
fn random_event_streams_keep_every_run_lifecycle_whole() {
    for seed in 1..=300u64 {
        let mut state = SessionState::new("h", "s");
        let mut generator = Gen {
            rng: Seeded(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1),
            n: 0,
            tools: Vec::new(),
            agents: Vec::new(),
            tasks: Vec::new(),
            conversation: 0,
        };
        let mut settled = Settled::new();
        let mut last: Option<Event> = None;
        let mut trail: Vec<String> = Vec::new();
        for step in 0..90i64 {
            let again = generator.rng.below(10) == 0;
            let mut event = match last.clone().filter(|_| again) {
                Some(again) => again,
                None => {
                    let (agent, what) = generator.what();
                    Event {
                        host: "h".into(),
                        session: "s".into(),
                        seq: step as u64 + 1,
                        ts: 1_000 + step * 10,
                        agent,
                        work: None,
                        item: None,
                        what,
                        moved: None,
                    }
                }
            };
            last = Some(event.clone());
            trail.push(format!("{:?} {:?}", event.agent, event.what));
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                step_once(&mut state, &mut event, &mut settled);
            }));
            if let Err(panic) = outcome {
                let why = panic
                    .downcast_ref::<String>()
                    .cloned()
                    .or_else(|| panic.downcast_ref::<&str>().map(|s| (*s).to_owned()))
                    .unwrap_or_default();
                panic!(
                    "seed {seed} step {step}: {why}\nevents:\n  {}",
                    trail.join("\n  ")
                );
            }
        }
    }
}

#[test]
fn a_new_conversation_closes_the_turn_it_cut_off_and_the_next_prompt_starts_its_own() {
    let mut state = SessionState::new("h", "s");
    let mut seq = 0;
    let mut feed = |state: &mut SessionState, what: What| {
        seq += 1;
        let mut event = Event {
            host: "h".into(),
            session: "s".into(),
            seq,
            ts: 1_000 + seq as i64 * 10,
            agent: None,
            work: None,
            item: None,
            what,
            moved: None,
        };
        state.apply(&mut event);
        event.work
    };
    let started = |conversation: &str, source: &str| What::SessionStarted {
        harness: "claude".into(),
        conversation: Some(conversation.into()),
        model: None,
        label: None,
        dir: None,
        links: None,
        source: Some(source.into()),
    };
    let prompt = |title: &str| What::TurnStarted {
        title: title.into(),
        relayed: false,
        from: None,
        fyi: false,
    };
    feed(&mut state, started("c1", "startup"));
    let cut = feed(&mut state, prompt("interrupted with Esc")).unwrap();
    feed(&mut state, started("c2", "clear"));
    assert_eq!(state.turn, None);
    let next = feed(&mut state, prompt("after /clear")).unwrap();
    assert_ne!(
        next, cut,
        "the prompt after /clear joined the turn it cut off"
    );
    feed(
        &mut state,
        What::TurnFinished {
            ending: None,
            quiet_for: None,
        },
    );
    let status = |id: &str| state.work.iter().find(|i| i.id == id).unwrap().status;
    assert_eq!(status(&cut), WorkStatus::Cancelled);
    assert_eq!(status(&next), WorkStatus::Done);
}

#[test]
fn a_status_line_arriving_out_of_order_never_switches_the_conversation() {
    let mut state = SessionState::new("h", "s");
    let mut seq = 0;
    let mut feed = |state: &mut SessionState, what: What| {
        seq += 1;
        let mut event = Event {
            host: "h".into(),
            session: "s".into(),
            seq,
            ts: 1_000 + seq as i64 * 10,
            agent: None,
            work: None,
            item: None,
            what,
            moved: None,
        };
        state.apply(&mut event);
        event.work
    };
    let started = |conversation: &str, source: Option<&str>| What::SessionStarted {
        harness: "claude".into(),
        conversation: Some(conversation.into()),
        model: Some("m".into()),
        label: None,
        dir: None,
        links: None,
        source: source.map(str::to_owned),
    };
    feed(&mut state, started("c1", Some("startup")));
    feed(&mut state, started("c2", Some("clear")));
    let live = feed(
        &mut state,
        What::TurnStarted {
            title: "after /clear".into(),
            relayed: false,
            from: None,
            fyi: false,
        },
    )
    .unwrap();
    feed(&mut state, started("c1", None));
    feed(&mut state, started("c2", None));
    assert_eq!(state.conversation.as_deref(), Some("c2"));
    assert_eq!(state.turn.as_deref(), Some(live.as_str()));
    let turn = state.work.iter().find(|i| i.id == live).unwrap();
    assert_eq!(
        turn.status,
        WorkStatus::Active,
        "a late status line cut the live turn"
    );
}

#[test]
fn a_codex_session_meta_for_a_new_thread_switches_the_conversation_and_ends_the_cut_turn() {
    let mut state = SessionState::new("h", "s");
    let mut seq = 0;
    let mut feed = |state: &mut SessionState, what: What| {
        seq += 1;
        let mut event = Event {
            host: "h".into(),
            session: "s".into(),
            seq,
            ts: 1_000 + seq as i64 * 10,
            agent: None,
            work: None,
            item: None,
            what,
            moved: None,
        };
        state.apply(&mut event);
        event.work
    };
    let meta = |thread: &str| What::SessionStarted {
        harness: "codex".into(),
        conversation: Some(thread.into()),
        model: None,
        label: None,
        dir: None,
        links: None,
        source: None,
    };
    feed(&mut state, meta("c1"));
    let cut = feed(
        &mut state,
        What::TurnStarted {
            title: "on the first thread".into(),
            relayed: false,
            from: None,
            fyi: false,
        },
    )
    .unwrap();
    feed(&mut state, meta("c2"));
    assert_eq!(state.conversation.as_deref(), Some("c2"));
    assert_eq!(state.turn, None);
    let turn = state.work.iter().find(|i| i.id == cut).unwrap();
    assert_eq!(turn.status, WorkStatus::Cancelled);
}

#[test]
fn a_background_command_holds_the_session_until_it_ends_or_its_deadline_passes() {
    let mut state = SessionState::new("h", "s");
    let mut seq = 0;
    let mut feed = |state: &mut SessionState, ts: i64, what: What| {
        seq += 1;
        let mut event = Event {
            host: "h".into(),
            session: "s".into(),
            seq,
            ts,
            agent: None,
            work: None,
            item: None,
            what,
            moved: None,
        };
        state.apply(&mut event);
        event.work
    };
    let prompt = |title: &str| What::TurnStarted {
        title: title.into(),
        relayed: false,
        from: None,
        fyi: false,
    };
    let stop = || What::TurnFinished {
        ending: None,
        quiet_for: None,
    };
    let started = |task: &str, timeout_ms: Option<u64>| What::BackgroundStarted {
        task: task.into(),
        tool: "Bash".into(),
        summary: Some("cargo test &".into()),
        timeout_ms,
    };
    let finished = |task: &str, status: &str, queued: bool| What::BackgroundFinished {
        task: task.into(),
        status: status.into(),
        queued,
    };
    feed(&mut state, 1_000, prompt("run the suite"));
    let shell = feed(&mut state, 1_100, started("b1", None)).unwrap();
    assert_eq!(shell, "b:b1");
    feed(&mut state, 1_200, stop());
    assert_eq!(state.status(), ("background", 1_200));
    assert_eq!(state.snapshot().shells, 1);
    feed(&mut state, 2_000, finished("b1", "completed", true));
    assert_eq!(
        state.status().0,
        "background",
        "a completion queued while idle waits for the turn that delivers it"
    );
    feed(&mut state, 2_010, prompt("(a background task finished)"));
    feed(&mut state, 2_011, finished("b1", "completed", false));
    feed(&mut state, 2_500, stop());
    assert_eq!(state.status().0, "done");

    feed(&mut state, 3_000, finished("b2", "completed", false));
    feed(&mut state, 3_100, prompt("late start"));
    assert_eq!(feed(&mut state, 3_200, started("b2", None)), None);
    feed(&mut state, 3_300, started("b3", Some(60_000)));
    feed(&mut state, 3_400, stop());
    assert_eq!(state.status().0, "background");
    assert!(state.overdue(3_300 + 60_000).is_empty());
    assert_eq!(state.overdue(3_300 + 120_000), vec!["b3".to_owned()]);
    feed(&mut state, 200_000, finished("b3", BACKGROUND_LOST, false));
    assert_eq!(state.status().0, "done");
    let status = |id: &str| state.work.iter().find(|i| i.id == id).unwrap().status;
    assert_eq!(status("b:b1"), WorkStatus::Done);
    assert_eq!(status("b:b3"), WorkStatus::Cancelled);
    assert!(state.work.iter().all(|i| i.id != "b:b2"));
}

#[test]
fn a_subagents_background_command_ends_with_the_subagent() {
    let mut state = SessionState::new("h", "s");
    let mut seq = 0;
    let mut feed = |state: &mut SessionState, ts: i64, agent: Option<&str>, what: What| {
        seq += 1;
        let mut event = Event {
            host: "h".into(),
            session: "s".into(),
            seq,
            ts,
            agent: agent.map(str::to_owned),
            work: None,
            item: None,
            what,
            moved: None,
        };
        state.apply(&mut event);
        event.work
    };
    feed(
        &mut state,
        1_000,
        None,
        What::TurnStarted {
            title: "plan".into(),
            relayed: false,
            from: None,
            fyi: false,
        },
    );
    feed(
        &mut state,
        1_100,
        None,
        What::SubagentStarted {
            id: "sub1".into(),
            kind: Some("Explore".into()),
        },
    );
    let shell = feed(
        &mut state,
        1_200,
        Some("sub1"),
        What::BackgroundStarted {
            task: "bj1".into(),
            tool: "Bash".into(),
            summary: Some("find /".into()),
            timeout_ms: None,
        },
    );
    assert_eq!(shell.as_deref(), Some("b:bj1"));
    assert_eq!(state.snapshot().shells, 1);
    feed(
        &mut state,
        5_000,
        None,
        What::SubagentFinished {
            id: "sub1".into(),
            stopped: false,
        },
    );
    feed(
        &mut state,
        5_100,
        None,
        What::TurnFinished {
            ending: None,
            quiet_for: None,
        },
    );
    assert_eq!(state.snapshot().shells, 0);
    assert_eq!(state.status().0, "done");
    assert!(state.overdue(5_000 + BACKGROUND_MAX_MS).is_empty());
    let item = state.work.iter().find(|i| i.id == "b:bj1").unwrap();
    assert_eq!(item.status, WorkStatus::Cancelled);
    assert_eq!(item.finished, Some(5_000));
}

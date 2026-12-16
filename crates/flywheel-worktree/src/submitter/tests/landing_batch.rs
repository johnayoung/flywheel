use super::*;
use flywheel_orchestrator::claims::{ClaimStore, InMemoryClaimStore, conflict_keys};
use flywheel_orchestrator::landing_queue::{LandingQueue, LandingTicket};
use std::collections::BTreeSet;

const LEASE_SECONDS: f64 = 600.0;
const CULPRIT_TOKEN: &str = "TOKEN-culprit-7c1e9a";

struct Fixture {
    dir: tempfile::TempDir,
    repo: PathBuf,
    store: Arc<InMemoryStore>,
    claims: Arc<InMemoryClaimStore>,
    log: Arc<Mutex<Vec<String>>>,
    s: GitWorktreeSubmitter,
}

struct Entry {
    id: String,
    tf: PathBuf,
    wt: PathBuf,
    graders: Vec<String>,
}

impl Entry {
    fn run(&self) -> String {
        format!("run-{}", self.id)
    }

    fn owner(&self) -> String {
        format!("w-{}", self.id)
    }

    fn request(&self) -> SubmitRequest {
        let runs: Vec<&str> = self.graders.iter().map(String::as_str).collect();
        let mut req = submit_req(&self.tf, &self.id, &self.wt, Status::Done, &runs);
        req.run_id = self.run();
        req
    }
}

fn fixture(tasks: &[&str], fail_rule: &[&str]) -> Fixture {
    let (dir, repo) = repo();
    let store = InMemoryStore::new();
    for task in tasks {
        let seed = DomainEvent::new(
            format!("run-{task}"),
            Utc::now(),
            DomainEventPayload::LifecycleInitialized(flywheel_core::events::LifecycleInitialized {
                task_id: (*task).into(),
                ..Default::default()
            }),
        );
        store.append_domain_event(&seed, 0).unwrap();
    }
    let store = Arc::new(store);
    let script = dir.path().join("verify.sh");
    fs::write(
        &script,
        format!(
            r#"log="$1"; shift
t=$(git rev-parse 'HEAD^{{tree}}')
m=$(ls -1 | grep '^m-' | tr '\n' ' ')
fail=0
if [ $# -gt 0 ]; then fail=1; for x in "$@"; do [ -f "$x" ] || fail=0; done; fi
if [ $fail = 1 ]; then echo "$t FAIL $m" >> "$log"; echo "{CULPRIT_TOKEN}"; exit 1; fi
echo "$t PASS $m" >> "$log"
"#
        ),
    )
    .unwrap();
    let mut verify = format!(
        "sh {} {}",
        script.display(),
        dir.path().join("verify.log").display()
    );
    for marker in fail_rule {
        verify.push(' ');
        verify.push_str(marker);
    }
    let mut s = submitter(&repo, Arc::clone(&store)).with_verify_command(verify);
    let lines: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&lines);
    s.log = Arc::new(move |m: &str| sink.lock().unwrap().push(m.to_owned()));
    Fixture {
        dir,
        repo,
        store,
        claims: Arc::new(InMemoryClaimStore::new()),
        log: lines,
        s,
    }
}

impl Fixture {
    fn task(&self, id: &str, graders: &[&str]) -> Entry {
        let tf = task_file(&self.repo, "01-phase", id, "true");
        let wt = self.s.prepare_worktree(&sandbox_req(&tf, id)).unwrap();
        commit(&wt, &format!("m-{id}"), id, &format!("feat: {id}"));
        self.claims
            .acquire_claim(
                id,
                &format!("w-{id}"),
                Utc::now() - chrono::Duration::seconds(120),
                LEASE_SECONDS,
                &conflict_keys::<_, String>([]),
            )
            .unwrap()
            .expect("claim acquired");
        Entry {
            id: id.to_owned(),
            tf,
            wt,
            graders: graders.iter().map(|g| (*g).to_owned()).collect(),
        }
    }

    fn queue(&self) -> LandingQueue {
        LandingQueue::beside_lock(&self.s.lock_path)
    }

    fn ticket(&self, owner: &str) -> LandingTicket {
        let claims: Arc<dyn ClaimStore> = Arc::clone(&self.claims) as Arc<dyn ClaimStore>;
        LandingTicket::new(owner, claims, Arc::new(Utc::now))
    }

    fn land_all(&self, entries: &[Entry]) -> SubmitOutcome {
        let (last, earlier) = entries.split_last().unwrap();
        let start = Utc::now() - chrono::Duration::seconds(60);
        for (i, entry) in earlier.iter().enumerate() {
            let at = start + chrono::Duration::milliseconds(i64::try_from(i).unwrap() * 10);
            self.queue()
                .enqueue(&entry.request(), &entry.owner(), at)
                .unwrap();
        }
        let outcome = self
            .s
            .submit(&last.request().queued_by(self.ticket(&last.owner())));
        assert!(
            self.queue().entries().unwrap().is_empty(),
            "every entry settled"
        );
        outcome
    }

    fn park_first_verify(&mut self) -> (PathBuf, PathBuf, PathBuf) {
        let started = self.dir.path().join("verify-started.fifo");
        let release = self.dir.path().join("verify-release.fifo");
        let once = self.dir.path().join("verify-parked-once");
        for fifo in [&started, &release] {
            let made = std::process::Command::new("mkfifo")
                .arg(fifo)
                .status()
                .unwrap();
            assert!(made.success(), "mkfifo {}", fifo.display());
        }
        self.s.verify_command = Some(format!(
            "if [ ! -e {once} ]; then : > {once}; echo verifying > {started}; cat {release} > /dev/null; fi",
            once = once.display(),
            started = started.display(),
            release = release.display()
        ));
        (started, release, once)
    }

    fn landed(&self, entry: &Entry) -> Vec<Landed> {
        self.store
            .list_domain_events(&entry.run())
            .unwrap()
            .into_iter()
            .filter_map(|e| match e.payload {
                DomainEventPayload::Landed(l) => Some(l),
                _ => None,
            })
            .collect()
    }

    fn one_landed(&self, entry: &Entry) -> (Landed, LandedBatch) {
        let lands = self.landed(entry);
        assert_eq!(lands.len(), 1, "{} landed once: {lands:?}", entry.id);
        assert!(self.parked(entry).is_empty(), "{} never parked", entry.id);
        let batch = lands[0].batch.clone().expect("every Landed has a batch");
        (lands[0].clone(), batch)
    }

    fn parked(&self, entry: &Entry) -> Vec<LandingParked> {
        self.store
            .list_domain_events(&entry.run())
            .unwrap()
            .into_iter()
            .filter_map(|e| match e.payload {
                DomainEventPayload::LandingParked(p) => Some(p),
                _ => None,
            })
            .collect()
    }

    fn verifies(&self) -> Vec<(String, bool, BTreeSet<String>)> {
        let mut out: Vec<(String, bool, BTreeSet<String>)> = Vec::new();
        for run in self.verify_runs() {
            if let Some(last) = out.last()
                && !last.1
                && last.0 == run.0
            {
                out.pop();
            }
            out.push(run);
        }
        out
    }

    fn verify_runs(&self) -> Vec<(String, bool, BTreeSet<String>)> {
        let raw = fs::read_to_string(self.dir.path().join("verify.log")).unwrap_or_default();
        raw.lines()
            .map(|line| {
                let mut parts = line.split_whitespace();
                let tree = parts.next().unwrap().to_owned();
                let passed = parts.next().unwrap() == "PASS";
                (tree, passed, parts.map(str::to_owned).collect())
            })
            .collect()
    }

    fn base_trees(&self) -> Vec<String> {
        let shas = git_ok(&self.repo, &["log", "-g", "--format=%H", "main"]);
        let mut shas: Vec<&str> = shas.lines().collect();
        shas.pop();
        shas.iter()
            .map(|sha| rev(&self.repo, &format!("{sha}^{{tree}}")))
            .collect()
    }

    fn assert_base_trees_verified(&self) {
        let passing: BTreeSet<String> = self
            .verifies()
            .into_iter()
            .filter(|(_, passed, _)| *passed)
            .map(|(tree, _, _)| tree)
            .collect();
        let trees = self.base_trees();
        assert!(!trees.is_empty(), "the base advanced");
        for tree in trees {
            assert!(
                passing.contains(&tree),
                "base tree {tree} was never seen by a passing standing verify ({passing:?})"
            );
        }
    }

    fn base_tree_has(&self, tree: &str, marker: &str) -> bool {
        !git_ok(&self.repo, &["ls-tree", "--name-only", tree, marker]).is_empty()
    }

    fn settled_order(&self) -> Vec<String> {
        self.log
            .lock()
            .unwrap()
            .iter()
            .filter_map(|l| l.strip_prefix("landing queue: settled "))
            .map(|l| l.split_whitespace().next().unwrap().to_owned())
            .collect()
    }
}

fn markers(ids: &[&str]) -> BTreeSet<String> {
    ids.iter().map(|id| format!("m-{id}")).collect()
}

#[test]
fn landing_batch_six_queued_entries_land_through_two_verifies_in_queued_at_order() {
    let ids = ["a", "b", "c", "d", "e", "f"];
    let fx = fixture(&ids, &[]);
    let entries: Vec<Entry> = ids.iter().map(|id| fx.task(id, &["true"])).collect();
    let before = rev(&fx.repo, "main");

    let outcome = fx.land_all(&entries);

    let after = rev(&fx.repo, "main");
    assert_eq!(
        outcome,
        SubmitOutcome::landed(LANDING_STRATEGY_MERGE, after.clone())
    );
    let verifies = fx.verifies();
    assert_eq!(verifies.len(), 2, "{verifies:?}");
    assert!(verifies.iter().all(|(_, passed, _)| *passed));
    assert_eq!(verifies[0].2, markers(&["a", "b", "c", "d"]));
    assert_eq!(verifies[1].2, markers(&ids));
    let batches: Vec<LandedBatch> = entries.iter().map(|e| fx.one_landed(e).1).collect();
    for (i, batch) in batches[..4].iter().enumerate() {
        assert_eq!(batch.id, batches[0].id);
        assert_eq!(
            (batch.index, batch.size),
            (u32::try_from(i).unwrap() + 1, 4)
        );
    }
    for (i, batch) in batches[4..].iter().enumerate() {
        assert_eq!(batch.id, batches[4].id);
        assert_eq!(
            (batch.index, batch.size),
            (u32::try_from(i).unwrap() + 1, 2)
        );
    }
    assert_ne!(batches[0].id, batches[4].id);
    assert_eq!(fx.one_landed(&entries[0]).0.rung, RUNG_FAST_FORWARD);
    assert!(
        entries[1..]
            .iter()
            .all(|e| fx.one_landed(e).0.rung == RUNG_REBASE)
    );
    assert_eq!(fx.base_trees().len(), 2);
    fx.assert_base_trees_verified();
    assert_eq!(
        range_shas(&fx.repo, &format!("{before}..{after}"))
            .iter()
            .map(|sha| trailer_value(&fx.repo, sha, "Flywheel-Task"))
            .collect::<Vec<_>>(),
        ids
    );
    for (entry, (landed, _)) in entries.iter().map(|e| (e, fx.one_landed(e))) {
        assert!(is_ancestor(&fx.repo, &landed.landed_ref, &after));
        assert!(!entry.wt.exists());
        assert!(!branch_exists(
            &fx.repo,
            &format!("flywheel/01-phase/{}", entry.id)
        ));
    }
    assert_eq!(fx.settled_order(), ids);
}

#[test]
fn landing_batch_keeps_each_tasks_commits_unsquashed_in_queue_order_with_their_own_trailers() {
    let ids = ["p", "q", "r"];
    let fx = fixture(&ids, &[]);
    let entries: Vec<Entry> = ids
        .iter()
        .map(|id| {
            let entry = fx.task(id, &["true"]);
            commit(
                &entry.wt,
                &format!("{id}-2.txt"),
                "2",
                &format!("feat: {id} two"),
            );
            entry
        })
        .collect();
    let before = rev(&fx.repo, "main");

    fx.land_all(&entries);

    let after = rev(&fx.repo, "main");
    let first_parent = git_ok(
        &fx.repo,
        &[
            "rev-list",
            "--first-parent",
            "--reverse",
            &format!("{before}..{after}"),
        ],
    );
    let stamped: Vec<(String, String, String)> = first_parent
        .lines()
        .map(|sha| {
            (
                trailer_value(&fx.repo, sha, "Flywheel-Task"),
                trailer_value(&fx.repo, sha, "Flywheel-Run"),
                git_ok(&fx.repo, &["show", "-s", "--format=%s", sha]),
            )
        })
        .collect();
    let mut expected = Vec::new();
    for id in ids {
        expected.push((id.to_owned(), format!("run-{id}"), format!("feat: {id}")));
        expected.push((
            id.to_owned(),
            format!("run-{id}"),
            format!("feat: {id} two"),
        ));
    }
    assert_eq!(
        stamped, expected,
        "unsquashed, in queue order, own trailers"
    );
    for sha in first_parent.lines() {
        assert_eq!(
            trailer_value(&fx.repo, sha, "Flywheel-Phase"),
            "01-phase",
            "{sha}"
        );
    }
    let batch_ids: BTreeSet<String> = entries.iter().map(|e| fx.one_landed(e).1.id).collect();
    assert_eq!(batch_ids.len(), 1);
    assert_eq!(fx.verifies().len(), 1);
    fx.assert_base_trees_verified();
}

#[test]
fn landing_batch_grader_failure_at_a_stacked_position_defers_the_entry_and_the_rest_land_as_size_2()
{
    let ids = ["a", "c", "d"];
    let fx = fixture(&ids, &[]);
    let c_grader = "test ! -f m-a";
    let a = fx.task("a", &["true"]);
    let c = fx.task("c", &[c_grader]);
    let d = fx.task("d", &["true"]);
    let c_tip = rev(&c.wt, "HEAD");

    fx.land_all(&[a, c, d]);
    let (a, c, d) = (fx.task_ref("a"), fx.task_ref("c"), fx.task_ref("d"));

    let (_, ba) = fx.one_landed(&a);
    let (_, bd) = fx.one_landed(&d);
    assert_eq!(ba.id, bd.id);
    assert_eq!((ba.index, ba.size, bd.index, bd.size), (1, 2, 2, 2));
    assert!(fx.landed(&c).is_empty());
    let parks = fx.parked(&c);
    assert_eq!(parks.len(), 1);
    assert_eq!(parks[0].park_kind, PARK_KIND_DIVERGENT_BASE);
    assert_eq!(parks[0].receipts.len(), 1);
    assert_eq!(parks[0].receipts[0].grader_name.as_deref(), Some(c_grader));
    assert!(!parks[0].receipts[0].passed);
    assert_eq!(fx.settled_order(), ["a", "d", "c"]);
    let verifies = fx.verifies();
    assert_eq!(verifies.len(), 1, "{verifies:?}");
    assert_eq!(verifies[0].2, markers(&["a", "d"]));
    assert!(!is_ancestor(&fx.repo, &c_tip, "main"));
    fx.assert_base_trees_verified();
}

#[test]
fn landing_batch_failed_tip_lands_the_others_parks_only_the_culprit_with_n_plus_1_verifies() {
    let ids = ["a", "b", "c"];
    let fx = fixture(&ids, &["m-b"]);
    let entries: Vec<Entry> = ids.iter().map(|id| fx.task(id, &["true"])).collect();

    fx.land_all(&entries);

    let verifies = fx.verifies();
    assert_eq!(verifies.len(), 4, "{verifies:?}");
    let runs = fx.verify_runs();
    assert_eq!(runs.len(), 6, "{runs:?}");
    assert_eq!((runs[0].0 == runs[1].0, runs[1].1), (true, false));
    assert!(!verifies[0].1);
    assert_eq!(verifies[0].2, markers(&ids));
    assert_eq!(
        verifies[1..]
            .iter()
            .map(|(_, p, m)| (*p, m.clone()))
            .collect::<Vec<_>>(),
        vec![
            (true, markers(&["a"])),
            (false, markers(&["a", "b"])),
            (true, markers(&["a", "c"])),
        ]
    );
    let (_, ba) = fx.one_landed(&entries[0]);
    let (_, bc) = fx.one_landed(&entries[2]);
    assert_eq!((ba.size, bc.size), (1, 1));
    assert_ne!(ba.id, bc.id);
    let b = &entries[1];
    assert!(fx.landed(b).is_empty());
    let parks = fx.parked(b);
    assert_eq!(parks.len(), 1);
    assert_eq!(parks[0].park_kind, PARK_KIND_STANDING_VERIFY);
    assert!(
        parks[0]
            .receipts
            .iter()
            .any(|r| !r.passed && r.output_excerpt.contains(CULPRIT_TOKEN)),
        "{:?}",
        parks[0].receipts
    );
    for tree in fx.base_trees() {
        assert!(
            !fx.base_tree_has(&tree, "m-b"),
            "{tree} carries the culprit"
        );
    }
    fx.assert_base_trees_verified();
    assert_eq!(fx.settled_order(), ids);
    assert!(b.wt.join("m-b").exists());
}

#[test]
fn landing_batch_pair_interaction_lands_the_first_and_parks_the_second() {
    let ids = ["a", "b"];
    let fx = fixture(&ids, &["m-a", "m-b"]);
    let entries: Vec<Entry> = ids.iter().map(|id| fx.task(id, &["true"])).collect();

    fx.land_all(&entries);

    let (_, ba) = fx.one_landed(&entries[0]);
    assert_eq!(ba.size, 1);
    assert!(fx.landed(&entries[1]).is_empty());
    let parks = fx.parked(&entries[1]);
    assert_eq!(parks.len(), 1);
    assert_eq!(parks[0].park_kind, PARK_KIND_STANDING_VERIFY);
    assert_eq!(fx.verifies().len(), 3);
    for tree in fx.base_trees() {
        assert!(
            !(fx.base_tree_has(&tree, "m-a") && fx.base_tree_has(&tree, "m-b")),
            "{tree} carries both markers"
        );
    }
    fx.assert_base_trees_verified();
}

#[test]
fn landing_batch_non_rebasable_entry_settles_after_the_batch_through_the_ladder() {
    let ids = ["x", "y", "z"];
    let fx = fixture(&ids, &[]);
    let x = fx.task("x", &["true"]);
    commit(&x.wt, "file.txt", "line1-x\n", "feat: x edits file.txt");
    let y = fx.task("y", &["true"]);
    merge_bearing_branch(&y.wt);
    let z = fx.task("z", &["true"]);

    fx.land_all(&[x, y, z]);
    let (x, y, z) = (fx.task_ref("x"), fx.task_ref("y"), fx.task_ref("z"));

    let (_, bx) = fx.one_landed(&x);
    let (_, bz) = fx.one_landed(&z);
    assert_eq!(bx.id, bz.id);
    assert_eq!((bx.index, bx.size, bz.index, bz.size), (1, 2, 2, 2));
    assert_eq!(fx.settled_order(), ["x", "z", "y"]);
    let (ly, by) = fx.one_landed(&y);
    assert_eq!(ly.rung, RUNG_MERGE_FALLBACK);
    assert_eq!(by.size, 1);
    assert_ne!(by.id, bx.id);
    let main = rev(&fx.repo, "main");
    assert!(fx.base_tree_has(&main, "m-y"));
    fx.assert_base_trees_verified();
}

#[test]
fn landing_batch_every_base_tree_equals_a_passing_verify_tree_across_batches_and_fallbacks() {
    let ids = ["a", "b", "c", "d", "e", "f", "g"];
    let fx = fixture(&ids, &["m-e"]);
    let entries: Vec<Entry> = ids.iter().map(|id| fx.task(id, &["true"])).collect();

    fx.land_all(&entries);

    assert_eq!(fx.verifies().len(), 1 + 1 + 3);
    for id in ["a", "b", "c", "d", "f", "g"] {
        let entry = entries.iter().find(|e| e.id == id).unwrap();
        fx.one_landed(entry);
    }
    assert_eq!(
        fx.parked(&entries[4])[0].park_kind,
        PARK_KIND_STANDING_VERIFY
    );
    assert_eq!(fx.base_trees().len(), 3);
    fx.assert_base_trees_verified();
    for tree in fx.base_trees() {
        assert!(!fx.base_tree_has(&tree, "m-e"));
    }
}

#[test]
fn landing_batch_lone_entry_lands_at_todays_rung_with_one_verify_and_size_1() {
    let fx = fixture(&["a"], &[]);
    let a = fx.task("a", &["test -f peer.txt"]);
    commit(&fx.repo, "peer.txt", "advanced", "base moves on");

    let outcome = fx.land_all(std::slice::from_ref(&a));

    assert!(outcome.is_landed(), "{outcome:?}");
    let (landed, batch) = fx.one_landed(&a);
    assert_eq!(landed.rung, RUNG_REBASE);
    assert_eq!((batch.index, batch.size), (1, 1));
    assert_eq!(fx.verifies().len(), 1);
    assert!(
        !fx.log
            .lock()
            .unwrap()
            .iter()
            .any(|l| l.starts_with("landing batch")),
        "a lone entry never stacks"
    );
}

impl Fixture {
    fn task_ref(&self, id: &str) -> Entry {
        Entry {
            id: id.to_owned(),
            tf: PathBuf::new(),
            wt: self.s.worktree(id),
            graders: Vec::new(),
        }
    }
}

#[test]
fn landing_batch_never_lands_an_entry_whose_owner_lost_its_claim_during_the_standing_verify() {
    let ids = ["a", "b"];
    let mut fx = fixture(&ids, &[]);
    let entries: Vec<Entry> = ids.iter().map(|id| fx.task(id, &["true"])).collect();
    let (started, release, once) = fx.park_first_verify();
    let a_lease = fx.claims.load_claim("a").unwrap().unwrap();
    let thief_claims = Arc::clone(&fx.claims);
    let thief = std::thread::spawn(move || {
        let signal = fs::read_to_string(&started).unwrap();
        assert_eq!(signal.trim(), "verifying");
        let stolen = thief_claims
            .acquire_claim(
                "a",
                "w-thief",
                a_lease.lease_expires_at + chrono::Duration::seconds(1),
                LEASE_SECONDS,
                &conflict_keys::<_, String>([]),
            )
            .unwrap()
            .expect("w-a's lapsed lease is taken over while the batch verifies");
        fs::write(release, "go\n").unwrap();
        stolen
    });

    fx.land_all(&entries);
    assert!(
        once.exists(),
        "the batch never reached its standing verify; the interleaving did not run"
    );
    let stolen = thief.join().unwrap();

    assert_eq!(
        fx.claims.load_claim("a").unwrap(),
        Some(stolen.clone()),
        "w-thief holds task a after the takeover"
    );
    let lost_owner_lands = fx.landed(&entries[0]);
    assert!(
        lost_owner_lands.is_empty(),
        "PROMISE VIOLATED: worker {} lost its claim on task a during the batch's standing verify \
         (taken over by {} at version {}), yet its run {} landed: {lost_owner_lands:?}",
        entries[0].owner(),
        stolen.worker_id,
        stolen.version,
        entries[0].run()
    );
}

#[test]
fn landing_batch_never_lands_an_entry_whose_owner_gave_up_waiting_for_the_merge_lock() {
    // SAFETY: only this test sets FLYWHEEL_MERGE_LOCK_WAIT; it bounds w-a's lock wait at 2s.
    unsafe { std::env::set_var("FLYWHEEL_MERGE_LOCK_WAIT", "2") };
    let ids = ["a", "b"];
    let mut fx = fixture(&ids, &[]);
    let entries: Vec<Entry> = ids.iter().map(|id| fx.task(id, &["true"])).collect();
    let (started, release, once) = fx.park_first_verify();
    let (enqueued_tx, enqueued_rx) = std::sync::mpsc::channel::<()>();
    let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
    let gate = Mutex::new((enqueued_tx, go_rx));
    let sink = Arc::clone(&fx.log);
    let a_queued = format!("a queued for landing (run {}", entries[0].run());
    fx.s.log = Arc::new(move |m: &str| {
        sink.lock().unwrap().push(m.to_owned());
        if m.starts_with(&a_queued) {
            let gate = gate.lock().unwrap();
            gate.0.send(()).unwrap();
            gate.1.recv().unwrap();
        }
    });
    let fx = fx;
    let queue = fx.queue();

    let (a_outcome, b_outcome, a_entry_after_timeout, a_claim_released) =
        std::thread::scope(|scope| {
            let (a_done_tx, a_done_rx) = std::sync::mpsc::channel::<SubmitOutcome>();
            let a_req = entries[0]
                .request()
                .queued_by(fx.ticket(&entries[0].owner()));
            let s = &fx.s;
            scope.spawn(move || {
                a_done_tx.send(s.submit(&a_req)).unwrap();
            });
            enqueued_rx.recv().unwrap();

            let (started, release, queue, entries, fx) =
                (&started, &release, &queue, &entries, &fx);
            let watcher = scope.spawn(move || {
                let signal = fs::read_to_string(started).unwrap();
                go_tx.send(()).unwrap();
                let a_outcome = a_done_rx.recv().unwrap();
                let a_entry_after_timeout = queue
                    .entries()
                    .unwrap()
                    .into_iter()
                    .find(|e| e.run_id == entries[0].run());
                let a_claim = fx.claims.load_claim("a").unwrap().unwrap();
                fx.claims.release_claim(&a_claim, Some(Utc::now())).unwrap();
                let a_claim_released = fx.claims.load_claim("a").unwrap().is_none();
                if signal.trim() == "verifying" {
                    fs::write(release, "go\n").unwrap();
                }
                (a_outcome, a_entry_after_timeout, a_claim_released)
            });

            let b_outcome = fx.s.submit(
                &entries[1]
                    .request()
                    .queued_by(fx.ticket(&entries[1].owner())),
            );
            if !once.exists() {
                fs::write(started, "never-verified\n").unwrap();
            }
            let (a_outcome, a_entry_after_timeout, a_claim_released) = watcher.join().unwrap();
            (
                a_outcome,
                b_outcome,
                a_entry_after_timeout,
                a_claim_released,
            )
        });

    let log = fx.log.lock().unwrap().clone();
    assert!(
        once.exists(),
        "the batch never reached its standing verify; the interleaving did not run: {log:#?}"
    );
    let SubmitOutcome::Parked { park_kind, detail } = &a_outcome else {
        panic!("w-a's submit gives up on the merge lock and parks: {a_outcome:?}\n{log:#?}");
    };
    assert_eq!(park_kind, PARK_KIND_SUBMIT_ERROR, "{detail}");
    assert!(
        detail.contains("waited 2s for the merge lock"),
        "w-a's submit failed on the bounded merge lock wait: {detail}"
    );
    assert!(
        a_entry_after_timeout.is_some(),
        "w-a's queue entry is still queued after its submit gave up"
    );
    assert!(a_claim_released, "w-a released its claim on task a");
    assert!(
        matches!(b_outcome, SubmitOutcome::Landed { .. }),
        "w-b's own run lands: {b_outcome:?}"
    );

    let parked = fx.parked(&entries[0]);
    let lost_owner_lands = fx.landed(&entries[0]);
    assert!(
        lost_owner_lands.is_empty(),
        "PROMISE VIOLATED: worker {} gave up waiting for the merge lock (submit parked as \
         {park_kind}: {detail}) and released its claim on task a while w-b's batch verified, yet \
         its run {} landed afterwards: landed {lost_owner_lands:?}; parked {parked:?}",
        entries[0].owner(),
        entries[0].run()
    );
}

------------------------------- MODULE Claims -------------------------------
(***************************************************************************)
(* Task claim / lease / landing protocol of flywheel, as the code does it  *)
(* at the sync commit named in .claude/skills/verify-claims-model.         *)
(*                                                                         *)
(* One model step = one atomic step in the code (one claim-store           *)
(* transaction, one lifecycle append under optimistic concurrency, one     *)
(* git ref update, one queue-file write).  Every action cites the code.    *)
(* Paths below:                                                            *)
(*   orch  = crates/flywheel-orchestrator/src                              *)
(*   wt    = crates/flywheel-worktree/src                                  *)
(*   core  = crates/flywheel-core/src                                      *)
(*                                                                         *)
(* Time is a bounded logical clock.  A process may stall between any two  *)
(* of its steps for any number of Ticks: nothing forces a step to happen,  *)
(* and the heartbeat thread is its own action that may also not fire.     *)
(***************************************************************************)
EXTENDS Naturals, FiniteSets, TLC

CONSTANTS
    Workers,            \* worker processes (fw worker / pool members), stable ids
    Sweepers,           \* lease-sweep loops, each under its own "<wid>-sweeper" id
    Tasks,
    NoOne, NoTask,
    Overlap,            \* TRUE: every task declares the same conflict key
    Lease,              \* lease length in ticks
    MaxTime, MaxVer, MaxAcq, MaxRuns, MaxCrashes,
    \* Fidelity switches: TRUE is the code.  FALSE builds a broken variant.
    PostClaimRecheck,   \* orch/orchestrate/mod.rs:965-978 task_state re-read after acquire
    ConfirmBeforeLand,  \* orch/orchestrate/drive.rs:314,365 and redrive.rs:227 guard.confirm()
    AcquireHonorsLease, \* orch/claims.rs:727-729 lease_expires_at <= now || same worker
    ConflictCheck,      \* orch/claims.rs:733-737 has_conflicting_live_claim
    DrainChecksOwner,   \* wt/submitter/batch.rs:46,63 entry_is_landable_by_us
    \* Scenario assumption (not a code switch): when TRUE, the clock only
    \* advances while every live holder's lease stays live, i.e. a running
    \* worker's heartbeat never misses (no stalls, no store errors).
    HeartbeatNeverMisses

Procs == Workers \cup Sweepers
Keys(t) == IF Overlap THEN {"k"} ELSE {t}
Overlaps(t1, t2) == t1 # t2 /\ Keys(t1) \cap Keys(t2) # {}

NoClaim == [h |-> NoOne, exp |-> 0, ver |-> 0, keys |-> {}, aid |-> 0]
NoRun   == [task |-> NoTask, st |-> "none", lv |-> 0]
NoEntry == [task |-> NoTask, run |-> 0, owner |-> NoOne, aid |-> 0]

VARIABLES
    now,        \* logical clock
    claim,      \* task_claims row per task (h = NoOne: no row)
    runs,       \* lifecycles: run id -> [task, status, OCC version]
    nRuns,
    landed,     \* run ids whose commits reached the landing base
    parked,     \* run ids with a LandingParked record
    queue,      \* landing-queue entry files (orch/landing_queue.rs QueueEntry)
    lock,       \* merge lock holder (wt/submitter.rs merge_lock, flock)
    pc, tk, rn, \* per process: program counter, task, run
    tok,        \* claim version the process holds (TaskClaim.version)
    aid,        \* ghost: which acquisition the process holds
    nextAid,    \* ghost: acquisition counter (bounds the model)
    lv,         \* lifecycle version the worker's run expects (OCC)
    hb, lost,   \* ClaimHeartbeat thread alive / lost flag
    drained,    \* entries drained by the lock holder, not yet landed
    cur,        \* entry landed, not yet settled
    crashes,
    badStart,   \* ghost: an agent run started on a task with a DONE run
    badLand,    \* ghost: reasons commits landed without their owner's live, same claim
    concurrent  \* ghost: pairs of overlapping runs whose edit windows overlapped

vars == <<now, claim, runs, nRuns, landed, parked, queue, lock, pc, tk, rn, tok,
          aid, nextAid, lv, hb, lost, drained, cur, crashes, badStart, badLand,
          concurrent>>

RunIds == 1..MaxRuns
RunsOf(t) == {r \in 1..nRuns : runs[r].task = t}
TaskDone(t) == \E r \in RunsOf(t) : runs[r].st = "done"
Latest(t) == CHOOSE r \in RunsOf(t) : \A r2 \in RunsOf(t) : r2 <= r

\* orch/rollup.rs:118-135 classify_lifecycles; any DONE lifecycle makes the task done
State(t) ==
    IF TaskDone(t) THEN "done"
    ELSE IF RunsOf(t) = {} THEN "fresh"
    ELSE IF runs[Latest(t)].st = "interrupted" THEN "interrupted"
    ELSE "inprogress"

\* orch/work_graph.rs:6,354 ELIGIBLE_STATE_VALUES = fresh, retryable, interrupted
Eligible(t) == State(t) \in {"fresh", "interrupted"}
ResumeRun(t) == IF State(t) = "interrupted" THEN Latest(t) ELSE 0

Live(t) == claim[t].h # NoOne /\ claim[t].exp > now

\* ---- ClaimStore contract (InMemory claims.rs:717-853, Sqlite 1838-2056,
\* ---- Postgres claims_postgres.rs:766-980; all serialize acquire).
Free(t, p) == ~AcquireHonorsLease \/ claim[t].h = NoOne
              \/ claim[t].exp <= now \/ claim[t].h = p
Blocked(t, ks) == ConflictCheck /\ ks # {}
                  /\ \E t2 \in Tasks \ {t} : Live(t2) /\ claim[t2].keys \cap ks # {}
\* version 1 on insert, +1 on update (claims.rs:739, 1871-1874)
NewVer(t) == IF claim[t].h = NoOne THEN 1 ELSE claim[t].ver + 1
CanAcquire(t, p, ks) == Free(t, p) /\ ~Blocked(t, ks)
                        /\ NewVer(t) <= MaxVer /\ nextAid < MaxAcq

DoAcquire(p, t, ks) ==
    /\ claim' = [claim EXCEPT ![t] = [h |-> p, exp |-> now + Lease,
                    ver |-> NewVer(t), keys |-> ks, aid |-> nextAid + 1]]
    /\ tok' = [tok EXCEPT ![p] = NewVer(t)]
    /\ aid' = [aid EXCEPT ![p] = nextAid + 1]
    /\ nextAid' = nextAid + 1

Matches(t, p) == claim[t].h = p /\ claim[t].ver = tok[p]

\* release_claim: delete only when (version, worker) match (claims.rs:689-701, 804-821)
ReleaseClaim(p) ==
    claim' = IF tk[p] # NoTask /\ Matches(tk[p], p)
             THEN [claim EXCEPT ![tk[p]] = NoClaim] ELSE claim

\* renew_claim: (version, worker) must match; expiry is NOT checked (claims.rs:767-802)
CanRenew(p) == Matches(tk[p], p) /\ claim[tk[p]].ver + 1 <= MaxVer
DoRenew(p) ==
    /\ claim' = [claim EXCEPT ![tk[p]].ver = @ + 1, ![tk[p]].exp = now + Lease]
    /\ tok' = [tok EXCEPT ![p] = @ + 1]

\* ---- ghost: runs inside an edit-to-land window -----------------------
DrivePCs == {"running", "ran", "gating", "confirmed"}
OpenRuns == ({rn[w] : w \in {x \in Workers : pc[x] \in DrivePCs}}
             \cup {e.run : e \in queue}) \ (landed \cup parked)
NewPairs(r, t) == {{r, r2} : r2 \in {x \in OpenRuns : x # r /\ Overlaps(runs[x].task, t)}}

OwnerHolds(t, owner, a) == claim[t].h = owner /\ claim[t].exp > now /\ claim[t].aid = a
\* "stale": owner_is_live would say yes (same worker id, unexpired) but the
\* claim is a later acquisition than the one the work was confirmed under.
BadLand(t, owner, a) ==
    IF OwnerHolds(t, owner, a) THEN {}
    ELSE IF claim[t].h = owner /\ claim[t].exp > now THEN {"stale"}
    ELSE {"lost"}

Idle(p) == pc' = [pc EXCEPT ![p] = IF p \in Sweepers THEN "s_idle" ELSE "idle"]

Init ==
    /\ now = 0
    /\ claim = [t \in Tasks |-> NoClaim]
    /\ runs = [r \in RunIds |-> NoRun]
    /\ nRuns = 0
    /\ landed = {} /\ parked = {} /\ queue = {} /\ lock = NoOne
    /\ pc = [p \in Procs |-> IF p \in Sweepers THEN "s_idle" ELSE "idle"]
    /\ tk = [p \in Procs |-> NoTask]
    /\ rn = [p \in Procs |-> 0]
    /\ tok = [p \in Procs |-> 0]
    /\ aid = [p \in Procs |-> 0]
    /\ nextAid = 0
    /\ lv = [p \in Procs |-> 0]
    /\ hb = [p \in Procs |-> FALSE]
    /\ lost = [p \in Procs |-> FALSE]
    /\ drained = [p \in Procs |-> {}]
    /\ cur = [p \in Procs |-> NoEntry]
    /\ crashes = 0
    /\ badStart = FALSE /\ badLand = {}
    /\ concurrent = {}

\* ===================== fresh / resume dispatch =========================

\* orch/orchestrate/mod.rs:927-930 pick from graph.ready_set over the pass's
\* snapshot rows (mod.rs:456 status_rows_for_items).  The snapshot may be stale
\* by the time of the next step.
Select(w, t) ==
    /\ pc[w] = "idle" /\ Eligible(t)
    /\ pc' = [pc EXCEPT ![w] = "selected"]
    /\ tk' = [tk EXCEPT ![w] = t]
    /\ rn' = [rn EXCEPT ![w] = ResumeRun(t)]
    /\ UNCHANGED <<now, claim, runs, nRuns, landed, parked, queue, lock, tok, aid,
                   nextAid, lv, hb, lost, drained, cur, crashes, badStart, badLand,
                   concurrent>>

\* mod.rs:953-963 acquire_with_grace(.., item.conflict_keys, steal_grace)
\* (grace modeled as 0: a grace only delays a steal).  None -> held, skip.
Acquire(w) ==
    /\ pc[w] = "selected"
    /\ IF CanAcquire(tk[w], w, Keys(tk[w]))
       THEN /\ DoAcquire(w, tk[w], Keys(tk[w]))
            /\ pc' = [pc EXCEPT ![w] = "claimed"]
            /\ tk' = tk
       ELSE /\ Idle(w)
            /\ tk' = [tk EXCEPT ![w] = NoTask]
            /\ UNCHANGED <<claim, tok, aid, nextAid>>
    /\ UNCHANGED <<now, runs, nRuns, landed, parked, queue, lock, rn, lv, hb, lost,
                   drained, cur, crashes, badStart, badLand, concurrent>>

\* mod.rs:965-978: refreshed = task_state(..); still_ready or release + skip.
\* mod.rs:980-986: an interrupted task resumes its latest run.
\* With PostClaimRecheck = FALSE the snapshot from Select is trusted.
Recheck(w) ==
    /\ pc[w] = "claimed"
    /\ IF ~PostClaimRecheck
       THEN /\ pc' = [pc EXCEPT ![w] = "prepared"]
            /\ UNCHANGED <<claim, rn, tk>>
       ELSE IF Eligible(tk[w])
       THEN /\ pc' = [pc EXCEPT ![w] = "prepared"]
            /\ rn' = [rn EXCEPT ![w] = ResumeRun(tk[w])]
            /\ UNCHANGED <<claim, tk>>
       ELSE /\ ReleaseClaim(w)
            /\ Idle(w)
            /\ tk' = [tk EXCEPT ![w] = NoTask]
            /\ rn' = rn
    /\ UNCHANGED <<now, runs, nRuns, landed, parked, queue, lock, tok, aid, nextAid,
                   lv, hb, lost, drained, cur, crashes, badStart, badLand, concurrent>>

\* Between Recheck and Start: mod.rs:993 prepare_sandbox_guarded (no heartbeat
\* yet), drive.rs:228 ClaimHeartbeat::start, drive.rs:279 run_task.run.
\* Start is the first lifecycle append of the run:
\*  fresh:  core/harness/mod.rs:342-359 LifecycleInitialized for a new run id
\*          (no check that the task already has a DONE run);
\*  resume: core/harness/mod.rs:408-410 Interrupted -> Ready under OCC
\*          (core/harness/state.rs:180-186); a stored DONE run breaks out of
\*          the loop at mod.rs:414-416 without invoking the agent.
\* The heartbeat start and the seed are merged: the heartbeat's first renewal
\* is one interval after start, so nothing observable happens between them.
StartFresh(w) ==
    /\ pc[w] = "prepared" /\ rn[w] = 0 /\ nRuns < MaxRuns
    /\ LET r == nRuns + 1 IN
       /\ runs' = [runs EXCEPT ![r] = [task |-> tk[w], st |-> "running", lv |-> 1]]
       /\ nRuns' = r
       /\ rn' = [rn EXCEPT ![w] = r]
       /\ lv' = [lv EXCEPT ![w] = 1]
       /\ badStart' = (badStart \/ TaskDone(tk[w]))
       /\ concurrent' = concurrent \cup NewPairs(r, tk[w])
    /\ hb' = [hb EXCEPT ![w] = TRUE]
    /\ lost' = [lost EXCEPT ![w] = FALSE]
    /\ pc' = [pc EXCEPT ![w] = "running"]
    /\ UNCHANGED <<now, claim, landed, parked, queue, lock, tk, tok, aid, nextAid,
                   drained, cur, crashes, badLand>>

StartResume(w) ==
    /\ pc[w] = "prepared" /\ rn[w] # 0
    /\ LET r == rn[w] IN
       CASE runs[r].st = "interrupted" ->
              /\ runs' = [runs EXCEPT ![r].st = "running", ![r].lv = @ + 1]
              /\ lv' = [lv EXCEPT ![w] = runs[r].lv + 1]
              /\ badStart' = (badStart \/ TaskDone(tk[w]))
              /\ concurrent' = concurrent \cup NewPairs(r, tk[w])
              /\ hb' = [hb EXCEPT ![w] = TRUE]
              /\ lost' = [lost EXCEPT ![w] = FALSE]
              /\ pc' = [pc EXCEPT ![w] = "running"]
              /\ UNCHANGED claim
         [] runs[r].st = "done" ->
              /\ hb' = [hb EXCEPT ![w] = TRUE]
              /\ lost' = [lost EXCEPT ![w] = FALSE]
              /\ pc' = [pc EXCEPT ![w] = "ran"]
              /\ UNCHANGED <<runs, lv, badStart, concurrent, claim>>
         [] OTHER ->
              \* another worker is running it: the OCC append fails,
              \* drive_or_relinquish (drive.rs:424-431) relinquishes
              /\ ReleaseClaim(w)
              /\ Idle(w)
              /\ UNCHANGED <<runs, lv, badStart, concurrent, hb, lost>>
    /\ UNCHANGED <<now, nRuns, landed, parked, queue, lock, tk, rn, tok, aid, nextAid,
                   drained, cur, crashes, badLand>>

\* The agent attempt ends with a DONE append under OCC (state.rs:180-186).
\* If the stranded sweep or a resumer changed the run, the append fails and
\* the worker relinquishes (drive.rs:424-431; RunGuard drop releases, drive.rs:112-113).
Complete(w) ==
    /\ pc[w] = "running"
    /\ LET r == rn[w] IN
       IF runs[r].st = "running" /\ runs[r].lv = lv[w]
       THEN /\ runs' = [runs EXCEPT ![r].st = "done", ![r].lv = @ + 1]
            /\ pc' = [pc EXCEPT ![w] = "ran"]
            /\ UNCHANGED <<claim, hb, lost>>
       ELSE /\ runs' = runs
            /\ ReleaseClaim(w)
            /\ hb' = [hb EXCEPT ![w] = FALSE]
            /\ lost' = [lost EXCEPT ![w] = FALSE]
            /\ Idle(w)
    /\ UNCHANGED <<now, nRuns, landed, parked, queue, lock, tk, rn, tok, aid, nextAid,
                   lv, drained, cur, crashes, badStart, badLand, concurrent>>

\* ClaimHeartbeat::confirm (heartbeat.rs:99-118): lost -> false; else
\* renew_claim; ClaimLost -> false.  On false RunGuard::finish releases the
\* latest token (drive.rs:314-317, 365-368, 99-122).
\* from = pc before, to = pc after success.
ConfirmStep(w, from, to) ==
    /\ pc[w] = from
    /\ IF ~ConfirmBeforeLand
       THEN /\ pc' = [pc EXCEPT ![w] = to]
            /\ UNCHANGED <<claim, tok, hb, lost>>
       ELSE IF ~lost[w] /\ CanRenew(w)
       THEN /\ DoRenew(w)
            /\ pc' = [pc EXCEPT ![w] = to]
            /\ UNCHANGED <<hb, lost>>
       ELSE IF ~lost[w] /\ Matches(tk[w], w)
       THEN FALSE \* version bound reached: truncate
       ELSE /\ ReleaseClaim(w)
            /\ tok' = tok
            /\ hb' = [hb EXCEPT ![w] = FALSE]
            /\ lost' = [lost EXCEPT ![w] = FALSE]
            /\ Idle(w)
    /\ UNCHANGED <<now, runs, nRuns, landed, parked, queue, lock, tk, rn, aid, nextAid,
                   lv, drained, cur, crashes, badStart, badLand, concurrent>>

\* drive.rs:314 confirm after the run; drive.rs:337-352 held-out gate (time
\* passes while in "gating"); drive.rs:365 confirm after the gate.
Confirm1(w) == ConfirmStep(w, "ran", "gating")
Confirm2(w) == ConfirmStep(w, "gating", "confirmed")

\* drive.rs:369-375 submit_guarded(queued_by(LandingTicket)) ->
\* wt/submitter.rs:1201-1207 queue.enqueue (landing_queue.rs:210-229,
\* replaces any entry of the same run).  aid is ghost, not on disk.
Enqueue(w) ==
    /\ pc[w] = "confirmed"
    /\ queue' = {e \in queue : e.run # rn[w]}
                \cup {[task |-> tk[w], run |-> rn[w], owner |-> w, aid |-> aid[w]]}
    /\ pc' = [pc EXCEPT ![w] = "queued"]
    /\ UNCHANGED <<now, claim, runs, nRuns, landed, parked, lock, tk, rn, tok, aid,
                   nextAid, lv, hb, lost, drained, cur, crashes, badStart, badLand,
                   concurrent>>

\* wt/submitter.rs:1211 merge_lock (blocking flock).
TakeLock(w) ==
    /\ pc[w] = "queued" /\ lock = NoOne
    /\ lock' = w
    /\ pc' = [pc EXCEPT ![w] = "drain"]
    /\ UNCHANGED <<now, claim, runs, nRuns, landed, parked, queue, tk, rn, tok, aid,
                   nextAid, lv, hb, lost, drained, cur, crashes, badStart, badLand,
                   concurrent>>

\* merge_lock_unless (wt/submitter.rs:205-250) gives up after
\* FLYWHEEL_MERGE_LOCK_WAIT: submit_queued returns Err(Lock) with the entry
\* still on disk (submitter.rs:1211), contain() parks the run as submit-error
\* (submitter.rs:1776-1803), the drive finishes and releases (drive.rs:393).
LockTimeout(w) ==
    /\ pc[w] = "queued" /\ lock # NoOne
    /\ parked' = parked \cup {rn[w]}
    /\ ReleaseClaim(w)
    /\ hb' = [hb EXCEPT ![w] = FALSE]
    /\ lost' = [lost EXCEPT ![w] = FALSE]
    /\ Idle(w)
    /\ tk' = [tk EXCEPT ![w] = NoTask]
    /\ UNCHANGED <<now, runs, nRuns, landed, queue, lock, rn, tok, aid, nextAid,
                   lv, drained, cur, crashes, badStart, badLand, concurrent>>

\* wt/submitter/batch.rs:26-55 drain_queue: every entry is checked with
\* owner_is_live (orch/landing_queue.rs:95-104: worker_id and expiry, not the
\* version); a dead owner's entry is dropped (batch.rs:65-71).  The per-entry
\* load_claim reads are merged into one step.
OwnerLiveByCode(e) == ~DrainChecksOwner
                      \/ (claim[e.task].h = e.owner /\ claim[e.task].exp > now)
Drain(w) ==
    /\ pc[w] = "drain"
    /\ LET live == {e \in queue : OwnerLiveByCode(e)} IN
       /\ queue' = live
       /\ drained' = [drained EXCEPT ![w] = live]
    /\ pc' = [pc EXCEPT ![w] = "landing"]
    /\ UNCHANGED <<now, claim, runs, nRuns, landed, parked, lock, tk, rn, tok, aid,
                   nextAid, lv, hb, lost, cur, crashes, badStart, badLand, concurrent>>

\* Landing a drained entry: batch.rs:89-90 (lone entry, fresh=true, no
\* re-check) or batch.rs:93-125 stack_and_verify -> standing_verify
\* (batch.rs:211, minutes) -> ff_merge (batch.rs:254) -> settle_batch;
\* submitter.rs:1237-1252 land_entry -> land_locked runs its own verify.
\* No liveness check between Drain and the merge; time may pass ("landing").
\* Outcome: merge, or park (verify failure, conflict...).  Re-landing an
\* already-landed run is a no-op in git (land_locked commit_count == 0).
Land(w, e) ==
    /\ pc[w] = "landing" /\ e \in drained[w]
    /\ \/ /\ e.run \notin landed
          /\ landed' = landed \cup {e.run}
          /\ badLand' = badLand \cup BadLand(e.task, e.owner, e.aid)
          /\ UNCHANGED parked
       \/ /\ e.run \notin landed
          /\ parked' = parked \cup {e.run}
          /\ UNCHANGED <<landed, badLand>>
       \/ /\ e.run \in landed
          /\ UNCHANGED <<landed, parked, badLand>>
    /\ drained' = [drained EXCEPT ![w] = @ \ {e}]
    /\ cur' = [cur EXCEPT ![w] = e]
    /\ pc' = [pc EXCEPT ![w] = "settle"]
    /\ UNCHANGED <<now, claim, runs, nRuns, queue, lock, tk, rn, tok, aid, nextAid,
                   lv, hb, lost, crashes, badStart, concurrent>>

\* landing_queue.rs:303-316 settle: settlement file, then entry removed.
Settle(w) ==
    /\ pc[w] = "settle"
    /\ queue' = queue \ {cur[w]}
    /\ cur' = [cur EXCEPT ![w] = NoEntry]
    /\ pc' = [pc EXCEPT ![w] = "landing"]
    /\ UNCHANGED <<now, claim, runs, nRuns, landed, parked, lock, tk, rn, tok, aid,
                   nextAid, lv, hb, lost, drained, crashes, badStart, badLand,
                   concurrent>>

\* submit_queued returns (submitter.rs:1218-1235), lock dropped; drive.rs:393
\* guard.finish: heartbeat.stop + release_claim(latest) (drive.rs:99-122).
Finish(w) ==
    /\ pc[w] = "landing" /\ drained[w] = {}
    /\ lock' = NoOne
    /\ ReleaseClaim(w)
    /\ hb' = [hb EXCEPT ![w] = FALSE]
    /\ lost' = [lost EXCEPT ![w] = FALSE]
    /\ Idle(w)
    /\ tk' = [tk EXCEPT ![w] = NoTask]
    /\ UNCHANGED <<now, runs, nRuns, landed, parked, queue, rn, tok, aid, nextAid,
                   lv, drained, cur, crashes, badStart, badLand, concurrent>>

\* ===================== landing re-drive / reland ======================

\* orch/orchestrate/redrive.rs:282-370: a DONE run with a park, not resolved
\* since (prereqs resolved_since_latest_park), landable (worktree still has
\* the commits, i.e. not landed).  reland.rs:132-165 + 299-337 has the same
\* shape (pre-claim checks, acquire with no keys, land_once).
RedriveSelect(w, t) ==
    /\ pc[w] = "idle"
    /\ \E r \in RunsOf(t) :
         /\ runs[r].st = "done" /\ r \in parked /\ r \notin landed
         /\ rn' = [rn EXCEPT ![w] = r]
    /\ pc' = [pc EXCEPT ![w] = "rd_sel"]
    /\ tk' = [tk EXCEPT ![w] = t]
    /\ UNCHANGED <<now, claim, runs, nRuns, landed, parked, queue, lock, tok, aid,
                   nextAid, lv, hb, lost, drained, cur, crashes, badStart, badLand,
                   concurrent>>

\* redrive.rs:373-381 acquire_with_grace(.., &BTreeSet::new(), ..);
\* land_once starts a heartbeat (redrive.rs:184-197).  No re-read after acquire.
RedriveAcquire(w) ==
    /\ pc[w] = "rd_sel"
    /\ IF CanAcquire(tk[w], w, {})
       THEN /\ DoAcquire(w, tk[w], {})
            /\ pc' = [pc EXCEPT ![w] = "rd_gate"]
            /\ hb' = [hb EXCEPT ![w] = TRUE]
            /\ lost' = [lost EXCEPT ![w] = FALSE]
            /\ tk' = tk
       ELSE /\ Idle(w)
            /\ tk' = [tk EXCEPT ![w] = NoTask]
            /\ UNCHANGED <<claim, tok, aid, nextAid, hb, lost>>
    /\ UNCHANGED <<now, runs, nRuns, landed, parked, queue, lock, rn, lv, drained,
                   cur, crashes, badStart, badLand, concurrent>>

\* redrive.rs:213-238 gate, then heartbeat.confirm(); lost -> release, LeaseLost.
RedriveConfirm(w) == ConfirmStep(w, "rd_gate", "rd_lock")

\* redrive.rs:241 submit_guarded(request) without a ticket ->
\* submitter.rs:1196-1197 merge_lock + land_locked (its verify runs here).
RedriveLock(w) ==
    /\ pc[w] = "rd_lock" /\ lock = NoOne
    /\ lock' = w
    /\ pc' = [pc EXCEPT ![w] = "rd_land"]
    /\ UNCHANGED <<now, claim, runs, nRuns, landed, parked, queue, tk, rn, tok, aid,
                   nextAid, lv, hb, lost, drained, cur, crashes, badStart, badLand,
                   concurrent>>

\* land_locked merges or parks; lock dropped; redrive.rs:245-246 release.
RedriveLand(w) ==
    /\ pc[w] = "rd_land"
    /\ LET r == rn[w] IN
       \/ /\ r \notin landed
          /\ landed' = landed \cup {r}
          /\ badLand' = badLand \cup BadLand(tk[w], w, aid[w])
          /\ UNCHANGED parked
       \/ /\ r \notin landed
          /\ parked' = parked \cup {r}
          /\ UNCHANGED <<landed, badLand>>
       \/ /\ r \in landed
          /\ UNCHANGED <<landed, parked, badLand>>
    /\ lock' = NoOne
    /\ ReleaseClaim(w)
    /\ hb' = [hb EXCEPT ![w] = FALSE]
    /\ lost' = [lost EXCEPT ![w] = FALSE]
    /\ Idle(w)
    /\ tk' = [tk EXCEPT ![w] = NoTask]
    /\ UNCHANGED <<now, runs, nRuns, queue, rn, tok, aid, nextAid, lv, drained, cur,
                   crashes, badStart, concurrent>>

\* ===================== heartbeat thread ================================

\* heartbeat.rs:58-73: every interval renew_claim; Ok -> keep the renewed
\* token (shared with confirm under one mutex); ClaimLost -> lost, exit.
\* Other store errors -> continue (indistinguishable here from a missed tick).
Heartbeat(w) ==
    /\ hb[w] /\ ~lost[w]
    /\ IF CanRenew(w)
       THEN /\ DoRenew(w)
            /\ UNCHANGED <<hb, lost>>
       ELSE /\ ~Matches(tk[w], w)
            /\ lost' = [lost EXCEPT ![w] = TRUE]
            /\ hb' = [hb EXCEPT ![w] = FALSE]
            /\ UNCHANGED <<claim, tok>>
    /\ UNCHANGED <<now, runs, nRuns, landed, parked, queue, lock, pc, tk, rn, aid,
                   nextAid, lv, drained, cur, crashes, badStart, badLand, concurrent>>

\* ===================== crash ===========================================

\* Process death: locals gone, flock released, the claim row and any queue
\* entry file stay; the pool restarts the member under the same worker id
\* (wt/pool.rs:711).
Crash(w) ==
    /\ crashes < MaxCrashes /\ pc[w] # "idle"
    /\ crashes' = crashes + 1
    /\ pc' = [pc EXCEPT ![w] = "idle"]
    /\ tk' = [tk EXCEPT ![w] = NoTask]
    /\ hb' = [hb EXCEPT ![w] = FALSE]
    /\ lost' = [lost EXCEPT ![w] = FALSE]
    /\ drained' = [drained EXCEPT ![w] = {}]
    /\ cur' = [cur EXCEPT ![w] = NoEntry]
    /\ lock' = IF lock = w THEN NoOne ELSE lock
    /\ UNCHANGED <<now, claim, runs, nRuns, landed, parked, queue, rn, tok, aid,
                   nextAid, lv, badStart, badLand, concurrent>>

\* ===================== lease sweep =====================================

\* orch/orchestrate/sweep.rs:218-260 recover_claimable_stranded: for each
\* RUNNING/VALIDATING lifecycle, acquire with no keys, finalize, release.
SweepSelect(s, t) ==
    /\ pc[s] = "s_idle"
    /\ \E r \in RunsOf(t) : runs[r].st = "running" /\ rn' = [rn EXCEPT ![s] = r]
    /\ pc' = [pc EXCEPT ![s] = "s_sel"]
    /\ tk' = [tk EXCEPT ![s] = t]
    /\ UNCHANGED <<now, claim, runs, nRuns, landed, parked, queue, lock, tok, aid,
                   nextAid, lv, hb, lost, drained, cur, crashes, badStart, badLand,
                   concurrent>>

SweepAcquire(s) ==
    /\ pc[s] = "s_sel"
    /\ IF CanAcquire(tk[s], s, {})
       THEN /\ DoAcquire(s, tk[s], {})
            /\ pc' = [pc EXCEPT ![s] = "s_claimed"]
            /\ tk' = tk
       ELSE /\ Idle(s)
            /\ tk' = [tk EXCEPT ![s] = NoTask]
            /\ UNCHANGED <<claim, tok, aid, nextAid>>
    /\ UNCHANGED <<now, runs, nRuns, landed, parked, queue, lock, rn, lv, hb, lost,
                   drained, cur, crashes, badStart, badLand, concurrent>>

\* core/harness/ops.rs:84-140 finalize_stranded_lifecycle: status re-read,
\* RUNNING -> INTERRUPTED under OCC; then sweep.rs:254 release.
SweepFinalize(s) ==
    /\ pc[s] = "s_claimed"
    /\ LET r == rn[s] IN
       runs' = IF runs[r].st = "running"
               THEN [runs EXCEPT ![r].st = "interrupted", ![r].lv = @ + 1]
               ELSE runs
    /\ ReleaseClaim(s)
    /\ Idle(s)
    /\ tk' = [tk EXCEPT ![s] = NoTask]
    /\ UNCHANGED <<now, nRuns, landed, parked, queue, lock, rn, tok, aid, nextAid, lv,
                   hb, lost, drained, cur, crashes, badStart, badLand, concurrent>>

\* sweep.rs:283 -> claims.rs:831-853 sweep_expired_claims, one transaction.
SweepExpired(s) ==
    /\ pc[s] = "s_idle"
    /\ \E t \in Tasks : claim[t].h # NoOne /\ claim[t].exp <= now
    /\ claim' = [t \in Tasks |-> IF claim[t].h # NoOne /\ claim[t].exp <= now
                                 THEN NoClaim ELSE claim[t]]
    /\ UNCHANGED <<now, runs, nRuns, landed, parked, queue, lock, pc, tk, rn, tok,
                   aid, nextAid, lv, hb, lost, drained, cur, crashes, badStart,
                   badLand, concurrent>>

\* ===================== time ============================================

Holding(w) == pc[w] \notin {"idle", "selected", "rd_sel"}
              /\ tk[w] # NoTask /\ claim[tk[w]].h = w /\ claim[tk[w]].aid = aid[w]
Tick ==
    /\ now < MaxTime
    /\ HeartbeatNeverMisses => \A w \in Workers : Holding(w) => claim[tk[w]].exp > now + 1
    /\ now' = now + 1
    /\ UNCHANGED <<claim, runs, nRuns, landed, parked, queue, lock, pc, tk, rn, tok,
                   aid, nextAid, lv, hb, lost, drained, cur, crashes, badStart,
                   badLand, concurrent>>

Next ==
    \/ Tick
    \/ \E w \in Workers :
         \/ \E t \in Tasks : Select(w, t) \/ RedriveSelect(w, t)
         \/ Acquire(w) \/ Recheck(w) \/ StartFresh(w) \/ StartResume(w)
         \/ Complete(w) \/ Confirm1(w) \/ Confirm2(w) \/ Enqueue(w)
         \/ TakeLock(w) \/ LockTimeout(w) \/ Drain(w) \/ \E e \in drained[w] : Land(w, e)
         \/ Settle(w) \/ Finish(w)
         \/ RedriveAcquire(w) \/ RedriveConfirm(w) \/ RedriveLock(w) \/ RedriveLand(w)
         \/ Heartbeat(w) \/ Crash(w)
    \/ \E s \in Sweepers :
         \/ \E t \in Tasks : SweepSelect(s, t)
         \/ SweepAcquire(s) \/ SweepFinalize(s) \/ SweepExpired(s)

Spec == Init /\ [][Next]_vars

WorkerSymmetry == Permutations(Workers)

\* Fingerprint view: an idle process's leftover locals are never read again.
Locals(p) == IF pc[p] \in {"idle", "s_idle"} THEN <<>>
             ELSE <<tk[p], rn[p], tok[p], aid[p], lv[p], hb[p], lost[p], drained[p], cur[p]>>
View == <<now, claim, runs, nRuns, landed, parked, queue, lock, pc,
          [p \in Procs |-> Locals(p)], nextAid, crashes, badStart, badLand, concurrent>>

\* ===================== invariants ======================================

\* A task's work lands at most once: at most one run per task reaches the base.
AtMostOneLandingPerTask ==
    \A t \in Tasks : Cardinality({r \in landed : runs[r].task = t}) <= 1

\* An agent run never starts on a task that already has a DONE run.
NoRunAfterDone == ~badStart

\* Work lands only while the claim it was confirmed under is still held, live,
\* by its owner (same acquisition).
LostClaimNeverLands == badLand = {}

\* Narrower: a queue entry never lands under a later claim of the same
\* worker id than the one it was confirmed under (owner_is_live ignores the version).
StaleEntryNeverLands == "stale" \notin badLand

\* Two tasks with overlapping conflict keys never both land work whose
\* edit-to-land windows overlapped (docs/orchestration.md "Conflict keys").
ConflictKeysExclusive == \A p \in concurrent : ~(p \subseteq landed)

=============================================================================

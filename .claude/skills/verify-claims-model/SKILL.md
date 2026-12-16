---
name: verify-claims-model
description: Model-check flywheel's task claim / lease / landing-queue protocol (TLA+, TLC). Use when a change touches claims.rs, claims_postgres.rs, orchestrate/{mod,drive,heartbeat,sweep,redrive,reland}.rs, landing_queue.rs, or the worktree submitter's queue/batch/merge-lock code.
---

# Verify the claims model

Promise: a task's work runs and lands at most once, and a worker that lost its claim never lands. Model: `formal/claims/Claims.tla` (every action cites `file:line`).

## Run

```bash
formal/claims/run.sh            # all checks, ~3.5 min, exit 0 = every outcome as expected
formal/claims/run.sh broken F3  # substring filter on check names
```

Needs podman. Fetches `tla2tools.jar` v1.7.4 (TLC 2.19, rev 5a47802; sha256-pinned; upstream's v1.8.0 is a rebuilt nightly, never pin it) into `${FLYWHEEL_HOME:-~/.flywheel}/cache/tla/1.7.4/`; TLC runs in a digest-pinned JRE with `--network none`, 4 workers (never more), spec mounted read-only. No `VIEW`: every process-local resets when a pass ends (`Idle`), so only `SYMMETRY` reduces. Logs: `$TLC_OUT` (default a temp dir).

## Read the output

One line per check: `ok|FAIL name outcome secs states depth trace`.
- `real/*` must pass. `real/full-model` is the full model (stalls, crashes) checking every invariant but `ConflictKeysExclusive` (see F5); `assume-no-lapse` / `assume-crash-only` restrict the clock so a live worker's lease never lapses (scenarios, not the code); `lock-wait-release` is the merge-lock give-up scenario with disjoint keys.
- `finding/*` are known gaps, expected to FAIL. If one passes, it may be fixed: confirm the model still describes the code, then flip its expectation in `run.sh` and the list below.
- `broken/*` flip one code switch (CONSTANT) and must violate the named invariant; this proves each check can fail. `drain-ignores-owner` uses crash-only bounds: a crashed worker's entry lands beside an overlapping task. `broken/F1..F4-*` restore the code before each fix (one switch each). The fence is a second layer under two older guards, so `no-confirms-no-fence` (AtMostOneLandingPerTask) turns off both confirms and the fence, and `acquire-ignores-lease-no-fence` turns off lease honoring and the fence; with the fence on, neither fails.
- On a mismatch the script prints TLC's counterexample: `State N: <Action(proc)>` then the variables.

## Real bug or model drift

Replay the counterexample against the code, one action at a time, using the citations in `Claims.tla`. Ask of each step: can the code do exactly this, atomically, in this order? If every step is possible, it is a bug: write a deterministic Rust test that forces that interleaving. If a step is impossible (a check the model lacks, wrong atomicity), it is a model error: fix the model, never weaken the invariant.

A complete passing run must report the same distinct-state count every time (any worker count); if it does not, a reduction (VIEW, SYMMETRY) is unsound.

## Update the model for an intended change

Edit the action that cites the changed code, keep one code-atomic step = one action, update citations, rerun. If a check passes after the change, break the new guard by hand (or add a switch + `broken_*.cfg`) and confirm TLC catches it. Move the sync commit only after confirming the model describes the code at the new commit.

## Coverage (sync: the commit that landed the F1-F4 fixes, `fix(landing): fence every landing-ref update ...` and its siblings)

| Model action | Code |
|---|---|
| Free/Blocked/DoAcquire, ReleaseClaim, DoRenew, SweepExpired | `orch/claims.rs` acquire 717-765, renew 767-802 (refuses expired, 778), release, sweep (Sqlite renew 1925-1975, Postgres `claims_postgres.rs` renew 855-870: same contract) |
| Select, Acquire, Recheck | `orchestrate/mod.rs` 927 ready_set, 953 acquire_with_grace (grace = 0), 965-978 post-claim recheck; `rollup.rs` 119-135 (any live run -> in progress) |
| StartFresh, ConfirmStart, StartResume, Complete | `drive.rs` 229 heartbeat, 259-289 seed_lifecycle + confirm (+ abandon_seeded_lifecycle), 312 run_task; `core/harness/ops.rs` 84, 106; `core/harness/mod.rs` 384 seed; OCC `core/harness/state.rs` 180-186 |
| Confirm1/2, Enqueue, Finish | `drive.rs` 347, 398, 403 queued_by, settle (RunGuard 99-122) |
| Heartbeat | `orchestrate/heartbeat.rs` 58-73, confirm 99-118 |
| TakeLock, LockTimeout, Drain, Land, Settle | `wt/submitter.rs` submit_queued 1205, land_entry 1255, land_locked 1283 (fence 1383, 1456, 1746), merge_lock 200-250, contain 1812; `wt/submitter/batch.rs` check_fence 33, drain 92, stack_and_verify fence 299-310; `landing_queue.rs` owner_is_live 90-110, enqueue 217, settle 310 |
| Redrive* | `orchestrate/redrive.rs` 282-381, land_once 182-260 (queued_by 244); `reland.rs` goes through land_once |
| Sweep* | `orchestrate/sweep.rs` 220-285 (PENDING seeds via abandon_seeded_lifecycle 253); `core/harness/ops.rs` finalize_stranded_lifecycle |
| Crash | process exit: flock released, claim row and queue entry file stay; pool restarts same id (`wt/pool.rs` 711) |

## Fixed (each pinned by a Rust test and a `broken/` check)

- F1 `NoRunAfterDone`: a fresh run is seeded, then the claim confirmed, then the agent starts; a failed confirm abandons the seed (Interrupted). A peer that steals after the confirm sees the seed; one that stole before makes the confirm fail. The rollup reads any live run as in progress, so an abandoned seed newer than a peer's run never makes the task eligible.
- F2 `LostClaimNeverLands` (+ lock-wait variant): the merge-lock holder re-checks the fence (entry still queued, owner live under the same acquisition) right before every landing-ref update. Assumption: no stall past the owner's remaining lease between the fence and the ref update (merged into `Land`).
- F3 `LiveKeysExclusive`: renew refuses an expired lease, so a lapsed claim never revives beside an overlapping one.
- F4 `StaleEntryNeverLands`: owner_is_live requires `claimed_at <= queued_at` (same acquisition).
- Escalation double-run (outside the model): `redrive.rs` re-reads the escalation state under the claim (`escalation_still_qualifies`).

## Known findings (expected FAIL)

- F5 `ConflictKeysExclusive` (`MC_F5.cfg`, full model): by design lapsed claims do not block, so after a lapse an overlapping task may run, and the lapsed task's run is later resumed (sweep + resume) or re-driven (keyless acquire) and lands after it. Their edit windows overlapped. Needs a product decision (e.g. recovery paths re-verify against keys, or the invariant narrows to live claims, which `LiveKeysExclusive` already checks).

## Not covered

Store errors (a claim read error at drain or at the fence leaves the entry queued, unlanded). A crash between the harness's Ready and Running appends leaves a Ready run nothing finalizes (the sweep takes PENDING, RUNNING, VALIDATING), so the task stays in progress: a liveness gap, not modeled. Approval, blocked-resume, ready-resume and retry-escalation paths; gate parks; failed/retryable outcomes; prerequisites; clock skew (one global clock); steal grace > 0; per-entry drain reads merged into one step; batch fallback re-check path; worktree content (runs are ids); liveness. Bounds: 2 workers, 1 sweeper, 2 tasks sharing a conflict key (disjoint keys in `MC_lockwait`), lease 2, time 0..3, versions <= 4, acquisitions <= 4, runs <= 3, crashes <= 1.

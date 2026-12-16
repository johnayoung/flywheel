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
- `real/*` must pass. `real/at-most-one-landing` is the full model (stalls, crashes); `assume-no-lapse` / `assume-crash-only` restrict the clock so a live worker's lease never lapses (scenarios, not the code).
- `finding/*` are known bugs, expected to FAIL. If one passes, it may be fixed: confirm the model still describes the code, then flip its expectation in `run.sh` and the list below.
- `broken/*` flip one code switch (CONSTANT) and must violate the named invariant; this proves each check can fail. `drain-ignores-owner` uses crash-only bounds: a crashed worker's entry lands beside an overlapping task.
- On a mismatch the script prints TLC's counterexample: `State N: <Action(proc)>` then the variables.

## Real bug or model drift

Replay the counterexample against the code, one action at a time, using the citations in `Claims.tla`. Ask of each step: can the code do exactly this, atomically, in this order? If every step is possible, it is a bug: write a deterministic Rust test that forces that interleaving. If a step is impossible (a check the model lacks, wrong atomicity), it is a model error: fix the model, never weaken the invariant.

A complete passing run must report the same distinct-state count every time (any worker count); if it does not, a reduction (VIEW, SYMMETRY) is unsound.

## Update the model for an intended change

Edit the action that cites the changed code, keep one code-atomic step = one action, update citations, rerun. If a check passes after the change, break the new guard by hand (or add a switch + `broken_*.cfg`) and confirm TLC catches it. Move the sync commit only after confirming the model describes the code at the new commit.

## Coverage (sync commit 4c50721d)

| Model action | Code |
|---|---|
| Free/Blocked/DoAcquire, ReleaseClaim, DoRenew, SweepExpired | `orch/claims.rs` acquire 717-765, renew 767-802, release 804-821, sweep 831-853 (Sqlite 1838-2056, Postgres `claims_postgres.rs` 766-980: same contract) |
| Select, Acquire, Recheck | `orchestrate/mod.rs` 927 ready_set, 953 acquire_with_grace (grace = 0), 965-978 post-claim recheck |
| StartFresh, StartResume, Complete | `drive.rs` 228, 279; `core/harness/mod.rs` 342-359 seed, 408-416; OCC `core/harness/state.rs` 180-186 |
| Confirm1/2, Enqueue, Finish | `drive.rs` 314, 337-365, 369-375, 393 (RunGuard 99-122) |
| Heartbeat | `orchestrate/heartbeat.rs` 58-73, confirm 99-118 |
| TakeLock, LockTimeout, Drain, Land, Settle | `wt/submitter.rs` 1201-1235, merge_lock 205-250, contain 1776-1803; `wt/submitter/batch.rs` 26-81, 89-125, 211, 254, 268-304; `landing_queue.rs` 95-104, 210-229, 303-316 |
| Redrive* | `orchestrate/redrive.rs` 282-381, land_once 180-260; `reland.rs` 132-165, 299-337 (same shape) |
| Sweep* | `orchestrate/sweep.rs` 218-285; `core/harness/ops.rs` 84-140 |
| Crash | process exit: flock released, claim row and queue entry file stay; pool restarts same id (`wt/pool.rs` 711) |

## Known findings (expected FAIL)

Each reproduces as a failing Rust test on branch `claims-repro-failing` (never landed). When one is fixed, land its test with the fix and flip the expectation here and in `run.sh`.

- F1 `NoRunAfterDone`: lease lapses between the post-claim recheck and the run's first lifecycle append (prepare has no heartbeat); a peer steals, both pass the recheck while the task is fresh, both run; the second starts after the first is DONE.
- F2 `LostClaimNeverLands`: drain checks liveness once (batch.rs:46), then verify, then merge with no re-check.
- F2 lock-wait (`MC_F2_lockwait.cfg`, no lapse, disjoint keys): w1 holds the merge lock and drains w2's live entry; w2's merge_lock wait times out (submitter.rs:1212, `FLYWHEEL_MERGE_LOCK_WAIT`, default 6h), contain parks it submit-error (1776-1803), drive releases (drive.rs:393); w1 lands it. Same fix as F2. No Rust test yet.
- F3 `ConflictKeysExclusive`: renew ignores expiry, so a lapsed-but-unswept claim revives after an overlapping task was claimed; both land. Under `flywheel worker` the 15s sweeper narrows this to the gap between lapse and the next sweep.
- F4 `StaleEntryNeverLands`: an entry left in the queue (submit error after enqueue, or crash between park record and settle) lands once the same worker id holds a new claim (owner_is_live ignores the version). Crash alone suffices.

## Not covered

Store errors: e.g. a claim read error in drain leaves the entry queued (batch.rs:73-78), then submit_queued lands its own entry with no liveness check (submitter.rs:1221-1225). Approval, blocked-resume, ready-resume and retry-escalation paths (the escalation double-run, `redrive.rs` count read before the claim and never re-read, is a failing test on the same branch, outside the model); gate parks; failed/retryable outcomes; prerequisites; clock skew (one global clock); steal grace > 0; per-entry drain reads merged into one step; batch fallback re-check path; worktree content (runs are ids); liveness. Bounds: 2 workers, 1 sweeper, 2 tasks sharing a conflict key (disjoint keys in `MC_F2_lockwait`), lease 2, time 0..3, versions <= 4, acquisitions <= 4, runs <= 3, crashes <= 1.

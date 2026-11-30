# Held-out landing gate

The held-out landing gate grades an agent's committed result with operator-declared command graders the agent never saw, then blocks landing if they fail. It is the orchestrator's anti-reward-hacking defense for high-stakes work, shipped and active in this repo (specs 00050/00051/00057).

## The problem it solves

An optimizing agent that can see or edit the test that grades it can game it — hard-code the expected output, weaken an assertion, or special-case the checker's inputs. In-band graders (the `command` graders declared on a `Task`, run by the harness) are visible in the worktree the agent edits, so they are not a sufficient verdict for work where gaming the check is cheaper than doing the work.

The held-out gate adds a second, out-of-band judgment: an oracle the agent never sees, run by the orchestrator against the committed tree, that decides whether the work is allowed to land.

## What the gate does

At submit time, after the run finalizes and before the result lands, the gate runs the task's held-out graders against the committed tree and gates landing on the verdict. It runs in `drive_under_lease` (`crates/flywheel-orchestrator/src/orchestrate/drive.rs`, via `gate_landing`) between the run finalizing and `submit` being called, while the lease is still held, so two workers never race the same task and a blocked land never reaches `submit`.

The gate is strategy-agnostic: `merge`, `pr`, and any future strategy all flow through this one drive point. A blocked gate simply suppresses the `submit` call — see [strategy.md](strategy.md). The sandbox is left parked for forensics; nothing merges or opens a PR.

### Verdict semantics

`evaluate_held_out_gate(task, source, committed_tree, run_id, options, now)` (`crates/flywheel-orchestrator/src/held_out_gate.rs`) returns a `GateVerdict` whose `outcome` is one of three terminal `GateOutcome` states (wire values `no_gate`, `pass`, `fail`):

| Outcome | Meaning | Blocks landing |
| --- | --- | --- |
| `NoGate` | No held-out grader registered for this task. Lands byte-identically to an ungated repo. | No |
| `Pass` | Every registered held-out grader ran and exited zero. | No |
| `Fail` | At least one grader exited non-zero, OR a registration exists but could not be loaded/executed. | Yes |

Four properties an operator must internalize:

- **Fail closed.** A registered grader that cannot be located, parsed, or executed yields `Fail`, never a silent skip. The absence of a *parseable* check is never treated as the absence of a check.
- **`NoGate` is distinct from `Fail`.** A task that never registered an oracle lands unchanged. Once the gate is active, a root that disappears mid-run is a `Fail` for every task. Only tasks you explicitly opt in are gated.
- **The verdict is the grader exit code, never the agent's self-report.** The engine is not given the agent's terminal status. An agent reporting done while a held-out grader exits non-zero yields `Fail`.
- **Command graders only.** A non-command held-out registration is a misconfiguration and fails closed (D-5). The committed tree is passed as `cwd` to every grader, so each observes the agent's committed changes.

`GateVerdict.reason` is an operator-readable summary (`fail_reason`): how many of N graders ran, each failed grader's label, termination, and exit code, and how many never ran (the runner stops at the first failure). A failing gate runs once more on the same tree before it blocks: a pass then is a flake (`Pass`, `first_run` kept, the flaked grader's receipt `flaky`); a second failure blocks, its reason ending `(confirmed on a rerun of the same tree)` ([strategy.md](strategy.md), Flakes).

## The no-commit fence

This is the load-bearing security property. **The held-out payload never materializes into an agent worktree.** The registrations and the oracles they invoke live outside the repo, under `$FLYWHEEL_HOME/projects/<id>/` (`held-out/` and `verification/`). A git worktree materializes only tracked files, so the agent cannot read or modify the oracle that judges it.

**Security: never commit a registration or oracle into the repo.** It would land in every agent worktree, exactly the test-visible-to-the-agent failure the gate exists to prevent. The orchestrator reads the payload out of band at gate time; it is never merged into the `Task` handed to the harness.

## Oracle registration shape

Each gated task gets one file under the held-out root, named by task id: `<root>/<task_id>.json`, read by `FilesystemHeldOutGraderSource` (the only shipped source). The body is either a bare JSON list of grader entries or an object with a `graders` key — the same per-entry shape as a `Task`'s `graders` field, validated through `load_graders` (`crates/flywheel-core/src/loaders.rs`).

A registration declares held-out `command` graders that invoke the oracle by its **absolute** operator path, run with the committed tree as `cwd`:

```json
{
  "graders": [
    {
      "type": "command",
      "run": "/home/me/.flywheel/projects/<id>/verification/oracle_xyz.sh",
      "name": "held-out-oracle:oracle_xyz.sh"
    }
  ]
}
```

The absolute path is mandatory: under `cwd = committed tree`, a relative path would resolve inside the agent's worktree, where the oracle does not exist, so the gate would fail closed on every run.

Two library helpers in `crates/flywheel-orchestrator/src/held_out_gate.rs` build and write this shape:

| Helper | Role |
| --- | --- |
| `build_oracle_registration(oracle_path, name, interpreter)` | Builds the JSON body in memory. Returns `OracleRegistrationError::RelativeOraclePath` on a relative `oracle_path`. Self-validates by round-tripping through `load_graders`. |
| `write_oracle_registration(root, task_id, oracle_path, name, interpreter)` | Writes the body to `<root>/<task_id>.json` (creates root, overwrites). Returns the path. |

`interpreter` (e.g. `"python3"`) prefixes the command for oracles that are not self-executable; omit it for an executable oracle. Both helpers refuse a `task_id` containing `/`, `\`, or `.`/`..` — the source treats such an id as unregistered (`NoGate`) and the writer returns `OracleRegistrationError::PathTraversal`, so no registration can read or write outside `root` via path traversal (`registration_file_name`).

## Activation

No config key, flag, or verb. The root is fixed at the project's held-out dir (`fw project path --held-out`, i.e. `$FLYWHEEL_HOME/projects/<id>/held-out`), and the gate activates once that dir holds a registration (`build_held_out_source`, `crates/flywheel-worktree/src/daemon.rs`). Missing or empty: no gate. Active: the worker logs `held-out gate active root=<...>` and forwards the source into every cycle; the source re-checks the root at every evaluation, so a root that disappears mid-run yields `Fail`, never `NoGate`.

```bash
ls "$(fw project path --held-out)"   # <task_id>.json registrations; non-empty = gate on
```

### How a blocked land is recorded

The verdict lands on the in-process `RunRecord`: `gate: Option<GateOutcome>` and `gate_reason: String` (`crates/flywheel-orchestrator/src/orchestrate/mod.rs`). This makes a gate-blocked land distinguishable from a clean land and from an agent-run failure — **only a gate-blocked land carries `status == Done` with `gate == Some(GateOutcome::Fail)`**. The verdict is also logged to the run stream as `[orchestrate] <task_id>: held-out landing gate {BLOCKED|passed} (<reason>)` for any outcome other than `NoGate` (`gate_landing`).

Every evaluation — pass, fail, or `NoGate` — also appends a `HeldOutGateEvaluated` domain event to the run's ledger (`record_held_out_gate_verdict`), so the verdict is diagnosable from the store alone via `list_domain_events(run_id)`, not only from the in-process `RunRecord`. The record carries the outcome, the reason, and one `GateGraderReceipt` per executed grader (name, `passed`, and a raw output tail capped at 8192 bytes per grader; redaction is a render-time concern). A `NoGate` record has empty receipts but is still a positive fact, distinct from no record at all. It is an audit witness: the run stays `Done` and the gate decision is unchanged. A `Fail` additionally appends the `held-out-gate` `LandingParked` witness. The receipts are not added to the work-source report.

## Authoring tie-in: write the oracle before the work

The fence only holds if the agent never authors the test that grades it. The `/fw-verify` skill enforces this: it blind-authors a discriminating oracle into the project's out-of-repo `verification/` scratch dir and records a discrimination proof, **before** the implementing agent runs. fw-verify then writes the sanctioned registration (`<held-out root>/<task_id>.json`) keyed by task id — a write outside the repo only, explicitly not a commit. The implementing task carries a `non_goals` line forbidding the agent from reading or writing the oracle.

fw-verify proves an oracle exists at authoring time; the execute-time held-out gate documented here is the complementary orchestrator half that grades the real run. See [workflow.md](workflow.md) for the full spec/plan/verify/execute/retro pipeline.

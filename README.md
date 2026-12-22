# flywheel

**Run a fleet of AI coding agents from one place, and land only work that was verified.**

[![Release](https://img.shields.io/github/v/release/johnayoung/flywheel)](https://github.com/johnayoung/flywheel/releases)
[![License](https://img.shields.io/badge/license-Apache--2.0-blue)](LICENSE)
![Rust 1.91+](https://img.shields.io/badge/rust-1.91%2B-orange)
![Platforms](https://img.shields.io/badge/platforms-linux%20%7C%20macos%20%7C%20windows-lightgrey)

flywheel drives Claude Code and Codex through their own CLIs, and the landing loop also runs Gemini (Google's `agy`). Two halves, one binary (`fw`):

- **`fw hub`** — a web workspace whose server owns every agent terminal. Browsers, phones, and other machines come and go; sessions keep running. A fleet board, a Needs-you inbox, live work maps, and lead agents that start, watch, and review their own workers.
- **`fw worker`** — the landing loop. Each task runs in its own git worktree, is checked by graders the agent cannot edit (including blind held-out tests), and lands by fast-forward or pull request only when they pass.

![A lead session with its live work map](docs/images/hub-session.png)

## Why

Agents are fast and confident, and wrong often enough that you cannot merge on their word. flywheel treats every agent claim as untrusted:

- **Graders gate landing.** Nothing lands that was not verified against the exact base it lands on (a moved base means rebase and re-verify).
- **Held-out oracles.** A test authored blind, before the work, decides whether a task is done, so the agent never writes the test that grades it.
- **The worker never commits to your branch.** Landing is a fast-forward merge or a PR with the grader receipts in its body.
- **Changes to the agent setup are measured.** `fw eval` replays past tasks under a new CLAUDE.md, model, or skill set and compares pass rate and cost against the measured noise before anything is promoted.

## The hub

<table>
<tr>
<td width="62%"><img src="docs/images/hub-fleet.png" alt="Fleet board: every agent session by state"></td>
<td width="38%"><img src="docs/images/hub-phone.png" alt="The hub on a phone: answer an agent's question"></td>
</tr>
<tr>
<td>Fleet board: every agent session, most urgent first, with cost and context.</td>
<td>On a phone: answer what an agent asks, from anywhere.</td>
</tr>
</table>

- **Sessions outlive the browser.** The server owns each PTY; `fw hub upgrade` swaps the binary with sessions kept.
- **Needs you.** Questions, permission prompts, and finished reports surface in one inbox; answers go straight back to the agent.
- **Leads and workers.** An agent can start sessions in their own worktrees, watch them, message them, and end them through the hub's MCP tools, within limits you set.
- **Telemetry from hooks, not scraping.** Tool calls, turns, plans, context, and cost per session, folded into the board and a timeline you can replay.
- **Many machines.** Hubs peer with each other; start and drive a session on another machine from one UI. Linux, macOS, and Windows.

![Workspaces, Needs you, and running sessions](docs/images/hub-home.png)

## Install

```bash
cargo install --git https://github.com/johnayoung/flywheel flywheel   # Rust 1.91+; gives fw and flywheel
```

Prebuilt binaries (Linux x86_64/aarch64 static, macOS x86_64/aarch64, Windows x86_64) are on every [release](https://github.com/johnayoung/flywheel/releases). The agent CLIs (`claude`, `codex`) must be on `PATH` and logged in.

## Quickstart

The hub:

```bash
fw hub start     # detached on 127.0.0.1:7420; prints a one-time login URL
fw hub open      # this machine's browser, signed in
id=$(fw hub new myrepo --create --folder ~/code/myrepo --kind claude --prompt "Fix the failing test")
fw hub wait "$id" --until done
```

Phone or another machine: `tailscale serve --bg http://127.0.0.1:7420`, then `fw hub url --qr`. Security model first: [docs/hub.md](docs/hub.md).

The landing loop:

```bash
fw init             # set up the project and the authoring skills (writes nothing into the repo)
fw worker --once    # claim one task, run it in a worktree, verify, land, exit
fw                  # operator console
```

flywheel keeps its state under `~/.flywheel/projects/<id>/`, never in your repo. Settings: [docs/configuration.md](docs/configuration.md).

## How work lands

Each task runs on a `flywheel/<phase>/<task-id>` branch in its own worktree. When its graders pass it lands through `land = "merge" | "pr"`:

- `merge` (default): fast-forward into the worker's base. If the base moved, the branch is rebased and its command graders re-run first.
- `pr`: push and open a pull request with the grader receipts; review and CI own the merge.

`protected_paths` keeps a task from rewriting the checks it is judged by.

## Writing tasks

`fw init` installs Claude Code skills that turn an idea into verified work: `/fw-spec` (end-state success criteria), `/fw-plan` (right-sized tasks, each spined on a grader), `/fw-verify` (blind held-out oracles), `/fw-retro` and `/fw-improve` (audit a run, propose fixes), `/fw-parallel-retrofit <guide-url>` (retrofit the repo to a parallel-agentic-work guide). Specs and tasks live in the project dir; `fw spec export DIR` copies them out.

## Crates

One Cargo workspace; dependencies point one way, and core imports nothing downstream.

| Crate | Role |
| --- | --- |
| `flywheel-agents` | Agent adapters (Claude Code stream-json, Codex, Gemini), normalized events, execution hosts. |
| `flywheel-core` | One task's lifecycle: invoke, validate the envelope, verify via graders, record attempts, retry. |
| `flywheel-orchestrator` | Many tasks: prerequisite DAG, work sources, claims and leases, phases, autopilot intake, the landing seam. |
| `flywheel-worktree` | Git-worktree landing (FF-merge or PR) and the worker daemon. |
| `flywheel-container` | Docker sandbox backend (`fw worker --sandbox container --image IMAGE`). |
| `flywheel-eval` | `fw eval`: frozen task sets replayed under agent-setup variants, judged by held-out oracles. |
| `flywheel-hub` | `fw hub`: axum server, REST + WebSocket API, the embedded web UI, session telemetry. |
| `flywheel` | The `fw` / `flywheel` binaries and the operator console. |

Development: `scripts/check.sh` is the gate (rustfmt, clippy, tests). See [CONTRIBUTING.md](CONTRIBUTING.md).

## Docs

Index: **[docs/README.md](docs/README.md)**. Start with [vision.md](docs/vision.md). Every curated page is also built in: `fw docs <topic>`.

- **Hub:** [hub.md](docs/hub.md) · [reference](docs/hub/reference.md) · [workflows](docs/hub/workflows.md) · [security](docs/hub/security.md) · [API](docs/hub/api.md)
- **Operating:** [cli.md](docs/cli.md) · [configuration.md](docs/configuration.md) · [team-mode.md](docs/team-mode.md) · [autopilot.md](docs/autopilot.md) · [eval.md](docs/eval.md) · [workflow.md](docs/workflow.md)
- **Landing and isolation:** [orchestration.md](docs/orchestration.md) · [strategy.md](docs/strategy.md) · [held-out-gate.md](docs/held-out-gate.md) · [sandbox.md](docs/sandbox.md) · [work-sources.md](docs/work-sources.md)
- **Core:** [loop.md](docs/loop.md) · [task-schema.md](docs/task-schema.md) · [task-lifecycle.md](docs/task-lifecycle.md) · [persistence-tables.md](docs/persistence-tables.md)

## License

[Apache-2.0](LICENSE).

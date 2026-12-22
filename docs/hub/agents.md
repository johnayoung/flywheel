# Claude Code, Codex and Gemini

What each agent gets. Every gap names its cause: the vendor's limit, or **Flywheel** where Flywheel itself is the reason.

**Never seen live:** a real usage limit on Codex or Gemini, either of them in Docker, two real Codex logins.

<!-- generated: agents -->

## Hub sessions

Desktop and phone alike, unless a cell says otherwise. Codex below 0.156.0 is read from its screen only.

| Start | Claude Code | Codex | Gemini |
|---|---|---|---|
| Agent, model, first prompt | yes | yes | yes |
| Effort at launch | no: Flywheel does not offer it | no: Flywheel does not offer it | yes (in the model's name) |
| Permissions at launch | yes | yes | partial: agy's `plan` is not enforced; `read-only` is the hub's hook |
| Default model per role (`sessions.worker_model`, `specs.models`) | yes | partial: Flywheel has one default for all roles (`agents.codex.model`) | partial: Flywheel has one default for all roles (`agents.gemini.model`) |
| Several logins | yes | yes | no: agy has no way to choose a login |
| Resume under another login | yes | no: Codex encrypts parts of a conversation for its login (never tried with two) | no: agy has one login |
| Setup check (`fw hub doctor`) | partial: Flywheel checks neither sign-in nor a minimum version | yes | yes |
| Update from the hub | yes | yes | yes |

| Status | Claude Code | Codex | Gemini |
|---|---|---|---|
| Working, waiting on you, done, failed | yes | yes | yes |
| Ready, before the first prompt | yes | yes (read from the screen) | yes (read from the screen) |
| Current tool, subagents | yes | yes | yes |
| Commands still running after a turn | yes | no: Flywheel does not read Codex's background terminals | yes |

| Waiting on you | Claude Code | Codex | Gemini |
|---|---|---|---|
| Allow a permission from Needs you | yes | yes | yes |
| Refuse one, and the turn goes on | partial: Flywheel's card takes only yes; refuse in the session or by the phone's buttons | partial: Codex's No ends the turn | partial: agy's No ends the turn |
| Agent's own question | partial: Flywheel's card opens the session; the phone has buttons there | yes | partial: Flywheel's card opens the session; the phone has buttons there |
| `ask_operator` cards | yes | yes | yes |
| Permission rules: view, always allow, suggestions | yes | partial: Codex has no per-file rule, only command prefixes | no: Flywheel writes none; agy's own dialog can |

| Context and cost | Claude Code | Codex | Gemini |
|---|---|---|---|
| Context used, tokens | yes | yes | yes |
| Subagents' tokens and cost | yes | no: Flywheel reads only the main conversation's file | yes |
| Cost | yes | partial: Codex reports none; an estimate from list prices (`~$`) | partial: agy reports none; an estimate from list prices (`~$`) |
| Quota, and refusing a start near its limit | yes | yes | yes |
| Resume after a usage limit | yes | yes | yes |
| Terminal runs outside the hub (`fw hub capture`) | yes | no: Flywheel installs the hooks for Claude Code only | no: Flywheel installs the hooks for Claude Code only |

| Long work | Claude Code | Codex | Gemini |
|---|---|---|---|
| Hub tools: progress, ask, start, message, watch, hand off | yes | yes | yes |
| Auto-handoff | yes | yes | yes |
| Saved state and rulings after compaction | yes | yes | yes |
| Compaction point set by the hub | yes | no: Flywheel leaves Codex's default | no: Flywheel sets none; whether agy can is unchecked |
| Resume, hub restart, upgrade | yes | yes | yes |
| Queue, steer mid-turn, interrupt | yes | yes | yes |
| Replies, commands, search | yes | yes | yes |

| Working together | Claude Code | Codex | Gemini |
|---|---|---|---|
| Start, message, hand over to any agent | yes | yes | yes |
| Permissions carried from another agent | yes | partial: Codex cannot free edits and still ask about commands, so it asks about both | yes |
| Read-only reviewer | yes | yes | yes (the hub's hook: agy has no such mode) |
| Loops, fan-out, templates | yes | yes | yes |
| Specs: write, build | yes | yes | yes |
| Spec author runs without your skills | yes | no: Flywheel does not use Codex's setting for it | no: agy can switch skills off in print mode only |
| Flywheel's skills (`fw init`) | yes | yes | yes |

## Unattended runs

| Worker | Claude Code | Codex | Gemini |
|---|---|---|---|
| Run a task to landing | yes | yes | yes |
| Agent and model | yes | yes | yes |
| Effort | yes | yes | yes |
| Permission mode | yes | yes | partial: agy does not enforce `plan`, so it is refused |
| Pause on a usage limit until it resets | yes | yes | yes |
| Limit readings before it is hit | yes | yes | no: agy sends none during a run |
| Continue the conversation after a limit or worker restart | no: Flywheel's choice, a fresh one starts in the same worktree | yes | yes |
| Say | yes | yes | yes |
| Interrupt | yes | yes | yes |
| Change model mid-run | yes | partial: Codex has it as an unfinished feature and refuses some model pairs | no: agy finishes the turn on the old model |
| Context used | yes | yes | yes |
| Tokens | yes | yes | partial: agy leaves out its subagents' |
| Cost | yes | no: Codex reports none, and Flywheel does not use the hub's estimate here | no: agy reports none, and Flywheel does not use the hub's estimate here |
| Several logins (`--account`) | yes | yes | no: agy has no way to choose a login |
| Leave out your own setup (`--setting-sources`) | yes | no: Codex's app server always loads it | no: agy always loads it |
| Setup check (`fw init`) | partial: Flywheel checks neither sign-in nor a minimum version | yes | yes |

| Autopilot, evals, containers | Claude Code | Codex | Gemini |
|---|---|---|---|
| Autopilot discovery | yes | partial: Codex takes no inline subagents; one prompt covers all tiers | partial: agy takes no inline subagents; one prompt covers all tiers |
| Eval variants | yes | partial: Codex's app server always loads your own setup, so it is hashed, not swapped | partial: agy always loads your own setup, so it is hashed, not swapped |
| Permission mode of an eval variant | yes | no: Flywheel refuses the key | no: Flywheel refuses the key |
| Eval budget (`--budget`) | yes | no: Codex reports no cost, and Flywheel does not estimate it here | no: agy reports no cost, and Flywheel does not estimate it here |
| Reader of eval transcripts | yes | no: Flywheel uses Claude Code only; Codex's read-only sandbox could hold one | no: agy cannot be limited to reading |
| Run in a container | yes | yes (a login of its own, or a key) | partial: Flywheel takes a key or Google Cloud login; the plan login there is untested |
| `--account` in a container | no: Flywheel refuses it; set the token variable | no: Flywheel refuses it; set `FLYWHEEL_CONTAINER_CODEX_HOME` | no: agy has no way to choose a login |

More: [hub-workflows](workflows.md), [hub-internals: Agent status](internals.md#agent-status), [agent-harness](../agent-harness.md), [eval](../eval.md), [containers](../container-backend.md#codex-and-gemini).

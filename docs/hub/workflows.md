# Hub workflows

## Scripting agents

```bash
id=$(fw hub new demo --kind claude --name fixer)
fw hub wait "$id" --until idle --timeout 60
fw hub send "$id" $'Fix the failing test in src/lib.rs\n'
fw hub wait "$id" --until done --changed --timeout 900 || { fw hub read "$id"; exit 1; }
fw hub commands "$id" --last > next.sh  # its newest shell block
```

`wait`: 0 met, 124 timeout, 1 error or ended. `--changed`: only statuses begun after it started. `--until idle` accepts `done`; `exit` prints `exited N` / `killed (SIG)`; `--timeout 0`: once; `--until blocked`: a prompt.

## Agent launcher

- **New session** (`Alt N`): pick an agent, say what to do, `Ctrl Enter`. The rows under the prompt are what it will get; one that differs from your default is lit, wider permissions are red. The last agent, folder, model, permissions and login come back per workspace; permissions that warn never do, and a default changed in Settings since wins.
  **Quota**: what the login has left, last read from its sessions; an agent's start is refused at 5%, yours opens. `Escape` keeps the typed prompt and agent for the next open, Cancel drops them.
- **Resume** (`--resume ID`, `--continue`, the dialog's **Conversation**): a new session resumes a folder's Claude Code, Codex or Gemini conversation (`fw hub conversations WS --kind K`) none has open; relaunch, restarts resume their own.
- **Accounts**: Settings > Agents or `fw hub account add work`, then `--account work` or the dialog's **Login** (per workspace and agent; rows: `@work`). An account is one agent's only; agy cannot switch, so Gemini has none.
  - Claude: a token from `claude setup-token`, run as the other account; Claude's `env` setting outranks it.
  - Codex: `add work --agent codex` prints the `CODEX_HOME=... codex login` to run; `account check` says if it took. Settings, conversations, skills and rules stay the ones in `~/.codex`; plugins and MCP logins are the login's own.
  - A Codex conversation resumes only under its own login; for another, `continue SESSION --prompt TEXT --account NAME`.
- **First prompt** (`--prompt`, 32 KiB): create only. **Model**: `claude --model` / `codex -m` / `agy --model` ; `--effort` for Claude and Codex (in agy's model names).
- **Permissions**: Claude `--permission-mode` (`bypassPermissions` warns, marks it `unchecked`); Codex `-a` approval, `-s` sandbox; Gemini `default` (asks), `accept-edits`, `auto`, `plan` (an instruction, not enforced), `read-only` (the hub's hook, below), `dangerously-skip-permissions` (unset, agy itself approves edits and safe commands); reapplied on relaunch and restore.
- **Templates** (per workspace): kind, prompt, model, permissions, worktree; a taken name needs `--replace` or `--edit`. Launch: palette, `new --template NAME` (flags win). Defaults: `[agents.*]`.

## Suggested commands

Fenced blocks, **exactly as written**.

- Sources: Claude's transcript (or Stop hook's `last_assistant_message`), Codex's rollout, else its `notify` payload, agy's `transcript_full.jsonl`; tailed each second and hook report; newest 500 kept.
- Shell blocks: `bash sh zsh shell console fish ...`, or untagged ones starting like a command; `console` keeps only commands.
- In-session commands (Claude Code's `!` bash mode): an inline `` `! cmd` `` or a block of `! cmd` lines is a shell command; Copy/Send drop the `!`.
- Send pastes (bracketed if enabled), Send + Run adds Enter; multi-line without bracketed paste: 409. `--copy`: OSC 52, over SSH too (tmux: `set -g set-clipboard on`).
- **Commands drawer** (`Alt C`): newest first; Send goes to the companion shell. Keys: `j`/`k`, `c` copy, `1`-`9` card, `s` send, `Shift S` send + run.
- **Replies**: every assistant message as written (newest 100, 64 KiB each). `Alt Y` copies the last; the Replies tab, one whole or by block; panes: hover copy.

## Usage and cost

- From transcripts (Claude `message.usage` incl. subagents, Codex `token_count`, Gemini per reply) at list prices (unknown models: tokens only); ~1-2% under Claude's. Codex and Gemini report no cost: an estimate, shown `~$`.
- Header meter, sidebar, `fw hub ls`; 62 days a session.

## Worktrees and companion shells

```bash
fw hub new WS --kind claude --worktree fix-retry [--base main]  # git worktree add -b <prefix>fix-retry ../<repo>.worktrees/fix-retry
fw hub kill fix-retry --rm --remove-worktree
```

- A sibling of the **main** checkout; base `--base`, else the current branch; bad names, taken dirs or branches refused. Removal: 409 while another session uses it, or (no `--force`) over unsaved/unmerged work; the branch goes only if nothing is lost.
- **Companion shell**: one per agent, in its dir (`Alt \``, drawer, API), closed with it; the `shell`/`agent` pill flips.

## Review

Any session in a git folder: pill `review`, `Alt G`, `fw hub review`. Base: the worktree's, else upstream (`--base`). **Every action is planned first**, then run by its `fingerprint`.

| Action | Runs | Refused when |
|---|---|---|
| Commit all | `git add -A` (but ticked files); `git commit -F -` (hooks run) | what `add` staged differs from the plan |
| Push | `git push <remote> <planned HEAD>:refs/heads/<B>` | no remote; never forced |
| Open PR | `gh pr create --base --head B --body-file -` | not pushed / out of sync, no `gh` auth |
| Rebase onto base | `git rebase <base>` in the worktree | uncommitted changes (conflicts stop; Abort) |
| Merge into base | `git -C <main checkout> merge --ff-only <planned commit>` | main checkout dirty or off base, not a fast-forward |

- **Commit all** checks every changed path. Ticked: `generated` (`node_modules/`, `__pycache__/`, `.venv/`, `*.egg-info/`, `.pyc`, a dir with `CACHEDIR.TAG` or `pyvenv.cfg`, `target/` by `Cargo.toml`);
  `secret` (`.env*`, keys by name or content, credentials, `*.tfvars`), `personal` (`.claude/settings.local.json`, `CLAUDE.local.md`), `junk` (`.DS_Store`, `*.log`). Unticked: `build` (`dist/`, `build/`, `coverage/`, `venv/`, other `target/`), `large` (5 MiB+).
- No git identity: refused before staging; a failed step restores the index. **Merge** and fan-out **pick** refuse a branch adding a ticked kind (`--include-suspects`).
- "Ask the agent" pastes a commit or conflict prompt (runner: argv, no shell, one per repo).

## Pull requests and CI

A branch with a PR: a badge on its row (`#7`, checks), a PR section in Review, `fw hub pr SESSION`. All via `gh` (missing or signed out: says why).

- **Asked** per (folder, branch) by head (`gh pr list --head B`), if pushed, not default: checks running 1 min, open or none 5 min, merged/closed 30 min; at once after our actions or Refresh. 30 gh calls/min; rate limit: 15 min pause.
- **View log**: `gh run view --job J --log-failed`, last 400 lines, redacted.
- **Ask agent to fix CI**: failing checks + the log's last 150 lines, pasted at rest, else queued. One ask per PR waits (newer replaces), dropped once checks pass or the PR closes; not re-pasted in 5 min.
- **Re-run failed** (`gh run rerun R --failed`), **Ready** (`gh pr ready`),
  **Merge** (`gh pr merge N --<method> --match-head-commit SHA`, the repo's default method): planned, fingerprint-checked against a GitHub re-read (unreadable: refused). Refuses closed, draft, conflicting; failing or running checks, changes requested, review required: only with `--force N`.
- **Events** `pr.checks_failed`, `pr.checks_passed` (from running or red), `pr.review_changes_requested`, `pr.merged`.

## Handoff and peer review

- **Send to agent** (`fw hub handoff FROM TO`, `handoff.send`): a selection, message, block, or diff to another agent (any workspace or machine), one editable prompt.
- **Shell output to agent** (`Alt O`, a shell's header **to <agent>**, pane menu, `fw hub handoff SHELL AGENT --output`): the last command's output, else the last 200 lines; a companion shell: its own agent.
- **Ask for a review** (`fw hub ask-review`, Review drawer, `review.ask`): a read-only reviewer of the other kind (`review.reviewer`; Claude `read-only`, Codex `-a never -s read-only`, Gemini `read-only`) in the author's worktree, given `git diff <base>...HEAD`; one per author. Model: `--model` > author's > `agents.<kind>.model`.
- **Gemini `read-only`**: agy has no enforced mode, so the hub's `PreToolUse` hook refuses edits (its artifacts dir excepted), unknown tools, and any command not known to only read; reads in the work run, others ask. No hook (none written, `report_command` off): not started.
  Its folder is trusted for that session only when it is a `request_review` reviewer in a worktree the hub cut from a repo whose main checkout is itself in agy's `trustedWorkspaces`; else agy asks.
- **Send findings to <author>** pastes the reviewer's latest reply back; closing the author closes its reviewers.

## Verified fan-out

One prompt to 2-6 agents, each in its own sibling worktree from **the same base commit**, graded by commands the **hub** runs.

```bash
id=$(fw hub fanout new demo --prompt "Fix the flaky retry test" \
  --agent claude:opus --agent claude:sonnet --agent codex:gpt-5.1-codex \
  --grader 'unit=cargo test -p retry' --grader ~/oracles/retry-check.sh --permission-mode acceptEdits)
fw hub fanout wait "$id" --timeout 3600; fw hub fanout show "$id" -v
fw hub fanout fix "$id" c3 --yes  # c3's failing grader output to its agent
fw hub fanout pick "$id" c1 --yes [--rebase]
fw hub fanout cleanup "$id" [--force] --yes
```

- **Agent claims are untrusted**: a finished turn only queues grading; graders' exit codes decide.
- **Graders are held out of the prompt only**: `--protect` a tracked grader's inputs (a change fails) or keep it outside the repo ([held-out gate](../held-out-gate.md)); absolute-path scripts are pinned by hash.
- Grading: flywheel-core's runner (in order, `/bin/sh -c`, exit 0 passes, `--timeout` 900 s each, first failure stops); 2 at once. Rank: passing (smaller diff, then cost), failing, stale, grading, ungraded; a no-change pass: not pickable.
- **Pick** needs a fresh pass on a clean tree (untracked files the graders made, unchanged since, do not count; nothing is deleted) at exactly the graded commit, then ff-merges it (plan + fingerprint); base moved: `--rebase` (grades again).
- **Cleanup** removes losers' worktrees and sessions (unique work: `--force`; `--stop-only` keeps worktrees); `rm` forgets. 50 max.

## Fan-outs and flywheel tasks

A folder with a flywheel **directory** work source:

```bash
fw hub fanout promote "$id" --reference c1  # dry run
fw hub fanout promote "$id" --reference c1 --yes  # writes <project>/tasks/active/NN-<slug>/<slug>-<tag>.json
fw hub fanout new demo --from-task fix-retry --agent claude:opus --agent claude:sonnet
```

- **Promote** to land via `fw worker` (refused after a pick or for a used id): goal (`--goal`, seed task's, else prompt's first line), prompt -> `context.notes`, graders -> `command`, `--protect` -> constraints, `--reference` (winner, else leader). Then **Run <id> with worker here**.
- **Fan out this task** (Flywheel panel): prompt = its goal, context; graders = its command plus **held-out** graders, added server-side (none/unreadable: refused). A prompt naming a held-out grader is refused; Ask to fix says only that one failed.

## Flywheel panel

Repos flywheel knows (project id) get the verified loop, read-only (`--no-flywheel`: off); state: `$FLYWHEEL_HOME/projects/<id>/`. Untrusted `.flywheel.toml`: shows `fw trust`. **Postgres DSN:** `store`, else hub env.

- Phases, tasks, `plans` (verified/total, spend), live runs, 12 newest runs + receipts, worker and autopilot liveness, claims, alerts (**Needs you** until **Mark seen**). Open: chip badge, `Alt F`, palette.
- **Start worker here**: `fw worker` in a split; a task's **run**: `fw worker --task <id>` (offers unmet prereqs); pick its agent, login, model, effort (`fw hub worker FOLDER --agent --model --effort --account`; default: project's); `queued in <session>`: a scoped worker runs it. **Output**: `fw show`, redacted.
- **Autopilot** (`fw hub autopilot`): **Start** (confirmed: lands unattended; same picks) = `fw autopilot` in a session; stop = Ctrl-C; pause/resume = `--pause|--resume`.
- Shown: tier verdicts, newest deciding cycle (emitted, dropped + why), 20 newest decisions, parked gates. **Approve** / **Deny** = `fw approve` / `fw reject` pinned to the gate (one per gate; deny takes feedback), each an audit row.
- **Evals** (`fw eval`): runs, progress, spend; **open**: each variant vs baseline (interval, MDE, verdict), the task x variant grid, a trial (verdict, trace, diff, oracle log).
- A linked worktree reads its own store; `github*` sources: unlisted. Watcher per folder (stat 2s, re-read 15s).
- **Audit**: start/end (exit, last reply), merge, review, PR, handoff, fan-out grades, approvals: `hub.*` rows in the folder's project store (`fw audit --project`), if any.

## Loops

A goal the hub drives (`fw hub loop new`, rail **Loops**): each iteration a fresh `loop-NAME` worktree session; after its turn the hub commits and runs the oracle (shell checks it holds; `--held-out` ones never shown): kept if more deliverables pass, else reverted. Files the oracle made are not committed as work.
Stops: all deliverables pass, `--iterations`, `--quota` (weekly), `--stall`. Rows keep receipts (fetches, edits, commands); `note` steers the next. Claude's repo trust is copied to it; none: it stops.

## Prompt queue

Per agent session, prompts the hub types itself, in order: `fw hub queue add api --when idle "now the changelog"`.

| | |
|---|---|
| `--when` | `done` (default): at rest (turn finished, or awaiting a first prompt); `idle`: at rest and viewed; `blocked-cleared`: at the front, blocked, answered, finished |
| Never | `working`, `blocked`, `unknown`; within 1.5 s of the rest or `queue.typing_quiet` of typing; during a grading, handoff, review, or edit |
| Drafts | text left in the agent's input line holds it (keys answering a prompt don't count) |
| One at a time | the next waits for a rest begun after the last delivery (bracketed paste, Enter); 20 delivered kept |
| Exactly once | `sending` saved before the paste, `delivered` after; a crash between: the transcript decides (`reconciled`) or it is pending again |
| Stalls | agent exited, paste refused, or no turn in 120 s (`queue.stalled`), until resumed or relaunched. A prompt with no turn and not in the transcript was lost: typed again once first |
| Order | drag, up/down, `queue move`; pending editable; 50 pending, 64 KiB each |

**Watches** (`fw hub watch add lead --on 'children state=done|failed' --prompt ...`, `watch`/`unwatch` tools, the Queue drawer): a match queues the prompt, events, cursors into the owner. Stuck lease: `children kind=lease`. Re-arming replaces.
Matches within `--window` (3 s) or while it waits join it. A child's newest replaces its older. `--pace` holds finished turns (default 0); asking, blocked, failed, a child's check firing, or a child dying (not a relaunch or a requested end) wakes at once.
Never its own events, nor a turn that only acknowledged its `message_session` `fyi` (no work); ends with its owner. Time watches (`--at`, `--every` 5m+) fire by clock, survive restarts, and pass to the owner's successor, whose wake names who armed them and when (`inherited_from`); a passed children watch gets the default prompt.
**Checks** (`--check CMD`, `--every` 1m+): the hub runs it; wakes on `--check-on` `change` (default), `fail`, `pass` (once), or expired credentials, also a Needs you row (**Logged in** reruns it).

**Leases** (`lease` tool, `fw hub lease`): shared or exclusive, a ttl, a fair line per resource; a wait past 50 s: granted by prompt. Ends: release, ttl, holder end, `break`. An exclusive ask inside its holder fails at once.

**Session role** (`fw hub role [--json]`): whom this session answers to, per the hub now; its helpers share it. `top-level` exit 0, `worker: answers to NAME (id ID)` 1, hub not answering 3, no hub session 4. A full gate runs only on 0.

**Stuck leases**: held past `max(3x p90, p90+10m)` (1 h, no history) while one waits: a Needs-you hold (Release: break + SIGTERM its group; Keep waiting), STUCK, `lease.stuck`.

**Reviews** (`record_review` / `check_reviewed` tools, `fw hub verdict`): a verdict on `base..head`, kept once (`follow_up_of`: re-review). `request_review`: a reviewer child at head; its verdict is its closing message. Covered: a READY tip (or low-only READY_WITH_CHANGES), no later NOT_READY, not its author's.
One per milestone; re-asked: next round (3, then the operator). Inspector: its branch's coverage.

**Broadcast**: one prompt to many agents (Ctrl-click rows, **Send to all agents**, palette, `fw hub broadcast`): each sent now if its queue would deliver, else queued or refused (why). `--header` names recipients.

## Activity

What happened, newest first: palette **Activity**, the header pill, `fw hub activity` (24 h: digest, then timeline; `--since last-seen`: since this CLI last looked).

- **Rows**: plugin events (`status.changed` only to `blocked`), `turn.finished`, `commands.suggested`, `usage`, `plugin.ran`, `hub.stopped`, `build.swept`, `build.sweep_short`, `build.worktree_reaped`. A row opens its object.
- **Kept** in `activity.jsonl` (1 MiB or weekly, 30 days): kind, ids, names, short facts; never output, prompts, commands, paths; tokens `[redacted]`.
- **Event log** (`fw hub tail [-f]`): every telemetry, label, and hub event (the rows above, `status.changed`, `queue.*`, `decision.made`, `flywheel.changed`) in arrival order, 30 days, by opaque cursor; a collector's holds every hub's.
- **Filters** (FILTER: `state=done|failed children=lead team=web kind=review`): session, ws, state (events that moved a session there), labels (now, or either side of a change), kind or family. `fw hub wait --fleet FILTER` blocks for one.
- **While you were away** (10+ min): turns done, blocked now, fan-outs graded, commands suggested, cost. **Machines**: asked at once (4 s each), merged; silent: `partial`.

## Fleet and work

Per session: turns, calls, subagents, plan, waits, context, cost, rate limits (`telemetry.db`, 30 days; `eval=`/`fw.eval=` labelled, last 20 saves, rulings: kept), folded in.

- **Fleet** (`fw hub fleet [--lanes|--work]`): lanes (needs you, moving, waiting, finished, idle), **Work** (per lead: commit headline, reviews), list, **Insights**, **Map**, **Velocity**; header: build slots, bound, disk, last sweep (`fw hub budget`), artifacts (`fw hub artifacts`; an ended dir's **Contents** deletes an entry).
- **Map** (`fw hub map`): components at HEAD (package, first `src/` module), imports, cycles; a session's changed files bind it at its stage (claimed, changing, committed, reviewed); two on one: contested. Commit drift: imports added, cycles made.
- **Velocity** (`fw hub velocity`): first-parent landings; reworked: a 14d fix/revert edits 3+ non-.md lines (escaped >24h); **Enforced rules** (non-judgment links), **Verifying** spend share, **Scorecard** (7d vs 7d, regressions shown).
- **Needs you** (sidebar, `fw hub inbox`/`holds`/`needs`): blocked, `asking` (closing question, `ask_operator`); cards: session pane, sheet (heading; `J` `K`), start screen. A Codex permission takes Yes or No here; No ends its turn. Holds: kind (`needs_input` `awaiting_approval` `permission` `gate` `spec`) + cause; alike ones fold. Kept: `fw hub decisions`.
- **Pinned answer**: a turn you prompted pins its closing message over the terminal.
- **Inbox**: an ask answered before (same cause, 7d) offers **Same answer**; **Later** snoozes it an hour hub-wide (`holds --snooze`).
- **Handoffs**: the `handoff` tool (`prompt`, `name`?, `reason`?) saves one: a Needs you row to **Start** (**Review** edits) or **Dismiss**. `fw hub continue SESSION [--handoff ID]` starts one, linked; refused while a successor runs unless `--another`; its queue moves there. Prompt: 1500 chars + hub note (max 3000; shown): ask, led count, watches, steps, whole state, rulings (cited first).
- **Auto handoff** (hub.toml `handoff.*`): past `soft_pct` (85%) of its window (or lower `soft_tokens`, if set) a session is told once to `save_state`; at rest, no ask or queued message, after a finished step (past `hard_pct` 95%/`hard_tokens`: any rest), the hub replaces it with `NAME-N`; event `handoff.auto`. Live-led worker: past hard, not done with its plan finished; successor keeps the lead.
- Automatic successors get the launch goal or first operator prompt and latest `/persistent` objective as history. Start a message with `pause`, `stop` or `cancel` to suspend work across handoffs until an explicit `resume`. At rest, account for the whole objective with `save_state` text and `disposition` (`complete`, `paused`, `blocked`, `outstanding`).
- **Handoff quiet** in the sidebar flags open steps or an unresolved persistent objective after a turn settles without work, a blocker or a wakeup. A children watch alone cannot wake an agent without children. The warning clears as conditions change and never restarts work.
- **Compaction**: at 400k: Claude `--autocompact`, Codex `model_auto_compact_token_limit` (or yours; under 445k windows its own 90%), agy `AGY_CLI_AUTO_COMPACT_OVERRIDE` (or yours); after, the hub restores a children count, watches, open ask, rulings, saved state, a reload hint.
- **Mid-turn**: a lead's message to its working child, or any `priority` one, goes in at once: Claude Enter (next tool call; `priority` or Haiku: Ctrl-X Ctrl-S on CLI 2.1.281+, else after the turn), Codex Enter (steer). Never while ending, compacting, typed into; others wait.
- **Fencing**: while a successor runs, the old session may only read, message it, hand off, end; messages to it go there.
- **Rulings** (`record_ruling`: `topic` replaces, `retire` drops, `scope` `once` never passes on, `link`+`enforced_by`+`pointer` names the check; unlinked: debt (inspector, `fw hub rulings`)) and **saved state** (`save_state`: 1500 chars) pass on handoff.
- **Asks**: `decide`, approvals need `context`, `recommendation`; several: typed `questions` (1-8; `choice` `multi` `confirm` `text` `output`), not numbered prose (refused; a closing message's: `text`).
- **Agent starts**: `start_session`: a linked session as the caller (agent, perms; `agent`: another, see Across agents; `account`; `top_level`: a root; `folder`: a workspace folder or a git worktree of one; `workspace`: another (name or id; its first folder)); `session_status`, `list_sessions`. A child does one job, reports via a `children` watch, is ended (idle `close_idle_after`: hub).
  Policy (pane menu, `fw hub starts --policy`, `agent_starts.policy`): `ask`, `allowed`, `off`; `[agent_starts]` limits; `fw hub new` in an agent obeys it. Account quota: refused at 95% of a window, noted from 80% (`session_status`).
- **Across agents**: `agent` (`claude`, `codex`, `gemini`) on `start_session`, `handoff`, `replace_session`, `request_review`, `fw hub continue`. The other agent gets its own default login and model (one of another agent's is refused), and the nearest permissions not wider; the reply names them:

  | Starter's level | Claude | Codex | Gemini |
  |---|---|---|---|
  | read-only: `plan`; `never`+`read-only`; `read-only` | `plan` | `never`, `read-only` | `read-only` |
  | asks: unset, `manual`, `dontAsk`; `untrusted`, `read-only`; `default` | `manual` | `on-request`, `read-only` | `default` |
  | edits: `acceptEdits`; `workspace-write`; `accept-edits` | `acceptEdits` | `on-request`, `read-only` (narrower) | `accept-edits` |
  | auto: `auto`; `danger-full-access`; `auto` | `auto` | `on-request`, `workspace-write` | `auto` |
  | unchecked: `bypassPermissions`; `never`+`danger-full-access`; `dangerously-skip-permissions` | same | same | same |

  A reviewer of another agent, and any Gemini one, is always read-only and records its verdict without a report file: Claude (`read-only`: no edit tools, never asks) and Gemini by the hook, Codex by its sandbox.
- **Agent ends**: `end_session` (`graceful`: `final_prompt` at turn end; `at_rest`; `to` itself: `at_rest` after its turn; caller told only of surprises); `replace_session` (successor first; `agent`, `model` may change; itself: no `final_prompt`, successor takes owner/children/watches/rulings/state). Never mid-flight or over another's `ask_operator`; past `wait_minutes` (20, max 120): off.
- **Close** (`end_session` `dry_run`/`close`, `fw hub close`, Close dialog) checklist (merged?, dirty, untracked, `target/` present, sharers): `remove` if clean and unshared (branch kept unless merged); `clean` own `target/`, `report` kept; `session` remove (default unless work at risk, a refused step, an open ask, a failed exit, or a kill; agent ends also dropped at hub start); rechecked.
- **Specs** (tools `spec_start` `spec_ask` `spec_draft`, Specs view): `spec_start` `{request, folder?}` (Agent starts rules) shows its poster. `spec_ask`: one question per ambiguity (none: straight to `spec_draft`), each with a recommended and a simplest option; answers and discussion come as prompts. **Scrap** (before Approve) ends its session and deletes it; "start over" refills the request.
  A spec session runs with skills off (`--disable-slash-commands`; Codex `skills.include_instructions=false`), no auto-memory, and no lead instructions.
- **Draft** (`spec_draft`): a short what-doc: `name`, `outcome`, `scope_in`, `scope_out`, `criteria` `{id, text}` in the operator's terms; a new call adds a version. Its author and builder can be any agent (builder default: the author's). **Revise** restarts an authorless unapproved spec.
- **Approve** asks once, exports `NNNNN-FEATURE-<name>.md`, and starts one top-level session `build-<name>` in the spec's folder: it plans, uses workers, lands through the repo's normal path, and reports to the operator. The Specs view links it; **Start build** starts another when none runs; **Reopen** while none runs.
- **Adopt** (`adopt_worktree`, `fw hub change`): a plain-git worktree tracked as if started (base: reflog, upstream, or the repo's branch).
- **While ending**: its queue is held (senders told), then passed to a successor (else dropped); answers name what dies and dirty work (kept).
- **Who may**: any agent ends, replaces, gives any running agent at once (owner told; a replace under `ask`: **Approve**), not itself; force: `fw hub kill`. `give_session` (`operator`: a root); `queued_messages`/`cancel_message` (own); `message_session` `priority`, `topic`: replaces your unread one (reply quotes it), else `superseded: T`; none: joins it.
- **Labels**: `key=value`, one per key (`fw hub label`, `label` tool, `--label`); `--if V`/`--if-unset` claim. The hub's: `fw.kind`, `fw.parent` (`_hub`), `fw.change`, `fw.pr`, `fw.verified`, `fw.state` (live). Sidebar: group-by, `label:` filter.
- **Captured runs** (`fw hub capture install`): `claude -p`/SDK/terminal runs roll up by hub session or `FLYWHEEL_BATCH` (`fw worker`'s); over `_BUDGET`: flagged.
- **Work** (**work** pill, `fw hub fleet SESSION --turns`): live **map** (stations open; turns replay); plan; per turn a call strip, files, commands, cost, ending. Rows: call or thinking, age.
- **Progress**: observed (turns, subagents, calls) and declared (todo or task tools, Codex's plan, `report_progress`): a claim, no percentage.
- **Capture**: Claude Code hooks POST to the hub (a process per event only for `SessionStart` before CLI 2.1.322, or under `allowedHttpHookUrls`); its status line: context, cost, quota. Codex: hooks, its rollout (context, cost, quota); Gemini: hooks, status line. Hub tools over MCP.
- **Many hosts**: `[telemetry] upstream = "NAME"` batches events to that machine (`fw hub machine add`); its Fleet lists all hubs' sessions. `start_session` `machine` (`auto`: idlest): the child runs there from your pushed branch (`allowed`; machines both ways, its upstream yours); message, status, end it (no `force`); it starts none.

## Digests

Off until `hub.toml` `[digest] times` is set ([hub-reference](reference.md#hubtoml); or Settings > Digest).

- **Says**, since the last, per workspace: turns done, agents blocked, fan-outs graded (winner/leader), PRs red/green/merged, autopilot decisions and waiting gates, queue stalls, spend today and this week; then the top 3 needs-you, linked.
- **To** `channels`: `push` (notify.toml; names and counts only, the 3 as ntfy buttons), `browser` (a card; with alerts on, a notification), `plugin` (`digest.ready`). Empty: skipped (`quiet_if_empty`). `delivery.channels`: only those that heard it.
- **Once per slot** per local date (DST-safe), in `digest.json` under a lock. Missed while down: sent on start within 2 h, else skipped; a new schedule owes nothing earlier. Claims expire in 5 min.

## Permissions

Palette **Permissions: FOLDER**, `fw hub perms show`.

- **View**: Claude Code sources highest first (managed `/etc/claude-code` + `managed-settings.d`, the hub's `--settings` + `--permission-mode`, local, project, user) with each rule; Codex trust, `approval_policy`, `sandbox_mode`, `rules/*.rules`, sources; agy's `settings.json`.
- **Always allow** (why?, quick answers' `always`, the sheet): the request from the `PermissionRequest` hook, else the dialog on screen, as the narrowest rule (`Bash(cargo test -p app *)`: program, subcommand, scoping flags; else the exact command; one per command of a line).
- Written to `.claude/settings.local.json` (warned when tracked; `--gitignore`) or, opt-in, user. Preview: file, diff, sentence, an overriding deny/ask. Atomic; Yes is typed only if the dialog on screen is that request; the rule is typed back to confirm.
- **Never proposed**: every command, `rm`, `sudo`, `curl`/`wget`, interpreters, `git push` (also `git -C dir push`), `git *`, `cp`/`mv`/`tee`/`sed`/`awk *`, `gh pr merge`, `fw`/`flywheel`, `find *`, exec subcommands (`npm exec`, `git rebase`), `timeout 5 *`, whole MCP servers, pipes into a shell,
  substitutions, `&&` `;` `|`, writes outside the repo or to `.claude/` `.codex/` `.git/` `.gitmodules` `.mcp.json`.
- **Suggestions**: `permission-requests.jsonl` (0600, 30 days; rules only) per repo.
- **Codex**: prefix rules to `.codex/rules/default.rules` (loaded once trusted) or `~/.codex`; `trust_level` in `$CODEX_HOME/config.toml`, `approval_policy` / `sandbox_mode` in `.codex/config.toml`.
  Typed back: `never`, `danger-full-access`, trusting a project whose `.codex/` holds those, a dangerous rule, `notify`/`mcp_servers`/hooks; a symlinked `.codex` is refused. Writes log and emit `perms.allowed`.
- **Gemini**: `command(cargo test)`, `write_file(/path)`, `read_file`, `read_url(host)`, `mcp(server/tool)` to agy's one `settings.json` (every project; sessions started after); other forms are left to you.

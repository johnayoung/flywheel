# Hub workflows

Front door: [hub](../hub.md).

## Scripting agents

```bash
id=$(fw hub new demo --kind claude --name fixer)
fw hub wait "$id" --until idle --timeout 60  # agent up, waiting for a prompt
fw hub send "$id" $'Fix the failing test in src/lib.rs\n'
fw hub wait "$id" --until done --changed --timeout 900 || { fw hub read "$id"; exit 1; }
fw hub commands "$id" --last > next.sh  # newest shell block it suggested
fw hub new demo --name build -- sh -c "$(cat next.sh)" && fw hub wait build --until exit  # or send it to a shell
fw hub wait "$id" --until blocked --timeout 5 && fw hub read "$id"  # 0: it waits on a prompt
```

`wait`: 0 met, 124 timeout, 1 error (or session ended). `--changed`: only statuses begun after it started. `--until idle` accepts `done`; `exit` prints `exited N` / `killed (SIG)`; `--timeout 0`: check once.

## Agent launcher

- **Resume** (`--resume ID`, `--continue`, the dialog's **Conversation**): a new session resumes a folder's Claude Code or Codex conversation (`fw hub conversations WS --kind K`), unless a running one has it open. Relaunch and restarts resume a session's own.
- **Accounts** (Claude): `claude setup-token` as the other account, Settings > Agents (or `fw hub account add work`), then `--account work` or the dialog's **Account** (per workspace). Spawns get `CLAUDE_CODE_OAUTH_TOKEN` (rows show `@work`); Claude's settings `env` outranks it.
- **First prompt** (`--prompt`, 32 KiB): first user turn, create only. **Model**: `claude --model` / `codex -m`.
- **Permissions**: Claude `--permission-mode` (`bypassPermissions` warns, marks it `unchecked`); Codex `-a` approval, `-s` sandbox; reapplied on relaunch and restore.
- **Templates** (per workspace): kind, prompt, model, permissions, worktree; a taken name needs `--replace` (all) or `--edit` (given flags). Launch: palette, `new --template NAME` (flags win). Defaults: `[agents.*]`.

## Suggested commands

Fenced blocks from the agent's own record, **exactly as written**.

- Sources: Claude's transcript (or the Stop hook's `last_assistant_message`, so blocks are in before `done`), Codex's rollout, else its `notify` payload. Tailed per second and per hook report; newest 500 per session kept.
- Shell blocks: `bash sh zsh shell console fish ...`, or untagged ones starting like a command; `console` keeps only commands.
- In-session commands (Claude Code's `!` bash mode): an inline `` `! cmd` `` or a block of `! cmd` lines is a shell command; Copy / Send drop the `!`.
- Send pastes (bracketed if enabled), Send + Run adds Enter; multi-line without bracketed paste: 409, use Copy. `--copy`: OSC 52, over SSH too (tmux: `set -g set-clipboard on`).
- **Commands drawer** (`Alt C`): newest first; Send targets the companion shell (opened as needed). Keys: `j`/`k`, `c` copy, `1`-`9` a card, `s` send, `Shift S` send + run.
- **Replies**: every assistant message as written (newest 100, 64 KiB each). `Alt Y` copies the last; the Replies tab copies one whole or by block. A reply in an agent's pane (not a tool call) has a hover copy.

## Usage and cost

- From transcripts (Claude `message.usage` incl. subagents, Codex `token_count`) at list prices (`usage.rs` `PRICES`; unknown models: tokens only); ~1-2% under Claude's (side calls untranscribed).
- Header meter, sidebar, `fw hub ls`; 62 days per session.

## Worktrees and companion shells

```bash
fw hub new WS --kind claude --worktree fix-retry [--base main]  # git worktree add -b <prefix>fix-retry ../<repo>.worktrees/fix-retry
fw hub kill fix-retry --rm --remove-worktree  # refused if work would be lost, unless --force
```

- A sibling of the **main** checkout; base `--base`, else the current branch; bad names, existing dirs or branches refused. Removal: 409 while another session uses it, or (no `--force`) over unsaved or unmerged work; the branch goes only if nothing is lost.
- **Companion shell**: one per agent, in its dir (`Alt \``, the drawer, the API), closed with it; the `shell`/`agent` pill flips.

## Review

Any session in a git folder: pill `review`, `Alt G`, `fw hub review`. Base: the worktree's, else upstream (`--base`). **Every action is planned first**, then run by its `fingerprint` ([hub-api](api.md#review-handoff-peer-review)).

| Action | Runs | Refused when |
|---|---|---|
| Commit all | `git add -A` (but ticked files); `git commit -F -` (hooks run) | what `add` staged differs from the plan |
| Push | `git push <remote> <planned HEAD>:refs/heads/<B>` | no remote; never forced |
| Open PR | `gh pr create --base --head B --body-file -` | not pushed / out of sync, no `gh` auth |
| Rebase onto base | `git rebase <base>` in the worktree | uncommitted changes (conflicts stop; Abort) |
| Merge into base | `git -C <main checkout> merge --ff-only <planned commit>` | main checkout dirty or off base, not a fast-forward |

- **Commit all** checks every changed path. Ticked: `generated` (`node_modules/`, `__pycache__/`, `.venv/`, `*.egg-info/`, `.pyc`, a dir with `CACHEDIR.TAG` or `pyvenv.cfg`, `target/` by `Cargo.toml`);
  `secret` (`.env*`, keys by name or content, credentials, `*.tfvars`), `personal` (`.claude/settings.local.json`, `CLAUDE.local.md`), `junk` (`.DS_Store`, `*.log`). Unticked: `build` (`dist/`, `build/`, `coverage/`, `venv/`, other `target/`), `large` (5 MiB+).
- No git identity: refused before staging; a failed step restores the index. **Merge** and fan-out **pick** refuse a branch adding a ticked kind unless `--include-suspects`.
- "Ask the agent" pastes a commit-message or conflict prompt. Runner: argv, no shell, deadlines, one action per repo, logged.

## Pull requests and CI

A branch with a PR: a badge on its row (`#7`, checks), a PR section in Review, `fw hub pr SESSION`. All via `gh` (missing or signed out: the section says why).

- **Asked** per (folder, branch) by head (`gh pr list --head B`), if pushed, not default: checks running 1 min, open or none 5 min, merged/closed 30 min; at once after our actions or Refresh. At most 30 gh calls/min; a rate limit pauses 15 min.
- **View log**: `gh run view --job J --log-failed`, last 400 lines, escapes stripped, secrets redacted (Activity's rules).
- **Ask agent to fix CI**: failing checks + the log's last 150 lines, pasted at rest, else queued. One ask per PR waits (newer replaces it), dropped once checks pass or the PR closes; not re-pasted within 5 min.
- **Re-run failed** (`gh run rerun R --failed`), **Ready** (`gh pr ready`),
  **Merge** (`gh pr merge N --<method> --match-head-commit SHA`, the repo's default method): planned, fingerprint-checked against a GitHub re-read (unreadable: refused). Refuses closed, draft, conflicting; checks failing or running, changes requested, review required: only with the number typed back (`--force N`).
- **Events** `pr.checks_failed`, `pr.checks_passed` (from running or red), `pr.review_changes_requested`, `pr.merged`; a hub start announces nothing.

## Handoff and peer review

- **Send to agent** (`fw hub handoff FROM TO`, `handoff.send`): a selection, message, block, or diff to another agent (any workspace or machine) as one editable prompt (32 KiB).
- **Shell output to agent** (`Alt O`, a shell's header **to <agent>**, send icon or pane menu, `fw hub handoff SHELL AGENT --output`): the last prompt command's output, else the last 200 lines; a companion shell: its own agent.
- **Ask for a review** (`fw hub ask-review`, Review drawer, `review.ask`): a read-only reviewer of the other kind (`review.reviewer`; Claude `plan`, Codex `-a never -s read-only`) in the author's worktree, prompted with `git diff <base>...HEAD`; one per author. Model: `--model` > the author's (same kind) > `agents.<kind>.model`.
- **Send findings to <author>** pastes the reviewer's latest reply back. Pairing survives restarts; closing the author closes its reviewers.

## Verified fan-out

One prompt to 2-6 agents, each in its own sibling worktree from **the same base commit**, graded by commands the **hub** runs.

```bash
id=$(fw hub fanout new demo --prompt "Fix the flaky retry test" \
  --agent claude:opus --agent claude:sonnet --agent codex:gpt-5.1-codex \
  --grader 'unit=cargo test -p retry' --grader ~/oracles/retry-check.sh --permission-mode acceptEdits)
fw hub fanout wait "$id" --timeout 3600; fw hub fanout show "$id" -v
fw hub fanout fix "$id" c3 --yes  # paste c3's failing grader output into its agent
fw hub fanout pick "$id" c1 --yes [--rebase]
fw hub fanout cleanup "$id" [--force] --yes
```

- **Agent claims are untrusted**: a finished turn only queues grading; graders' exit codes decide. Needs you: once per unseen grading.
- **Graders are held out of the prompt only** (agents run as you): `--protect` a tracked grader's inputs (a change fails) or keep it outside the repo ([held-out gate](../held-out-gate.md)); absolute-path scripts are pinned by hash.
- Grading: flywheel-core's runner (in order, `/bin/sh -c`, exit 0 passes, `--timeout` 900 s each, first failure stops); 2 at once. Rank: passing (smaller diff, then lower cost), failing, stale, grading, ungraded; a no-change pass cannot be picked.
- **Pick** needs a fresh pass on a clean tree at exactly the graded commit, then ff-merges it (plan + fingerprint); base moved: `--rebase` (grades again).
- **Cleanup** removes losers' worktrees and sessions (unique work: `--force`; `--stop-only` keeps worktrees); `rm` forgets. Max 50 fan-outs; cut-short gradings rerun.

## Fan-outs and flywheel tasks

A folder with a flywheel **directory** work source:

```bash
fw hub fanout promote "$id" --reference c1  # instead of pick; dry run: path and exact bytes
fw hub fanout promote "$id" --reference c1 --yes  # writes <project>/tasks/active/NN-<slug>/<slug>-<tag>.json
fw hub fanout new demo --from-task fix-retry --agent claude:opus --agent claude:sonnet
```

- **Promote** to land via `fw worker` (refused after a pick or for a used id): goal (`--goal`, seed task's, else prompt's first line), prompt -> `context.notes`, graders -> `command`, `--protect` -> constraints, `--reference` (winner, else leader). Then **Run <id> with worker here**.
- **Fan out this task** (Flywheel panel): prompt = its goal, context; graders = its command plus **held-out** graders, added server-side (none/unreadable: refused). A prompt naming a held-out grader is refused; Ask to fix only says one failed. Not a sandbox.

## Flywheel panel

Repos flywheel knows (project id) get the verified loop, read-only (`--no-flywheel`: off); state: `$FLYWHEEL_HOME/projects/<id>/`. Untrusted `.flywheel.toml`: shows `fw trust`. **Postgres DSN:** `store`, else hub env.

- Phases, tasks, `plans` (verified/total, spend), live runs, 12 newest runs + grader receipts, worker and autopilot liveness, claims, alerts (**Needs you** until **Mark seen**). Open: the chip's badge, `Alt F`, palette.
- **Start worker here**: `fw worker` in a split; a task's **run**: `fw worker --task <id>` (offers unmet prereqs); `queued in <session>`: a scoped worker runs it. **Output**: `fw show` summary, redacted transcript.
- **Autopilot** (`fw hub autopilot`): **Start** (confirmed: lands unattended) = `fw autopilot` in a session; stop = Ctrl-C; pause/resume = its `--pause|--resume`.
- Shown (ledger): tier verdicts, newest deciding cycle (emitted, dropped + why), 20 newest decisions, parked gates. **Approve** / **Deny** = `fw approve` / `fw reject` pinned to the gate (one per gate; deny takes feedback), each an audit row.
- **Evals** (`fw eval`): runs with progress and spend; **open** shows each variant vs the baseline (interval, MDE, verdict), the task x variant grid, a trial (verdict, trace, diff, oracle log). Read-only.
- A linked worktree reads its own store; `github*` sources: unlisted; no SQLite store made. Per-folder watcher (stat 2s, re-read 15s). Seam: `FlywheelProvider` (`hub_flywheel.rs`).
- **Audit**: session start/end (exit, last reply), merge, review, PR, handoff, fan-out grades, approvals: `hub.*` rows in the folder's project store (`fw audit --project`), if any. Seam: `AuditSink` (`hub_audit.rs`).

## Prompt queue

Per agent session, prompts the hub types itself, in order ("when done, do X"): `fw hub queue add api --when idle "now the changelog"`.

| | |
|---|---|
| `--when` | `done` (default): at rest (turn finished, or awaiting a first prompt); `idle`: at rest and viewed; `blocked-cleared`: at the front, blocked, answered, finished |
| Never | `working`, `blocked`, `unknown`; within 1.5 s of the rest or `queue.typing_quiet` of typing; during a grading, handoff, review, or edit |
| Drafts | text left in the agent's input line holds it (keys answering a prompt don't count) |
| One at a time | the next waits for a rest begun after the last delivery (bracketed paste, Enter); 20 delivered kept |
| Exactly once | `sending` saved before the paste, `delivered` after; a crash between: the transcript decides (`reconciled`) or it is pending again |
| Stalls | the agent exited, the paste was refused, or no turn started in 120 s (`queue.stalled`), until resumed or relaunched. A prompt (queued or typed in at once) that started no turn and is not in the agent's transcript was lost on its way in: it is typed again once first |
| Order | drag, up/down, `queue move`; pending editable; 50 pending, 64 KiB each |

**Watches** (`fw hub watch add lead --on 'children state=done|failed' --prompt ...`, `watch`/`unwatch` tools, the Queue drawer): a match queues the prompt, events, and cursors into the owner. A stuck lease a child waits on: `children kind=lease`. Re-arming replaces. Rate-limited turns wake at reset.
Matches within `--window` (3 s), or while its prompt waits, join it (40 listed). Children watches hold finished turns `--pace` (300 s); asking, blocked, failed, or a child dying (not a relaunch or an end it asked for) wakes at once. Never its own events; ends with its owner. Time watches (`--at`, `--every` 5m+) fire by clock, survive restarts, and pass to the owner's successor.
**Checks** (`--check CMD`, `--every` 1m+): the hub runs it; wakes on `--check-on` `change` (default), `fail`, `pass` (once), or expired credentials, also a Needs you row (**Logged in** reruns it).

**Leases** (`lease` tool, `fw hub lease`): shared or exclusive, a ttl, a fair line per resource; a wait past 50 s is granted by prompt. Ends: release, ttl, holder end, `break`. An exclusive ask from inside its holder fails at once.

**Stuck leases**: held past `max(3x p90, p90+10m)` (1 h, no history) while someone waits: a Needs-you hold (Release: break + SIGTERM its process group; Keep waiting), STUCK in the inspector, `lease.stuck` in waiters' logs.

**Reviews** (`record_review` / `check_reviewed` tools, `fw hub verdict`): a verdict on `base..head`, kept once (re-review: `follow_up_of`). `request_review`: a reviewer child at head; its verdict is its closing message. Covered: a READY tip (or low/info-only READY_WITH_CHANGES), no later NOT_READY, not by its author.
One per milestone; re-asked: next round (3, then the operator). Inspector: its branch's coverage.

**Broadcast**: one prompt to many agents (Ctrl-click rows, a workspace's **Send to all agents**, palette, `fw hub broadcast`). Each: sent if its queue would deliver now, else queued, else refused (why). `--header` names the recipients.

## Activity

What happened, newest first: palette **Activity**, the header pill, `fw hub activity` (24 h: digest, then timeline; `--since last-seen`: since this CLI last looked).

- **Rows**: the plugin events (`status.changed` only to `blocked`), `turn.finished`, `commands.suggested`, `usage`, `plugin.ran`, `hub.stopped`, `build.swept`, `build.sweep_short`. A row opens its object or attaches.
- **Kept** in `activity.jsonl` (1 MiB or weekly, 30 days): kind, ids, names, short facts; never output, prompts, commands, paths; token-shaped words: `[redacted]`.
- **Event log** (`fw hub tail [-f]`): every telemetry, label, and hub event (the rows above, `status.changed`, `queue.*`, `decision.made`, `flywheel.changed`) in arrival order, 30 days, by opaque cursor; a collector's holds every hub's.
- **Filters** (FILTER: `state=done|failed children=lead team=web kind=review`): session, ws, state (events that moved a session there), labels (now, or either side of a change), kind or family. `fw hub wait --fleet FILTER` blocks for one.
- **While you were away** (10+ min): turns done, blocked now, fan-outs graded, commands suggested, cost. **Machines**: asked at once (4 s each), merged; silent: `partial`.

## Fleet and work

Each session's turns, calls, subagents, plan, waits, context, cost, and rate limits are recorded (`telemetry.db`, 30 days; `eval=` or `fw.eval=` labelled sessions are kept) and folded into what it is doing now.

- **Fleet** (`fw hub fleet [--lanes|--work]`): lanes (needs you, moving, waiting, finished, idle), **Work** (per lead: a headline from commits, reviews), list, **Insights**; header: build slots, the machine's bound, disk use, the last sweep (`fw hub budget`).
- **Needs you** (sidebar, `fw hub inbox`, `fw hub holds`): blocked, then `asking` (a closing question or an `ask_operator` ask), answered in the row; only your reply or its lead's message answers one, never a watch or relay. Holds: kind (`needs_input` `awaiting_approval` `permission` `gate`) + cause; alike ones fold into one row, answered at once. Answers kept: `fw hub decisions`.
- **Pinned answer**: a turn you prompted pins its closing message over the terminal (`answer`); dismissed until the next.
- **Inbox**: an ask answered before (same cause, 7d) offers **Same answer**; **Later** snoozes it an hour hub-wide (`holds --snooze`).
- **Handoffs**: the `handoff` tool (`prompt`, `name`?, `reason`?) saves one: a Needs you row until **Start** (**Review** edits) or **Dismiss**; same name: replaced. `fw hub continue SESSION [--handoff ID]` starts one, linked; refused while an earlier successor runs unless `--another`; its queue moves to the successor.
- **Compaction**: Claude sessions compact at 400k (`CLAUDE_CODE_AUTO_COMPACT_WINDOW` overrides); after one, the hub restores its children, watches, open ask, rulings, and a hint to reload hub tools.
- **Mid-turn**: a lead's message to its working child, or any `priority` one, goes in at once: Claude Enter (next tool call; `priority` or Haiku: Ctrl-X Ctrl-S on CLI 2.1.281+, else after the turn), Codex Enter (steer). Never while ending, compacting, or typed into; others wait for the turn.
- **Fencing**: while a successor runs, the old session may only read, message it, propose a handoff, or end itself; messages to it go to the successor.
- **Rulings** (`record_ruling`): the operator's words, verbatim; a `topic` replaces, `retire` drops. Said after compaction, inherited on handoff.
- **Saved state** (`save_state`): one snapshot (6000 chars), each save replaces it; said after compaction, inherited on handoff.
- **Asks**: `decide` and approvals need `context` and `recommendation`; an update that needs nothing is a closing message, not an ask.
- **Agent starts**: `start_session` starts a linked session as the caller (kind, account, perms); `session_status` (branch tip, unread queue, cost incl. children), `list_sessions`. Children report via a `children` watch; waiting lead: `background`.
  Policy (pane menu, `fw hub starts --policy`, `agent_starts.policy`): `ask`, `allowed`, `off`; `[agent_starts]` limits; `fw hub new` in an agent obeys it. Its account's quota: refused at 95% of a window, noted from 80% (`session_status`).
- **Agent ends**: `end_session` (`graceful`: `final_prompt` at the turn boundary, then the end; `at_rest`); `replace_session` (successor first; only `model` changes). Never mid-flight (rest rules, no open call or subagent); past `wait_minutes` (20, max 120): called off.
- **Close** (`end_session` `dry_run`/`close`, `fw hub close`, Close dialog) checklist (merged?, dirty, untracked, `target/` size, sharers): `remove` if clean and unshared (branch kept unless merged); `clean` own `target/`, `report` kept; `session` remove (default if yours); rechecked.
- **Adopt** (`adopt_worktree`, `fw hub change`): a plain-git worktree tracked as if started (base from its reflog, upstream, or the repo's branch); a workspace's folded **Worktrees** line (adopt, close).
- **While ending**: its queue is set aside (senders told), then passed to a successor (else dropped); answers name what dies (its processes; MCP ones counted) and dirty work (kept).
- **Who may**: the owner (`owner`, else the opener; ended: its newest successor) at once; else a Needs you **Approve** (`fw hub ends`; a succession needs none). Not itself; force: `fw hub kill`. `give_session`; `queued_messages` / `cancel_message` (own); `message_session` `priority`, `topic`: replaces your unread one (reply quotes it), else starts `superseded: T`; none: joins it.
- **Labels**: `key=value`, one per key (`fw hub label`, `label` tool, `--label`); `--if V`/`--if-unset` claim. The hub's: `fw.kind`, `fw.parent`, `fw.change`, `fw.pr`, `fw.verified`, `fw.state` (live). Sidebar: group-by, `label:` filter.
- **Captured runs** (`fw hub capture install`): `claude -p`/SDK/terminal runs roll up by hub session or `FLYWHEEL_BATCH` (set by `fw worker`); over `_BUDGET`: flagged.
- **Work** (the header's **work** pill, `fw hub fleet SESSION --turns`): live **map** (stations open; turns replay); plan; per turn a call strip, files, commands, cost, ending. Rows: call or thinking, its age.
- **Progress** is observed (turns, subagents, calls) and declared (todo or task tools, Codex's plan, `report_progress`): a claim; no plan, no percentage.
- **Capture**: Claude Code hooks POST to the hub (a process per event only for `SessionStart` before CLI 2.1.322, or under `allowedHttpHookUrls`); its status line: context, cost, 5 h / 7 d gauges. Codex: its rollout.
- **Many hosts**: `[telemetry] upstream = "NAME"` sends this hub's events to that machine (`fw hub machine add`) in batches, held while down; its Fleet lists every hub's sessions.

## Digests

Off until `hub.toml` `[digest] times` is set ([hub-reference](reference.md#hubtoml); or Settings > Digest).

- **Says**, since the last, per workspace: turns done, agents blocked, fan-outs graded (winner / leader), PRs red / green / merged, autopilot decisions and waiting gates, queue stalls, spend today and this week; then the top 3 needs-you, linked.
- **To** `channels`: `push` (notify.toml; names and counts only, the 3 as ntfy buttons), `browser` (a card; with alerts on, a notification), `plugin` (`digest.ready`). Empty: skipped (`quiet_if_empty`). `delivery.channels`: only those that heard it.
- **Once per slot** per local date (a skipped 02:30 runs at 03:00, a repeated 01:30 once), in `digest.json` under a lock. Missed while down: sent on start within 2 h, else skipped; a new schedule owes nothing earlier. Send claims expire in 5 min.

## Permissions

Palette **Permissions: FOLDER**, `fw hub perms show`.

- **View**: Claude Code sources highest first (managed `/etc/claude-code` + `managed-settings.d`, the hub's `--settings` + `--permission-mode`, local, project, user) with each rule; Codex trust (`[projects."<repo>"]`), `approval_policy`, `sandbox_mode`, `rules/*.rules`, and their sources.
- **Always allow** (why?, quick answers' `always`, the sheet): the request from the `PermissionRequest` hook, else the dialog on screen, as the narrowest rule (`Bash(cargo test -p app *)`: program, subcommand, scoping flags; else the exact command; one per command of a line).
- Written to `.claude/settings.local.json` (warned when tracked; `--gitignore`) or, opt-in, user. Preview: file, diff, sentence, an overriding deny/ask. Atomic, layout kept; Yes is typed only if the dialog on screen is that request; the rule is typed back to confirm.
- **Never proposed**: every command, `rm`, `sudo`, `curl`/`wget`, interpreters, `git push` (also `git -C dir push`), `git *`, `cp`/`mv`/`tee`/`sed`/`awk *`, `gh pr merge`, `fw`/`flywheel`, `find *`, exec subcommands (`npm exec`, `git rebase`), `timeout 5 *`, whole MCP servers, pipes into a shell,
  substitutions, `&&` `;` `|`, writes outside the repo or to `.claude/` `.codex/` `.git/` `.gitmodules` `.mcp.json`.
- **Suggestions**: `permission-requests.jsonl` (0600, 30 days; rules, never commands) per repo, most frequent first, minus covered ones.
- **Codex**: prefix rules to `.codex/rules/default.rules` (loaded once trusted) or `~/.codex`; `trust_level` in `$CODEX_HOME/config.toml`, `approval_policy` / `sandbox_mode` in `.codex/config.toml`.
  Typed back: `never`, `danger-full-access`, trusting a project whose `.codex/` holds those, a dangerous rule, or `notify`/`mcp_servers`/hooks; a symlinked `.codex` is refused. Writes log and emit `perms.allowed`.

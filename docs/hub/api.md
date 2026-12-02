# Hub API

Routes (`docs_drift.rs`: those mounted), WebSockets, plugins. Front door: [hub](../hub.md).

## Conventions

- JSON under `/api`: `Authorization: Bearer <token>`, login cookie, or peer credential ([hub-security](security.md#auth)).
- Errors `{"error"}`: 400 malformed, 404 unknown, 405 method, 409 refused by state, 422 bad JSON shape. `cols`/`rows` 0: 120x32.
- Full responses: a verb's `--json`.

## Workspaces

| Method | Path | |
|---|---|---|
| GET / POST | `/api/workspaces` | list (with `templates`) / create `{"name","folders"}` |
| GET / PATCH / DELETE | `/api/workspaces/{id}` | PATCH `name` / `folders`; 409 a running session's folder / sessions running |
| GET / PUT | `/api/workspaces/{id}/layout` | `{"rev","tabs":[{"id","name","root"}]}`; node `{"type":"pane","id","session"?}` or `{"type":"split","dir":"right\|down","ratio","a","b"}`; PUT -> `rev`+1; 409 stale; 400 invalid (ratio 0.05..0.95, 12 tabs/panes) |
| POST | `/api/workspaces/import` | `{"path","name"?,"update"?}` (hub-side file): 201 / 200 updated / 409 taken |
| GET | `/api/code-workspaces[?root=]` | `.code-workspace` files under `--import-root` |
| GET | `/api/folders/check?path=` | `ok`, `git` / `error` |
| GET | `/api/repos/check` | alias |
| GET | `/api/fs/dirs?path=[&prefix=]` | subdirectories (never files): `path`, `parent`, `entries:[{"name","path","git","hidden","link"?,"error"?}]`, `truncated` (2000) |
| GET | `/api/fs/suggestions` | `suggestions:[{"path","source":"used\|found","workspace"?}]`: used folders, then repos under `~` (60 s cache) |
| GET | `/api/templates[?workspace_id=]` | launch templates |
| POST | `/api/workspaces/{id}/templates` | create (a taken `name`: 409 unless `"replace":true`) |
| DELETE | `/api/workspaces/{id}/templates/{name}` | |

`folders` input: paths or `{"path","name"}` (`""` clears the label); listed with `git`, `missing`.

## Sessions

| Method | Path | |
|---|---|---|
| GET / POST | `/api/sessions[?workspace_id=&label=]` | list / create `{"workspace_id","folder"?,"kind"?,"command"?:[argv],"worktree"?:{"task","base"?},"prompt"?,"labels"?,"build_budget"?:false,...}`; an agent's start under `ask`: 202 `{"waiting","opened_by"}` |
| GET / PATCH / DELETE | `/api/sessions/{id}` | PATCH `{"name"}`; DELETE kills, forgets (204; `?remove_worktree=true[&force=true]`) |
| POST | `/api/sessions/{id}/kill` | 202: SIGHUP (3 s: SIGKILL), kept |
| GET | `/api/sessions/{id}/checklist` | close checklist |
| POST | `/api/sessions/{id}/close` | `{"worktree"?,"build"?,"report"?,"dry_run"?}`; 409 not at rest |
| GET | `/api/sessions/{id}/report` | its kept final report |
| GET | `/api/changes[?untracked=1]` | adopted worktrees, counts; `untracked` |
| POST | `/api/changes/adopt` | `{"path","base"?,"session"?}` -> 201 (200: tracked) |
| POST | `/api/changes/{id}/close` | as `/close` above |
| POST | `/api/sessions/{id}/relaunch` | `{"cols"?,"rows"?}`: an ended session, same id; 409 running. `{"never"}`: opt out of upgrade relaunches |
| POST | `/api/sessions/{id}/restart` | old `/relaunch` |
| POST | `/api/sessions/relaunch-all` | `{"update"?,"kinds"?,"ids"?,"now"?}`: agents (default all) at their next safe point; `update`: `claude update` first |
| POST | `/api/sessions/{id}/continue` | `{"handoff"?,"prompt"?,"name"?,"another"?}` (default: the pending one): linked successor, 201; 409 one runs |
| DELETE | `/api/sessions/{id}/handoffs/{handoff}` | dismiss a pending one; 204 |
| POST / DELETE | `/api/sessions/{id}/starts/{start}` | start `{"prompt"?,"name"?}` (201) / decline (204) a waiting start |
| POST / DELETE | `/api/sessions/{id}/ends/{end}` | approve (200) / decline (204) an agent's end |
| DELETE | `/api/sessions/{id}/ending` | call off its end |
| GET / PATCH | `/api/sessions/{id}/labels` | `{"labels","state"}` / `{"labels":{k:v\|null},"if"?\|"if_unset"?}`; 409 condition failed |
| PUT | `/api/sessions/{id}/start-policy` | `{"policy"}`: `ask` `allowed` `off` `default` |
| PUT | `/api/sessions/{id}/owner` | `{"owner"}`: lead, `operator`, null |
| GET | `/api/sessions/{id}/screen[?source=visible\|recent&lines=N]` | text: `visible` rows or `recent` lines (1..100000, 100); cursor, modes |
| GET | `/api/sessions/{id}/explain` | as `fw hub explain --json` |
| POST | `/api/sessions/{id}/input` | `{"data","paste"?,"enter"?}`; 409 not running / not reading |
| POST | `/api/sessions/{id}/paste` | `{"text","run"?}`: `/input` + `paste`, trailing newlines dropped, 1 MiB; 409 unsafe multi-line |
| GET | `/api/sessions/{id}/commands[?limit=N&all=true]` | newest first (shell unless `all`; `limit` 1..500, 50) |
| GET | `/api/sessions/{id}/replies[?limit=N]` | newest first (`limit` 1..100, 20): `text`, `blocks`, `match_key` |
| GET | `/api/sessions/{id}/file?path=` | a file under its folders or artifacts dir (symlinks resolved): `{"path","size","text","truncated"}` (2 MiB); 403 outside, 404, 415 binary |
| GET | `/api/sessions/{id}/artifacts` | its artifacts, newest first |
| GET | `/api/sessions/{id}/state` | its saves; `?format=text` |
| POST | `/api/sessions/{id}/files/check` | `{"paths":[...]}` (64): `{"files":[{"path","size"}\|null]}`, in order |
| GET | `/api/sessions/{id}/transcript[?around=N&before=N&after=N]` | messages, paged (30, max 200); 400 a shell |
| POST | `/api/sessions/{id}/companion` | `{"text"?,"run"?}`: companion shell (201 / 200 running), `text` pasted when ready |
| GET | `/api/sessions/{id}/worktree` | path, branch, base, dirty/untracked/unmerged, removal `refusal` |
| GET | `/api/worktrees/plan?folder=&task=&base=` | `{"plan"\|null,"error"}` |
| GET | `/api/sessions/{id}/ws` | terminal WebSocket (below) |
| GET | `/api/kinds` | session kinds, each `available` |
| GET | `/api/claude-accounts` | `{accounts:[{name,updated}],note}` (no tokens; `note`: lacks connectors); create takes `"account":NAME` |
| POST | `/api/claude-accounts` | `{name,token,replace?}` -> 201 `{name,updated}` (taken: 409 unless `replace`) |
| DELETE | `/api/claude-accounts/{name}` | 204 |
| GET | `/api/workspaces/{id}/conversations` | `?kind=claude\|codex&folder?&limit?` (1-200, 30): newest first; create takes `"resume":ID\|"latest"` |
| GET | `/api/usage` | hub and per-workspace `today` / `week` / `total` |
| GET | `/api/search?q=[&regex=&case=&ws=&session=&kind=&source=&limit=&per_session=&offset=]` | hits grouped per session; `truncated`, `partial` ([hub-internals](internals.md#search)) |

A session lists `agent` (`state`, `detail`, `since`, `questions`), `agent_session_id`, `launch`, `usage`, `worktree`, `git`, `pr`, `queue`, `recording`, `live` (`epoch`), pairings, `continues`, `opened_by`, `handoffs`, `start_sessions`, `start_policy`, `start_requests`, `starts_made`, `stale`, `lapsed` (`cred:` holds), `never_relaunch`, `no_build_budget`,
`owner`, `ending`, `ended`, `end_requests`, `labels`, `leases`; queue items: `from`, `priority`. `label`: `k=v\|w,k2` (all hold).

## Review, handoff, peer review

| Method | Path | |
|---|---|---|
| GET | `/api/sessions/{id}/review[?base=]` | branch, base, ahead / behind, commits, file sets by scope |
| GET | `/api/sessions/{id}/review/diff?scope=committed\|staged\|unstaged\|untracked&path=[&old_path=&offset=&base=]` | one file's diff, paged |
| POST | `/api/sessions/{id}/review/commit` | `message`, `exclude`? (paths, `dir/`; default: the ticked suspects) |
| POST | `/api/sessions/{id}/review/push` | `remote` |
| POST | `/api/sessions/{id}/review/pr` | `title`, `body`, `base`, `draft` |
| POST | `/api/sessions/{id}/review/rebase` | |
| POST | `/api/sessions/{id}/review/abort` | rebase `--abort` |
| POST | `/api/sessions/{id}/review/merge` | |
| GET | `/api/sessions/{id}/pr[?refresh=1]` | branch, PR, checks |
| GET | `/api/sessions/{id}/pr/log?check=` | the failed log's redacted tail |
| POST | `/api/sessions/{id}/pr/fix` | `{"check"?,"dry_run"?}` -> `delivery` `pasted` / `queued` |
| POST | `/api/sessions/{id}/pr/rerun` | two-step |
| POST | `/api/sessions/{id}/pr/ready` | two-step |
| POST | `/api/sessions/{id}/pr/merge` | two-step; plan `forcible`: send `force` (the PR number) |
| POST | `/api/sessions/{id}/review/ask` | `{"kind":"commit_message\|resolve_conflicts","dry_run"?}` |
| POST | `/api/sessions/{id}/review/reviewer` | `{"kind"?,"base"?,"model"?,"dry_run"?}`: 201 launched, 200 asked again; 409 nothing |
| GET | `/api/sessions/{id}/review/findings` | the reviewer's latest reply (409 none) |
| POST | `/api/sessions/{id}/review/findings/send` | `{"prompt"?}` |
| POST | `/api/sessions/{id}/handoff/compose` | `{"source":{"kind":"selection\|transcript\|command\|last_command\|output\|diff",...},"max_bytes"?}` -> `{"prompt"}` |
| POST | `/api/sessions/{id}/handoff` | `{"prompt","from"?,"source"?}`: pasted + Enter (128 KiB) |

**Two-step**: `{"dry_run":true}` -> a plan (summary, `commands`, warnings, `refusal`, `needs_rebase`, `fingerprint`; commit adds `suspects`), then `"confirm":fingerprint` runs it -> `{"ok","ran","url"?}`; 409 refused / changed.

## Fan-outs and Flywheel

| Method | Path | |
|---|---|---|
| GET / POST | `/api/fanouts` | list / launch `{"workspace_id","prompt","candidates":[{"kind","model"?,...}],"graders":[CMD\|{"run","name"?}],"base"?,"protect"?,"from_task"?,...}` -> 201 |
| GET / DELETE | `/api/fanouts/{id}` | the ranked board / forget it (204; sessions, worktrees stay) |
| POST | `/api/fanouts/{id}/grade` | `{"candidate"}` -> 202 |
| POST | `/api/fanouts/{id}/fix` | `{"candidate","dry_run"?}` |
| POST | `/api/fanouts/{id}/pick` | `{"candidate","include_suspects"?}`, two-step (plan adds `merge`, `losers`) |
| POST | `/api/fanouts/{id}/rebase` | `{"candidate"}`, two-step |
| POST | `/api/fanouts/{id}/seen` | `{"graded_at"}` -> 204 (`needs_you` false) |
| POST | `/api/fanouts/{id}/cleanup` | `{"candidates"?,"remove_worktrees"?,"force"?,"dry_run"?}` |
| POST | `/api/fanouts/{id}/promote` | `{"task_id"?,"goal"?,...}`, two-step (plan: path, contents); 409 exists / changed |
| GET | `/api/flywheel` | per adopted folder: counts, `plans`, alerts, live runs, worker |
| GET | `/api/flywheel/panel?folder=` | `queued_in`, `relandable`, `waiting_on`, `landing` (`fw status --json`), `pauses` (`fw pauses --json`), `last_tool`, `plans[].tasks`; 404 unadopted |
| GET | `/api/flywheel/run?folder=&run=&since=N` | `{"status","active","entries","next","attempts"}` (poll `since=next`); 503 read waits |
| GET | `/api/flywheel/history?folder=&task=` | every run; attempts' `outcome`/`error`/`checks`; task `goal`, `checks` (held-out: names) |
| GET | `/api/flywheel/eval?folder=&run=[&trial=]` | `fw eval report --json`; with `trial`: its row, checks, review, diff, oracle log |
| GET | `/api/flywheel/task?folder=&task=` | as a fan-out seed |
| POST | `/api/flywheel/tasks` | `{"folder","task_id","goal","phase"?,"prerequisites"?,"checks":[{"run","name"?}]}`, two-step; 400 invalid |
| GET | `/api/flywheel/autopilot?folder=` | `intake` (+ 20 newest decisions), its sessions here |
| POST | `/api/flywheel/autopilot/start` | `{"folder","confirm":true}` -> 201 its session; 400 unconfirmed; 409 running |
| POST | `/api/flywheel/autopilot/stop` | `{"folder"}` -> 202 (Ctrl-C); 409 none of this hub's |
| POST | `/api/flywheel/autopilot/pause` | `{"folder"}` -> `{"paused","changed"}` |
| POST | `/api/flywheel/autopilot/resume` | as `pause` |
| POST | `/api/flywheel/autopilot/decide` | `{"folder","run","decision":"approve"/"deny","confirm":true}` + `gate`, `attempt`, `feedback`; 409 not that gate or one queued; 404 no run |
| POST | `/api/flywheel/steer/say` | `{"folder","run","message"}` -> 201 one `fw say` command; 400 empty; 409 not running/validating |
| POST | `/api/flywheel/steer/interrupt` | `{"folder","run"}`: as `say`, for `fw interrupt` |
| POST | `/api/flywheel/pauses/clear` | `{"folder","ids"?\|"account"?\|"all"?,"reason"}` -> `{"cleared":[id]}`, via `hub`; 400 empty reason; 409 no match |
| POST | `/api/flywheel/reland` | `{"folder","task","workspace_id"?,"cols"?,"rows"?}` -> 201 its session; 409 nothing to re-land / running; 404 unknown task |
| POST | `/api/flywheel/worker` | `{"folder","workspace_id"?,"another"?,"tasks"?,"with_prereqs"?,"account"?,"cols"?,"rows"?}` -> 201 its session; 409 running, unless `another`; 400 unknown account, `--state-dir` hub |

Fan-outs off: 503.

## Shares and recordings

| Method | Path | |
|---|---|---|
| GET / POST / DELETE | `/api/shares[?session=]` | list / mint `{"session_id","expires_in"?,"name"?}` -> 201 `{"credential","path"}` (once) / revoke all (of `session`) |
| DELETE | `/api/shares/{which}` | id or label; views close (4004) |
| POST | `/api/sessions/{id}/record/start` | 201 started, 200 already; 409 not running |
| POST | `/api/sessions/{id}/record/stop` | 409 not recording |
| GET | `/api/recordings` | `limits`, `total_bytes`, recordings newest first |
| GET / DELETE | `/api/recordings/{name}` | the `.cast` (`application/x-asciicast`) / 204 (409 active) |

## Activity

| Method | Path | |
|---|---|---|
| GET | `/api/activity[?since=&until=&ws=&session=&kind=&limit=&cursor=&machines=none]` | rows newest first, `next` (a `cursor`), `partial`; unknown selector: 404 |
| GET | `/api/activity/digest[?since=&client=&until=&ws=&session=]` | the away digest ([hub-workflows](workflows.md#activity)); `since=last-seen` needs `client` |
| POST | `/api/activity/seen` | `{"client"}` -> 204: its `last-seen` is now |
| GET | `/api/digest` | schedule, `next`, `recent`, `push` host ([hub-workflows](workflows.md#digests)) |
| GET | `/api/digest/preview[?since=]` | a digest, neither sent nor kept |
| POST | `/api/digest/send` | `{"since"?}` -> the digest sent, `delivery` |
| PUT | `/api/digest/config` | `{"times"?,"timezone"?,"channels"?,"quiet_if_empty"?,"rev"?}` (omitted: kept; `timezone:""`: system) -> rewrites hub.toml `[digest]`; 422; 409 stale `rev` |
| GET | `/api/digests/{id}` | one of the last 14 |

Times: RFC 3339, unix ms, an age (`90m`), `last-seen`. `ws`, `session`: id, prefix, or name. `kind`: comma list (`review` = `review.*`); also `turn.finished`, `commands.suggested`, `usage`, `plugin.ran`, `hub.stopped`, `build.swept`, `build.sweep_short`. A peer or `machines=none`: this hub alone.

## Settings, config, plugins, notify, TLS

| Method | Path | |
|---|---|---|
| GET / PUT | `/api/settings` | `{"rev","values","keys"}`; PUT `{"rev","values"?:{id: value\|null},"keys"?:{action: [keys]\|null}}` (`null` resets); 409 stale; 422 `{"errors"}` |
| POST | `/api/settings/keys/check` | `{"keys"}` -> `{"errors","warnings"}` |
| GET | `/api/config` | as `fw hub config show --json` |
| GET | `/api/plugins` | each plugin: enabled, valid, error, events, actions |
| PUT | `/api/plugins/{name}` | `{"enabled"}` |
| GET | `/api/plugins/{name}/logs[?limit=N]` | runs newest first (max 200) |
| POST | `/api/plugins/{name}/actions/{action}` | `{"session_id"?}`; 409 disabled / no session |
| GET | `/api/notify` | `{"push":null\|{...}}` |
| POST | `/api/notify/test` | 204 sent; 409 push off; 502 failed |
| GET | `/api/tls` | mode, CA fingerprint, names, expiry |
| POST | `/api/tls/reload` | re-read the CA (`tls rotate`), re-issue, drop old-CA links; 409 off |

## Permissions

Behaviour: [hub-workflows](workflows.md#permissions). `?folder=` (absolute, in a workspace) or `?session=` (bodies: same keys).

| Method | Path | |
|---|---|---|
| GET | `/api/perms` | sources, rules, a `pending` request's candidate rules |
| GET | `/api/perms/suggest` | `days` 1-30 (14) -> suggestions, `skipped_dangerous` |
| POST | `/api/perms/preview` | `{"rules"}` (Claude) \| `{"patterns"}` (Codex) \| `{"setting","value"}`, `"file"?` -> path, diff, sentence, warning, `base`, `type_to_confirm`? |
| POST | `/api/perms/allow` | preview's body + `"confirm":true`, its `"base"` (409 changed), `"typed"?`, `"gitignore"?`, `"answer"?` |

## Auth, machines, peers

| Method | Path | |
|---|---|---|
| POST | `/api/login-codes` | `{"code","expires_in":300}` for `/login?code=` |
| POST | `/api/token/rotate` | 204 (as `fw hub token --rotate`) |
| GET | `/api/whoami` | `scope` (`full` / `peer`), version, host, `hub_id` |
| GET / POST | `/api/peers` | list / `{"name"}` -> 201 `{"peer","credential"}` |
| DELETE | `/api/peers/{which}` | revoke by id or name |
| DELETE | `/api/peer` | a peer credential revokes itself |
| GET / POST | `/api/machines` | list (link `status`) / `{"name","url","credential"\|"token","fingerprint"?,"replace"?}` -> 201 (200 `replace`) |
| DELETE | `/api/machines/{name}` | also asks it to revoke the peer |
| POST | `/api/machines/{name}/test` | ok, latency, its `whoami` or error |
| any | `/m/{name}/{*rest}` | proxy to machine `name`'s API and sockets |
| GET | `/api/events[?client=ID&after=CURSOR]` | events WebSocket (below) |
| GET | `/api/budget` | `pool`?, `pressure`?, `constraint`, `disks`, `sweep` (`last`?), `fleet`: hubs' last `budget.sample` |
| POST | `/api/sweep` | `{"all"?,"dry_run"?}` -> what `fw hub sweep --json` prints |
| GET | `/api/log` | `after`, `filter`, `session`, `ws`, `state`, `kind`, `label`, `host`, `limit`, `wait` (s) -> `events` (`cursor`, `kind`, `state`?, `body`), `cursor`, `more`; 400 foreign cursor |

## Pages (no `/api`)

| Method | Path | |
|---|---|---|
| GET | `/` | app or sign-in |
| GET / POST | `/login` | `?code=` / `?token=` / form: cookie, then `/` |
| POST | `/logout` | ends this login, closes its sockets (4002) |
| GET | `/healthz` | `ok` (no credential) |
| GET | `/assets/{*path}` | UI assets (some public) |
| GET | `/manifest.webmanifest` | PWA manifest (public) |
| GET | `/sw.js` | service worker (public) |
| GET | `/replay` | recording player (`#<name>`) |
| GET | `/ca` | CA install page (public; `--tls auto`) |
| GET | `/ca/` | same |
| GET | `/ca/hub-ca.crt` | CA, DER |
| GET | `/ca/hub-ca.pem` | CA, PEM |
| GET | `/ca/hub-ca.mobileconfig` | iOS profile |
| GET | `/ca/probe` | trust probe |
| GET | `/ca/ca.js` | page script |
| GET | `/ca/ca.css` | page style |
| GET | `/share/{credential}` | share-link viewer |
| GET | `/share/{credential}/info` | link, session (`null`: gone) |
| GET | `/share/{credential}/ws` | read-only socket (protocol 1) |
| GET | `/share/{credential}/assets/{*path}` | its assets |
| any | `/share/{credential}/{*rest}` | 403 |

Bad queries / login bodies: a 4xx page (JSON on `Accept: application/json`).

## Terminal WebSocket

`/api/sessions/{id}/ws`: `{"type":"snapshot","cols","rows","alt_screen","bytes"}`, then binary (those `bytes`, then output).

| Server text message | |
|---|---|
| `{"type":"exit","code","signal"}` | process ended |
| `{"type":"reset"}` | fell behind: clear; a screen-only snapshot follows |
| `{"type":"size","cols","rows"}` | another viewer resized it (in order with output) |
| `{"type":"error","message"}` | input refused or dropped |

Client sends `input` `{"data"}`, `resize` `{"cols","rows"}`, `theme` `{"foreground","background","cursor","ansi"}`, or binary input.

**Protocol 2** (`?proto=2`, the web UI's; another `proto`: 400): `lite=1&fps=N` (1-30, 4), `z=1`, `since=S&epoch=E`, `client=KEY` (1-64 `[A-Za-z0-9_-]`).

- `snapshot` adds `seq` (output offset, per raw byte) and `epoch` (hex stream id; a relaunch starts another).
- `since`/`epoch` still kept (512 KiB): `{"type":"resume","seq":S,"epoch"}`, the missed output, a `size` (lite, over 16 KiB: a frame); else a snapshot with `continued` (`false`: another stream).
- `{"type":"frame","seq","cols","rows","bytes"}` + one binary repainting what changed.
- Lite: at most `fps` updates/s (raw when <= 1 KiB, else a frame); a raw viewer 64+ chunks behind gets one update.
- `z=1`: binary = `0` + bytes, or `1` + u32 BE length + raw deflate (one stream per socket, sync-flushed).
- `input` may carry `id` (growing per `client`): `{"type":"ack","id"}` once taken (never typed twice); `{"type":"nack","id","retry"}` refused (`retry`: mid-handoff, resend).
- `{"type":"mode","lite","fps"?,"paused"?}` switches pacing (`paused`: silent until unpaused). `{"type":"ping"}` -> `{"type":"pong"}`.

Close: **4001** token rotated, **4002** logout / login expired, **4003** peer revoked, **4004** share ended, **4005** relaunched, **1012** live handoff (both: reconnect). Machine proxy: **4010** (its 4001-4003), **4011** removed, **1011** link lost.

## Telemetry

Behaviour: [hub-workflows](workflows.md#fleet-and-work).

| Method | Path | |
|---|---|---|
| GET | `/api/map?workspace=&folder=` | `repo`, `head`, `components` (`stage`, `work`), `edges`, `cycles`, `work`, `contested` |
| GET | `/api/telemetry/fleet[?status=&label=&host=&hours=&limit=&offset=&rollup=1&batch=]` | `sessions` (urgent first), `total`, `counts`, `hosts`; `hours=0`: any age; `rollup=1`: `batches`; `batch=KEY`: its runs |
| GET | `/api/telemetry/lanes[?host=&hours=]` | `lanes` (`id`, `count`, `groups` of `cards`), `total`, `placed`, `runs` |
| GET | `/api/telemetry/insights[?host=&hours=&project=]` | `insights`: `projects`, `time`, `waiting`, `failing`, `rewritten`, `context` |
| GET | `/api/workstreams` | `workstreams`: `lead`, `members`, `headline`, counts, `cost_usd` |
| GET | `/api/telemetry/capture/hooks` | what `capture install` writes |
| GET | `/api/telemetry/sessions/{id}[?host=]` | `session`: its snapshot, `work` tree, `plans`; 404 before any event |
| GET | `/api/telemetry/sessions/{id}/events[?host=&after=&limit=&newest=1]` | `events` by `seq`; calls: `station` |
| GET | `/api/telemetry/sessions/{id}/turns[?host=&limit=]` | `turns`, newest first, folded |
| POST | `/api/telemetry/batch` | another hub's events, NDJSON (or `Content-Encoding: deflate`) -> `received`, `accepted` |
| POST | `/api/telemetry/hook` | a Claude Code hook; no login: `x-flywheel-session`, `x-flywheel-secret` |
| POST | `/api/telemetry/mcp` | agent tools (MCP over http; [hub-workflows](workflows.md#fleet-and-work)); same headers |
| POST | `/api/telemetry/capture` | an outside run's hook: `x-flywheel-capture`; session, `-batch`, `-budget` headers |

Event: `{"host","session","seq","ts","agent"?,"work"?,"item"?,"kind","body"}` (`work`: turn or subagent; `item`: plan item).

Snapshot `status`: `blocked`, `asking` (`ask`: `{kind,text,command?,options?,prompt?}`), `failed`, `compacting`, `working`, `background`, `done`, `idle`, `ended`; `links` (captured `cc-<id>`: `captured`, `batch`, `budget_usd`).

Kinds: `session.started`, `session.continued`, `session.end_requested`, `session.end_cancelled`, `session.ended`, `session.replaced`, `session.owner_changed`, `session.relaunched` (`why`, `error`?), `queue.cancelled`, `session.finished`,
`turn.started`, `turn.finished` (`ending`), `turn.failed`, `tool.started`, `tool.finished`, `ask`, `wait.started`, `subagent.started`, `subagent.finished`, `plan.set`, `plan.item`, `context.usage`, `usage`, `rate.limit`, `rate.limited`, `compact`, `labels.changed` (`set`, `before`), `hub` (by name: plugin events, `budget.sample`, `build.swept`).

## Events WebSocket

`/api/events[?client=ID&after=CURSOR]`. `after`: only sessions with log rows since, then `resumed` (a foreign or 50k-rows-old cursor: a snapshot). Server sends `{"type",...}`:

| `type` | Other fields | When |
|---|---|---|
| `snapshot` | `"sessions":{id:status},"workspaces":{id:rollup},"graded":[id],"fanouts":{ws:n},"cursor"` | on connect, a fan-out change |
| `resumed` / `cursor` | `"cursor"` | a resume or catch-up after falling behind is done / every 2 s at most |
| `status` | `"session_id","status"\|null,"workspace_id","workspace_status"` | per change, as this client sees it |
| `sessions` | | sessions, workspaces, viewers changed: re-list (250 ms apart at most) |
| `usage` | the session's usage | changed |
| `commands` | `"session_id","fresh","commands"` | an agent suggested blocks (`fresh`: within 2 min) |
| `replies` | `"session_id","replies"` | an agent replied (a known `seq` replaces that reply) |
| `flywheel` / `flywheel_reset` | `"folder","summary"\|null` / | a panel changed (`null`: unwatched) / missed some |
| `layout` | `"workspace_id","rev"` | a layout saved or pruned |
| `fanout` | `"id"` | a fan-out changed |
| `settings` / `config` | `"rev"` | UI settings / hub.toml re-read |
| `plugins` / `plugin_toast` | / `"plugin","message","tone"` | plugins changed / a plugin's toast |
| `activity` | `"row"` | a journal row was written |
| `away` | `"since","until"` | back after 10+ min: its digest span |
| `digest` | `"id"` | a digest was sent (`GET /api/digests/{id}`) |
| `telemetry` | `"session"`: its snapshot | a session's telemetry changed (4/s each at most) |

Client sends `{"type":"view","session_id","visible"?:[ids],"present"?}`: on screen counts as viewed; `present`: someone is at the page.

## Plugins

Manifest: [hub-reference](reference.md#plugintoml).

- **Run**: cwd the plugin dir, own group; stdin `{"version":1,"type":"event"|"action","plugin","event"|"action","at","hub","payload"}`; env an allowlist + `FW_HUB_PLUGIN`, `FW_HUB_PLUGIN_DIR`, `FW_HUB_PLUGIN_TRIGGER` (`event:<name>` / `action:<id>`), `FW_HUB_STATE_DIR`, never the token.
- **Limits**: SIGTERM at `timeout_secs`, SIGKILL 0.5 s later; 64 KiB output kept; `plugins.max_concurrent` at once; over 64 waiting, drop. Logs: `plugin-logs/<name>.jsonl` (200 runs past 512 KiB).
- **Response** (stdout JSON): `{"toast": "text" | {"message","tone":"info|ok|warn|error"}}`; actions also `{"paste":{"text","run"?,"session"?}}` (64 KiB).

### Plugin events

`payload.session` (if any): id, name, kind, state, workspace, cwd, worktree, branch, agent. Rows name main fields; full payloads: a plugin's stdin.

| Event | Payload adds |
|---|---|
| `hub.started` | - |
| `session.created` | - |
| `session.exited` | `exit`, `hub_stopping` (`fw hub stop` hung it up) |
| `session.removed` | - |
| `status.changed` | `status`, `previous`, `detail`; each finished turn: one `done` (`seen`: watched). Deprecated (0.8): `turn_finished` |
| `review.committed` | `dir`, `head`, `branch`, `base`, `url`, `summary` (every `review.*`) |
| `review.pushed` | as above |
| `review.pr_opened` | as above |
| `review.rebased` | as above |
| `review.merged` | as above |
| `review.requested` | `author`, `reviewer`, `reused`, `kind`, `base` |
| `broadcast.sent` | `broadcast` (`id`, `text` to 2000 chars, `counts`), `workspace` (one, or null), `targets[]` (`session`, `result`, `why`) |
| `handoff.sent` | `from`, `to`, `source` (findings: `review_findings`), `bytes`, `truncated`; target's hub |
| `fanout.finished` | `fanout` once settled: candidates best first with `verdict`, `rank`, `tail` (first failing grader's last 400 stderr chars); no `session` |
| `queue.delivered` | `item` (`text` to 2000 chars), `pending` |
| `queue.stalled` | `reason`, `item` (the next, or null), `pending` |
| `share.created` | `share` (no credential) |
| `share.revoked` | as above, per link revoked (not on expiry) |
| `record.started` | `recording` (no path); `session` `null` once removed |
| `perms.allowed` | `agent`, `file`, `rules` (as written), `folder`, `dangerous` |
| `pr.checks_failed` | `dir`, `branch`, `pr`, `checks`, `failing` (every `pr.*`) |
| `pr.checks_passed` | as above |
| `pr.review_changes_requested` | as above |
| `pr.merged` | as above |
| `record.stopped` | + `reason` `stopped` / `ended` (exit, write failure); not on hub stop, handoff |
| `autopilot.started` | `folder`, `name`, `pid`; no `session` (all `autopilot.*`: `folder`, `name`) |
| `autopilot.stopped` | + `state` |
| `autopilot.decision` | `cycle`, `emitted`, `dropped`, `reason`, `tasks`, tier lists; once per deciding cycle |
| `autopilot.approval_needed` | `task_id`, `run_id`, `instruction`, `gate`, `attempt` (once per gate, attempt) |
| `autopilot.approved` | `task_id`, `run_id`, `gate`, `attempt`, `command_id`, `feedback` (bool, not the text) |
| `autopilot.denied` | as `approved` |
| `digest.ready` | `digest`: as `GET /api/digests/{id}`; no `session` |
| `decision.made` | a decision (as `/api/decisions`), less `question`, `answer` to 2000 chars |

## Holds

| Method | Path | |
|---|---|---|
| GET | `/api/holds[?kind=]` | `groups`: `kind`, `cause`, `holds`, `previous`?; `snoozed` |
| POST | `/api/holds/answer` | `{"holds","answer","overrides"?:{id:answer\|"skip"}}` -> `batch`, `results`; not peers |
| POST | `/api/holds/snooze` | `{"holds","minutes"}` (0 wakes; at most 10080) -> `until`; not peers |
| GET | `/api/decisions[?kind=&session=&since=MS&limit=]` | newest first |

## Prompt queues

Behaviour: [hub-workflows](workflows.md#prompt-queue). `{item}`: id prefix (4+) or position (1 = next). Writes return the queue.

| Method | Path | |
|---|---|---|
| GET | `/api/queues` | every session's queue |
| GET / POST | `/api/watches[?session=]` | list/arm `{"owner","filter"\|"at"\|"every"\|"check","check_on"?,"prompt","window_secs"?,"pace_secs"?,"after"?}` -> 201; 400 non-agent; 409 >20/owner, >2000/hub |
| PATCH / DELETE | `/api/watches/{id}` | `{"prompt"}` / disarm (4+ prefix) |
| POST | `/api/watches/{id}/run` | time/check watch due now |
| GET / POST | `/api/loops` | list / `{"name","goal","workspace_id","checks":[{"id","command","kind"?,"held_out"?}],"stops"?,"start"?,...}` -> 201 |
| GET / PATCH / DELETE | `/api/loops/{id}` | one / `{"stops"?,"checks"?}` / forget (409 mid-iteration) |
| POST | `/api/loops/{id}/{action}` | `start`, `pause`, `stop` |
| PUT | `/api/loops/{id}/note` | `{"note"}` for the next iteration |
| GET / POST | `/api/leases[?resource=]` | ask `{"resource","mode"?,"ttl_secs"?,"wait_secs"?,"note"?,"holder"?}`: 202 waiting, 409 busy |
| GET / DELETE | `/api/leases/waiters/{id}[?wait=]` | collect (202: waiting) / cancel |
| POST | `/api/leases/{id}/renew` | `{"holder"?,"ttl_secs"?}` |
| POST | `/api/leases/{id}/release` | `{"holder"?,"break"?}` |
| GET / POST | `/api/verdicts[?repo=&sha=&reviewer=]` | list / record `{"repo","base","head","verdict","findings"?,"report"?,"follow_up_of"?}` |
| GET | `/api/verdicts/coverage?repo=&range=` | `ok`, `uncovered` (`why`) |
| POST | `/api/verdicts/{id}/retract` | `{"reason"}` |
| GET / POST | `/api/sessions/{id}/queue` | `paused`, `stalled`, `items` (`watch`?), `waiting` (why the next waits; 400 a shell), `watches`; POST `{"text","when"?,"topic"?}` -> 201 |
| PATCH / DELETE | `/api/sessions/{id}/queue/items/{item}` | PATCH `{"text"?,"when"?}`; 409 one being sent |
| POST | `/api/sessions/{id}/queue/items/{item}/move` | `{"position"}` (1-based among pending) |
| POST | `/api/sessions/{id}/queue/items/{item}/editing` | `{"editing"}` -> 204: an editor holds it (30 s) |
| POST | `/api/sessions/{id}/queue/pause` | |
| POST | `/api/sessions/{id}/queue/resume` | also clears a stall |
| POST | `/api/sessions/{id}/queue/clear` | `{"all"?}`: the delivered history too |
| POST | `/api/broadcast` | `{"targets","label"?,"text","header"?,"recipients"?}` (header names) -> `counts`, `results[]` (`result` `sent`/`queued`/`refused`, `why`) |

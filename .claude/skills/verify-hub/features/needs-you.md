# Needs-you cards

What agents ask of the operator, as cards: decisions with options, approvals (big Approve/Reject), typed questions in a stepper, run-and-paste asks, plus holds (folder trust, permission prompts), starts, ends, handoffs. Answering sends the reply into the agent's terminal.

## Sub-features

- `ny-list`: sidebar region `Agents that need you` (header `Needs you` + counts like `1 asking`); rail tiles get a marker.
- `ny-sheet`: header `Needs you` button opens the `Needs you` sheet, every card; `J` / `K` move between cards.
- `ny-pane`: in a session with an ask, the `needs you` pill and the `Needs you` pane beside the terminal (opens on its own on desktop); `Escape` closes it.
- `ny-approve`: `hold: awaiting_approval`, or a `decide` with exactly two options, shows two large buttons; the one the recommendation starts with is filled and tagged `recommended`; `Later` sits apart.
- `ny-stepper`: `questions` render one per step (`Question 1 of N`, `Next`, `Back`, `Take all recommended`, a review step, `Send answers`); a single question renders inline with `Send`. Keys `1`-`9` / letters pick, `Shift+Tab` back.
- `ny-permission`: a blocked Codex session's row in the sheet has `No, ends the turn` and `Yes (once)`; the phone's quick answers mark `No` with `ends the turn`. A Claude row opens its session instead.
- `ny-reply`: `Reply to NAME` box: `Enter` sends, `Shift+Enter` new line.
- `ny-later`: `Later` snoozes for an hour on every device; `Wake` brings it back.
- `ny-cli`: `fw hub needs`, `fw hub needs answer N --recommended`, `fw hub holds`.
- `ny-phone`: at `/` the cards fill the empty stage; `Next` / `Send` stay on screen at every step. In a session its ask fills the screen; `Terminal` closes it, the `needs you` pill brings it back; it does not open over an open keyboard or Compose. Long context shows its first lines with `Show all context`.

## How to get to it (user POV)

- The sidebar `Needs you` group (Everything) or the rail marker.
- The `needs you` pill in an asking session's header.
- A notification link `#session=ID`.
- Phone: open the hub with no session attached.

## Driving it with fw hub drive

Preconditions: baseline; asks written before their sessions start:

```bash
cat > "$FW_SEED_DIR/gate.ask.json" <<'EOF'
{"kind":"decide","text":"Keep the build cache?","options":["Keep the cache","Drop it"],"recommendation":"Keep the cache: it saves two minutes a build.","context":"The cache has held stale artifacts twice this month."}
EOF
cat > "$FW_SEED_DIR/spend.ask.json" <<'EOF'
{"kind":"decide","hold":"awaiting_approval","text":"Approve about $9.30 of API spend?","options":["Approve up to $10","Reject"],"recommendation":"Approve up to $10: the dashboard stays empty otherwise.","context":"31 days of events at about $0.30 a day; without them the cost dashboard stays empty."}
EOF
cat > "$FW_SEED_DIR/shell.ask.json" <<'EOF'
{"kind":"answer","text":"Two picks before I start.","questions":[{"theme":"Shell","text":"Which shell?","options":[{"label":"bash"},{"label":"fish"}],"recommended":1},{"theme":"Region","text":"Which region?","options":[{"label":"eu-west"},{"label":"us-east"}],"recommended":0}]}
EOF
for n in gate spend shell; do fw_session $n | jq -r .id > "$FW_SEED_DIR/$n.sid"; done
fw hub needs --state-dir "$ST"     # three asks listed (spend as awaiting_approval)
```

Desktop:

- **List.** `fw hub drive open /`; `fw hub drive wait --css "#attention"` (hidden list: `click --name Everything --role button`); rows `gate decide: Keep the build cache?`, `spend decide: ...`, `shell asks: ...`; screenshot `needs-you-desktop-list.png`.
- **Sheet.** `fw hub drive click --name "Needs you" --role button --exact`; `fw hub drive wait --name "Needs you" --role dialog`; screenshot `needs-you-desktop-sheet.png`; `fw hub drive press Escape`.
- **Decide.** `fw hub drive open "#session=$(cat "$FW_SEED_DIR/gate.sid")"`; `fw hub drive wait --text "Keep the build cache?"`; screenshot `needs-you-desktop-decide.png`; `fw hub drive click --name "Keep the cache" --role button`. Proof: `grep -c "Keep the cache" "$FW_SEED_DIR/gate.raw"` is 1, `fw hub needs` no longer lists `gate`, and the pane moves on to the next ask (`NEXT spend`); screenshot `needs-you-desktop-decide-answered.png`.
- **Approve.** `fw hub drive open "#session=$(cat "$FW_SEED_DIR/spend.sid")"`; if the pane was closed (`Escape`), `fw hub drive click --name "needs you" --role button --exact`; `fw hub drive wait --name "Approve up to \$10" --role button`; screenshot `needs-you-desktop-approval.png`; click it. Proof: `spend.raw` holds `Approve up to $10`; `fw hub tail --session SID` shows `decision.made ... kind=awaiting_approval`.

Phone (`fw hub drive viewport phone`, `fw hub drive open /`):

- **Stepper.** `fw hub drive wait --text "Question 1 of 2"`; screenshot `needs-you-phone-step1.png`; `fw hub drive click --name Next --role button`; screenshot `needs-you-phone-step2.png`; `fw hub drive click --name Next --role button`; screenshot `needs-you-phone-review.png`; `fw hub drive click --name "Send answers" --role button`. Proof: `shell.raw` holds `1. Shell: fish (recommended)` and `2. Region: eu-west (recommended)`; `fw hub needs` says `All caught up`; the stage toasts `Sent to shell` (`needs-you-phone-answered.png`).
- **Pane.** `fw hub drive open "#session=$(cat "$FW_SEED_DIR/gate.sid")"`; the question and its buttons show without scrolling; screenshot `needs-you-phone-pane.png`; `fw hub drive click --css "#decide .decide-close"`; the terminal shows; `fw hub drive click --css "#decide-toggle"`. Repeat at `viewport 360x560` (browser bars showing).

## Gotchas

- An ask body is the `ask_operator` tool input; e2e shapes for every kind (typed `text` / `multi` / `confirm` / `output` questions, `run` asks): `crates/flywheel-hub/e2e/needs.mjs`.
- With no session attached the cards show twice: sidebar and empty stage, both regions named `Agents that need you`. Target `#attention` (sidebar) or `#empty-attention` (stage).
- Seed JSON may span lines (the fake strips newlines) but must be valid and pass the hub's ask rules (decide/approval `context` at least 40 characters, a `recommendation`, 2+ options); a rejected body shows no card, `fw hub needs` omits it, and the session just turns `done`. `fw hub tail --session SID` shows `ask` when it took.
- An ask clears on the agent's next turn, not on the answer: the fake reports a turn (`reply` / `Got it.`) each time a line ending in Enter arrives. An agent that never takes the turn keeps its card and blocks `fw hub close` ("a prompt sent to it has not started yet").
- Asks with the same wording in several sessions show as one group card in the lists; each session's own pane still shows its ask.
- `fw hub close NAME` with a reused name picks one; use the id.
- The stepper loads lazily (`needs-flow.js`); if that fetch fails the card falls back to plain questions and one reply box. A plain box on a healthy hub is a defect.
- Keys pressed on a focused card must never reach the terminal: after a keyboard answer, the `.raw` file holds only the reply.
- A big button's name includes `recommended` (`Keep the cache recommended`): never `--exact` on option names.
- A reply the agent never picks up gets a "did not arrive" note after a minute; the fake starts a turn on every reply, so this cannot show with it.
- Real Claude folder-trust prompts appear here as holds; the cursor starts on `No, exit`.

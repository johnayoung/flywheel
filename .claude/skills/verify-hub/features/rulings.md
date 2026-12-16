# Rulings

An agent records the operator's rulings (a decision, a rule, what not to do) with the hub MCP tool `record_ruling`; the hub repeats them to the agent after each compaction and passes them to its successor on handoff or replace. On main there is no browser UI for rulings: verify through the event log and the tool's own reply. A rulings UI is being built in another workstream; when it lands, add its handles here.

## Sub-features

- `ru-record`: `record_ruling {text, topic?, note?}` stores a ruling `rN` on the calling session and replies with every ruling it holds.
- `ru-replace`: a new ruling with the same `topic` replaces the old one (`Recorded r2 (replaces r1).`).
- `ru-retire`: `{retire: "r1"|TOPIC}` drops it (`Retired r1.`).
- `ru-list`: no arguments lists them (`You hold no rulings.` when empty).
- `ru-log`: each change is a `ruling.recorded` / `ruling.retired` event in `fw hub tail`.
- `ru-carry`: after compaction or a handoff, the rulings come back in the agent's prompt.

## How to get to it (user POV)

- The operator tells a lead session how the work goes; the agent calls `record_ruling` with their words.
- The operator reads them with `fw hub tail --session S` (no hub page shows them on main).

## Driving it with fw hub drive

Preconditions: baseline; a fake agent `fw_session lead`.

- **Record.** `fw_mcp lead record_ruling '{"text":"Never push without asking.","topic":"push"}'`: reply text (`jq -r '.result.content[].text'`) holds `Recorded r1.` and `- r1 [push] "Never push without asking." (lead, DATE)`.
- **Replace.** `fw_mcp lead record_ruling '{"text":"Push only after review.","topic":"push"}'`: `Recorded r2 (replaces r1).`
- **List.** `fw_mcp lead record_ruling '{}'`: `Your rulings (1):` and `r2` only.
- **Retire.** `fw_mcp lead record_ruling '{"retire":"push"}'`: `Retired r2.` and `You hold no rulings.`
- **Log.** `fw hub tail --session lead --kind ruling --state-dir "$ST"`: `ruling.recorded ruling=r1 topic=push`, `ruling.recorded ruling=r2 ... replaced=r1`, `ruling.retired ruling=r2`; save it as `$E/rulings-cli-log.txt`, the replies as `$E/rulings-mcp-replies.txt`.
- **UI.** Nothing to drive on main. Screenshot the attached session to show none of this leaks into its card or header (`fw hub drive snapshot | grep -ci ruling` is 0); close any open sheet first (`press Escape`), then `fw hub drive open "#session=$(fw hub ls --state-dir "$ST" --json | jq -r '.workspaces[].sessions[] | select(.name=="lead") | .id')"`; screenshot `rulings-desktop-session.png`; same on phone.

## Gotchas

- `fw_mcp` authenticates as the session (its id and report secret from `$FW_SEED_DIR/NAME.id`), not with the hub token; the call fails for a session the fake did not start.
- A long `note` is clipped, not refused.
- Rulings are not in `fw hub ls --json` and not in `/api/sessions`; the event log and the tool reply are the proof.
- `ru-carry` needs a real compaction or `replace_session`; the fake cannot compact. Prove it with a real agent pilot.

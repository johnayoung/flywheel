# Session view

One session attached in the main stage: its live terminal, a header of crumbs and pills, and drawers over the terminal. On a phone the terminal gets a key bar, a Compose box, and a selectable Text view.

## Sub-features

- `sv-route`: `#session=ID` opens that session; the header crumb shows its name.
- `sv-terminal`: what the session prints renders live; input reaches it.
- `sv-pills`: header pills (`needs you`, `queue`, `work`, `copy`, `activity`, `search`, `text`) open their drawers; `Escape` closes.
- `sv-empty`: no session attached shows `Nothing on the wheel.` (or the Needs-you cards).
- `sv-phone-compose`: phone agent bar `Message NAME...` opens Compose; `Send` pastes then Enter.
- `sv-phone-text`: phone `text` pill opens the Text sheet (`Copy selection`, `Copy all`).

## How to get to it (user POV)

- Click a session row in the sidebar list.
- Open a link `https://HUB/#session=ID` (notifications, `fw hub open --session S`).
- `Alt 1..9`, `Alt Up` / `Alt Down` jump between sessions.
- Phone: `Show sessions` (top left), then tap a row.

## Driving it with fw hub drive

Preconditions: baseline; one fake agent: `SID=$(fw_session idle | jq -r .id)`; shell id: `SH=$(fw hub ls --state-dir "$ST" --json | jq -r '.workspaces[].sessions[] | select(.name=="sh1") | .id')`.

Desktop:

- **Open by list.** `fw hub drive click --name Resting --role button` (folded on desktop while nothing moves), then `fw hub drive click --name "sh1, shell" --role button`. Header crumb reads `sh1`: `fw hub drive snapshot --css "#term-header"`.
- **Terminal I/O.** `fw hub send sh1 'echo verify-ok' --enter --state-dir "$ST"`, then `fw hub drive wait --text verify-ok`. `fw hub drive screenshot "$E/session-view-desktop-shell.png"`.
- **Open by route.** `fw hub drive open "#session=$SID"`; `fw hub drive wait --text "fake claude"`.
- **Drawer.** `fw hub drive click --attr data-action=toggle-queue`; `fw hub drive wait --name "Prompt queue"`; screenshot `session-view-desktop-queue.png`; `fw hub drive press Escape`; `fw hub drive wait --name "Prompt queue" --gone`.

Phone (`fw hub drive viewport phone`):

- **Open.** `fw hub drive open "#session=$SID"`; `fw hub drive wait --name "Write to idle (Compose)"`; screenshot `session-view-phone-agent.png`.
- **Compose.** `fw hub drive click --name "Write to idle (Compose)"`; `fw hub drive type "phone hello" --name Prompt --role textbox`; `fw hub drive click --css "#compose-send"`. Proof: `grep -c "phone hello" "$FW_SEED_DIR/idle.raw"` is 1.
- **Text view.** `fw hub drive click --name text --role button --exact`; `fw hub drive wait --name "Close text"` (the sheet's dialog is named after the session, `idle`, not `Text`); screenshot `session-view-phone-text.png`; `fw hub drive click --name "Close text"`.

## Gotchas

- The terminal is xterm's DOM renderer: `--text` finds printed text, but a wrapped line splits; grep a short token.
- `fw hub drive type` into the terminal is unreliable; send terminal input with `fw hub send` and assert in the UI.
- A phone viewer alone resizes the session's PTY (a phone beside a desktop viewer follows its size instead). Only on the isolated hub.
- Phone touches on the terminal never raise the keyboard (`inputmode=none`); only `kbd` / Compose do. Gboard typing and native selection handles are not provable headless.
- Phone-only UI (Text sheet, key bar) depends on `pointer: coarse`; `fw hub drive doctor` must show the `viewport holder` alive, else it closes between verbs.
- Agent replies arrive as bracketed paste (`ESC[200~...ESC[201~`); grep the text, not the whole line.
- Gemini blanks its screen for a second or two after a resize: wait for the dialog before clicking an answer. Its header shows the account email: mask that row before a screenshot. A first run in a folder asks for trust, and yes is saved to `~/.gemini`.

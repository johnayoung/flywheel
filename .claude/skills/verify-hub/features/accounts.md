# Accounts

The operator's logins per agent: added in Settings > Agents, chosen wherever a session starts. A Claude account is a stored token; a Codex login is its own home the operator signs in.

## Sub-features

- `ac-settings`: Settings > Agents has one accounts section per agent; an agent without them says so in a sentence, never an empty picker.
- `ac-codex-add`: adding a Codex login shows `Signed out`, the exact `CODEX_HOME=... codex login`, `Copy` and `Check`; once signed in the row says so.
- `ac-codex-remove`: removing asks once more in place, signs out that login only, and is refused while a session runs on it.
- `ac-launch`: New session > `Login` lists the picked agent's accounts only, a signed-out login disabled; the choice is remembered per workspace and agent.
- `ac-resume`: a Codex conversation held by another login is disabled in `Conversation`.
- `ac-handoff`, `ac-fanout`, `ac-worker`: the handoff dialog, each fan-out agent and the Flywheel panel's worker take one too.

## How to get to it (user POV)

- Rail `Settings` > `Agents`.
- `Alt N` > `Login`.

## Driving it with fw hub drive

Preconditions: baseline, launched with `CODEX_HOME="$FLYWHEEL_SCRATCH/codex-shared"` and a `codex` on PATH first that answers `login status` (exit 0 when `$CODEX_HOME/signed-in` exists, else 1). Never launch it against the real `~/.codex`: adding a login creates shared folders there.

Desktop:

- **Add.** `fw hub drive click --name Settings --role button`, `click --name Agents --role tab`, `type work --name "Codex account name" --submit`, `wait --text "signed out"`; screenshot `accounts-desktop-signed-out.png`.
- **Sign in.** Run the `CODEX_HOME=... codex login` that `fw hub account ls` prints, then `click --name check --exact`: the row reads `signed in`.
- **Launch.** `press Alt+n`, `click --css ".kind-card.codex"`, `select work --css "#agent-account"`, `click --name Launch --role button`; `fw hub ls --json` shows `account: work`. Reopen the form: `work` is still picked.
- **Resume.** With a conversation held under `work`, `select "CLI login" --css "#agent-account"`: its row in `Conversation` ends `(held under @work)` and is disabled.
- **Handoff.** From a handoff card, `Review` opens the prompt with `Agent`, `Model` and `Account`: `select Codex --css "#sc-agent"` refills the other two with that agent's own; any other model id: `select "Other..." --css "#sc-model"`, `type ID --css "#sc-model-other"`; `Start session`.
- **Worker model.** In the Flywheel panel, pick an agent, then `select "Other..." --css "[data-fw-worker-model]"`, `type ID --css "[data-fw-worker-model-other]"`; the autopilot row takes the same (`autopilot` for `worker`).
- **Worker.** Needs a hub with Flywheel on, its state dir `$FLYWHEEL_HOME/hub` and an `fw init` repo: `eval "flywheel.open('/path/to/repo')"`, `select work --css "[data-fw-worker-account]"` (a login, or `"Gemini, CLI login"`; default `project's agent`), then `[data-fw-worker-model]` and `[data-fw-worker-effort]`, `Start worker here`; the session's command ends `worker --agent codex --account work`. Autopilot's pickers are `[data-fw-autopilot-*]`. `fw init` writes skills to the real home: pass `--no-skills`.
- **Remove.** `remove` twice within 4 s; refused with the pid while a session runs on the login.

Phone (`fw hub drive viewport phone`): the settings rows, the launcher's `Login` and the worker's picker all fit without sideways scroll.

## Gotchas

- A viewport change closes the Flywheel panel: open it again.
- An agent without accounts (Gemini) has a sentence in the `Login` row, no picker.

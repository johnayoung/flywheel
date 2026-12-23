# New session

The form every session starts from: agent, first prompt, and one row per setting that says what the session will get.

## Sub-features

- `ns-common`: agent, prompt, Launch, with nothing to scroll; the last agent, folder, model, permissions and login are in place.
- `ns-rows`: Folder, Worktree, Model, Effort, Permissions, Login, Quota, Conversation, Name; a row that differs from the default is lit, widened permissions are red with a warning.
- `ns-still`: switching agents, lists loading and warnings move no control; only the prompt box gives way.
- `ns-model`: the models the agent's CLI lists for the chosen login, `Other...` for any id; Effort offers what the picked model takes. No list: `#agent-model-note` says so, the default and `Other...` still launch.
- `ns-quota`: what the chosen login has left (`#ns-quota-text`), red with `too low to start` near its limit, `no reading yet` without one.
- `ns-draft`: `Escape` keeps the prompt and agent for the next open; `Cancel` drops them.
- `ns-template`: the header's picker fills the form; `save as template` in the footer; the palette launches one directly.
- `ns-keyboard`: focus opens in the prompt, `Ctrl Enter` launches from anywhere, `Escape` closes the folder list before the form.

## How to get to it (user POV)

- `Alt N`, the sidebar's `+`, a workspace's `new session`, the palette, or the empty state.

## Driving it with fw hub drive

Desktop:

- **Common path.** `press Alt+n`, `click --css ".kind-card.claude"`, `type "Reply with OK" --css "#agent-prompt"`, `press Control+Enter`; `fw hub ls --json` shows the session.
- **Settings.** `select "Opus 5.6 (opus)" --css "#agent-model"` (its list is what the CLI answers now: `fw hub models`); any other id: `select "Other..." --css "#agent-model"`, `type ID --css "#agent-model-other"`; `select "plan: read and plan, change nothing" --css "#agent-mode"`; the row's name lights up.
- **Folder.** `click --css "#ns-folder"`, `type NAME --css ".repo-filter"`, `press Enter`: the row names the folder.
- **Worktree.** `click --css "#wt-on"`, `type fix-login --css "#wt-task"`, `wait --css "#wt-note.ok"`, launch: the session's directory is the sibling worktree.
- **Template.** `select planner --css "#tpl-select"`; every row it sets changes; launch.

Phone (`fw hub drive viewport phone`): the form fills the screen without scrolling; at `390x480` (keyboard open) the prompt and `Launch` stay in view.

## Gotchas

- The fake `claude` lists no models: pilot the model list with the real CLIs on `PATH`.
- A click beside the form closes it only while the prompt is empty.
- The attached session's folder wins over the remembered one.

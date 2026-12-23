# Container execution backend

With `fw worker --sandbox container --image IMAGE`, the agent's own CLI (`claude`, `codex` or `agy`, by the worker's `--agent`) runs **inside a Docker container** against a **bind-mounted worktree**. Because the worktree lives on the host, the agent's edits are already on the host when the run finishes, so the merge/park landing path is unchanged: landing still runs host-side, backend-agnostic.

Status: SHIPPED; live-verified with Claude Code (spec 00044 increment G, config switch 00045). Codex and Gemini are covered by tests of the launch and login only, not yet by a run in a real container. See [sandbox.md](sandbox.md) for the sandbox model and [strategy.md](strategy.md) for the `SandboxHandle` seam this backend hangs on.

**The `flywheel-container` crate links no vendor SDK.** The agent runs as its own CLI in the image; the crate only shells out to `docker` (`crates/flywheel-container/src/lib.rs`). The invocation rides the agent's own flywheel-agents transport: the agent command is executed as direct argv via `docker exec` (`DockerExecHost`, `crates/flywheel-agents/src/hosts.rs`, no `sh -c`), including, for Claude Code, the same `--settings '{"includeCoAuthoredBy": false}'` layer the host path injects, and its stdout is normalized into events and folded into the `IterationResult` by the core `AgentsInvoker` (`crates/flywheel-core/src/agents_invoke.rs`; [agent-harness.md](agent-harness.md) section 15.4). The worker wraps its landing strategy only under `--sandbox container` (`wrap_for_backend`, `crates/flywheel-worktree/src/daemon.rs`, delegating to `maybe_wrap_for_backend`, `crates/flywheel-container/src/config.rs`).

`ContainerSubmitStrategy` (`crates/flywheel-container/src/submit.rs`) does not replace landing — it **composes an inner landing strategy** (the git-worktree merge/PR submitter). The inner strategy provisions and lands the worktree host-side; this layer starts the container, runs the agent CLI in it, and tears the container down.

## Quickstart

No driver script is needed: build the image, then pass `--sandbox container --image`.

1. **Build the agent image.** Use `examples/container/Dockerfile`, matching your host uid/gid:

   ```bash
   docker build -t flywheel-agent:latest \
     --build-arg AGENT_UID=$(id -u) --build-arg AGENT_GID=$(id -g) \
     examples/container/
   ```

   The image contract (`examples/container/Dockerfile`):
   - **The baked `USER` UID must equal the host uid.** Bind-mounted files must come back host-owned. The strategy pre-flights this (`Docker::check_image_uid`, `crates/flywheel-container/src/docker.rs`); a mismatch fails fast with a `--build-arg AGENT_UID=...` hint. This is the #1 bind-mount gotcha.
   - **`ENTRYPOINT ["sleep", "infinity"]`** — the container stays alive so the orchestrator can `docker exec` the agent CLI into it.
   - **The selected agent's CLI must be on PATH** (`claude`, `codex`, `agy`; the Dockerfile installs all three as root before dropping privileges).
   - For tasks whose agent needs project tooling (compilers, package managers), add it to the image. Command graders run host-side (see Limitations), so they use the host toolchain.

2. **Authenticate (subscription-first).** For Codex and Gemini see [Codex and Gemini](#codex-and-gemini). For Claude Code, mint a long-lived subscription token and export it:

   ```bash
   claude setup-token
   export CLAUDE_CODE_OAUTH_TOKEN=...
   ```

3. **Run the worker:**

   ```bash
   fw worker --sandbox container --image flywheel-agent:latest
   ```

See [cli.md](cli.md) for `flywheel worker` / `fw worker`.

## Auth modes

Claude Code's auth mode is detected (`auto`, `detect_auth_mode`): `oauth` when `CLAUDE_CODE_OAUTH_TOKEN` is set, else `session` when `~/.claude/.credentials.json` exists, else `api_key` when `ANTHROPIC_API_KEY` is set, else the worker refuses to start (`ConfigError::NoCredential`) (`ContainerAuth`, `crates/flywheel-container/src/auth.rs`, resolved by `resolve_auth`, `crates/flywheel-container/src/config.rs`). The token is read from a named env var **at run time** and never written to any file. The container env (the token included) reaches `docker run` through a private `--env-file` (mode 0600, removed once the client exits; `Docker::start_container`, `crates/flywheel-container/src/docker.rs`), never as `-e KEY=VALUE` on the argv, which every local user can read via `ps`. An env entry the env-file format cannot carry (a value with a line break or NUL, a malformed name) fails the container start with `DockerError::InvalidEnv`, naming only the key.

| Mode | How | Subscription | Notes |
| --- | --- | --- | --- |
| `oauth` | `CLAUDE_CODE_OAUTH_TOKEN` (from `claude setup-token`) | yes | **Recommended.** Long-lived token via env; no on-disk state, no refresh. |
| `session` | bind-mount `~/.claude` read-write | yes | Reuses a prior `claude /login`; mounted RW so OAuth refresh persists. Container user must be UID-matched to the host owner of the dir. |
| `api_key` | raw `ANTHROPIC_API_KEY` | no | Not a subscription. |
| `none` | nothing injected | — | Not auto-selected; direct `ContainerConfig` construction only. |

An unset or empty token var is a clear `ConfigError::MissingToken`, never a silent unauthenticated run.

**Security: a subscription mode refuses to coexist with `ANTHROPIC_API_KEY` in the container env.** `ANTHROPIC_API_KEY` takes precedence over the subscription token in the CLI's auth order, so the key would silently win and the session would never be used. `ContainerAuth::resolve` fails with `AuthError::ApiKeyConflict` if a subscription mode (`oauth`/`session`) finds the key in the container env. Remove the key to authenticate with the subscription.

## Codex and Gemini

Your own `~/.codex` and agy's Google login are never mounted or copied. Set one of these for the worker (`resolve_agent_auth`, `crates/flywheel-container/src/config.rs`); the first that is set wins, and with none the worker refuses to start and says what to set.

| Agent | Set | Billing |
| --- | --- | --- |
| Codex | `--account NAME`: that login's own directory (`fw hub account add NAME --agent codex`) | ChatGPT plan |
| Codex | `FLYWHEEL_CONTAINER_CODEX_HOME=DIR`, a login made for containers | ChatGPT plan |
| Codex | `OPENAI_API_KEY`, else `CODEX_API_KEY` | API |
| Gemini | `GEMINI_API_KEY` | API |
| Gemini | `AGY_ADC_AUTH=true` and `GOOGLE_APPLICATION_CREDENTIALS=FILE` (mounted read-only; `GOOGLE_CLOUD_PROJECT` and `GOOGLE_CLOUD_LOCATION` pass through) | Google Cloud |

```bash
mkdir -p ~/.codex-container && CODEX_HOME=~/.codex-container codex login
export FLYWHEEL_CONTAINER_CODEX_HOME=~/.codex-container
fw worker --agent codex --sandbox container --image flywheel-agent:latest
```

- The Codex directory is mounted read-write at `/home/agent/.codex`, so the agent can read that login. Use a separate login, not a copy of `~/.codex`: two copies invalidate each other's refresh token.
- `--account` stays refused for Claude Code in a container, and gemini has no accounts.
- With an API key, Codex is started with a model provider that reads the key from the environment, because `codex app-server` ignores the variable by itself. agy ignores `GEMINI_API_KEY` until its settings say `"modelProvider": "gemini"`, so that file is written in the container when the image has none.
- A run parked on a usage limit continues its conversation only if the conversation outlives the container: with the mounted Codex directory. Otherwise it starts fresh from the worktree as it was left.

## Network policy

Every run uses `allow`: the default bridge, full egress. The backend can also attach a container to a Docker `--internal` network (no egress) or to an operator-provisioned egress-proxy network (`resolve_network`, `crates/flywheel-container/src/network.rs`), with no silent full-egress fallback (`NetworkError::EgressNetworkRequired`); those modes have no flag or config key today.

## exec_timeout watchdog

The exec timeout (built in: `1800` seconds) is the hard wall-clock ceiling for the **whole in-container run**: it becomes the flywheel-agents run ceiling (`RunRequest.timeout_seconds`), so on expiry the runtime terminates the agent's in-container process group (SIGTERM, grace, SIGKILL -- each a `docker exec kill` against the pgid the agent wrapper recorded under `/tmp`) and then the `docker exec` client, and the run surfaces as a structured `IterationResult.failure` with `error_type = "timeout"` (no exception; a nonzero agent exit surfaces as `error_type = "agent_exit"`). `0` means unbounded (not recommended); `build_container_config` maps `0` to no ceiling.

Non-agent in-container commands (`Docker::exec_in_container`) use the same mechanism: the command runs under a wrapper that records its pgid in `/tmp/flywheel-exec-<uuid>.pgid` (removed on a normal exit); on `ExecOptions.timeout` the group gets SIGTERM, `kill_grace` (default 5s), then SIGKILL (which also removes the file), and only then is the client killed. SIGTERM-ignoring grandchildren do not survive.

The harness hang-watchdog is also live on this path: every stream-json line the agent emits is normalized into events forwarded to `InvocationRequest.on_message`, so `hang_timeout_seconds` sees container liveness and can be used alongside `exec_timeout`.

## Git metadata mounts

The agent commits its own work in the container (an uncommitted tree parks as `uncommitted-work`). A linked worktree's `.git` is a file naming host paths outside the worktree (`gitdir: <repo>/.git/worktrees/<id>`, then `commondir`), so the strategy also bind-mounts the repository's **common git dir at the path the `.git` file names** (`git_metadata_mounts`, `crates/flywheel-container/src/gitdir.rs`). Without it every in-container `git` command fails with `fatal: not a git repository`.

| Mount | Mode | Why |
|---|---|---|
| worktree -> `/home/agent/workspace` | rw | the agent's edits |
| `<repo>/.git` -> same path (relative gitdirs resolve against the workdir) | rw | a commit writes objects, the task branch ref, and the per-worktree index/HEAD |
| `<repo>/.git/config` | ro | host git reads it: a planted `core.fsmonitor`/`core.hooksPath`/filter would run on the host |
| `<repo>/.git/hooks` (created empty if missing) | ro | hooks run on the host at landing and in the operator's checkout |

**Security:** the agent can read and rewrite any ref and object of the repository (other branches, `main`) -- the same reach it has on the worktree backend, where the agent runs as the host user. It cannot change the shared repo config or hooks. Residual: the worktree's own `.git` file is agent-writable (as before this mount), so it can redirect git commands run *in that worktree*. A plain directory or a `.git` directory sandbox gets no extra mounts.

## Shared build jobserver

A worker whose environment carries a FIFO jobserver (`MAKEFLAGS` / `CARGO_MAKEFLAGS` with `--jobserver-auth=fifo:PATH`, as every `fw hub` session gets from its build budget) bind-mounts the FIFO at the same path (rw) and passes those variables into every `docker exec` (`crates/flywheel-container/src/jobserver.rs`), so container builds draw from the host's pool. Without one, the run and exec argv are unchanged.

## Container lifecycle and orphan reap

Containers are started without `--rm` so a dead sandbox stays inspectable (`docker logs`, exit code) until teardown (`stop` + `rm`; a `stop` that exceeds the management ceiling falls through to `rm -f`) or the exit-time registry removes it. A container whose teardown removal failed stays registered, so the exit-time flush retries it. Each container carries owner labels: host, pid, and (Linux) process start time and pid namespace. At worker boot, `reap_container_orphans` (on a background thread alongside the first cycle, joined before the worker exits) removes only flywheel containers whose owner is provably dead **on this host and in this pid namespace** (pid gone, or pid reused by another process); live owners, other hosts', and other namespaces' containers (sibling WSL2 distros, containerised workers) are never touched. Containers without owner labels (pre-0.6.0) are treated as orphans.

## Limitations operators must know

1. **The host environment does not reach the in-container agent.** The policy bridge builds the container config with an empty `env` (`container_config_from_policy`), so only the auth token and an operator-constructed `ContainerConfig.env` reach the container. Capabilities and the promoted harness overlay do not reach it either: the in-container agent configuration carries only model, effort, permission policy and login (`container_agent_configuration`, `crates/flywheel-worktree/src/daemon.rs`). Closing this is a follow-on, not shipped.

2. **Command graders run host-side.** The agent runs in the container, but command graders run on the host against the **bind-mounted worktree**. Running them inside the container is the known "grade-outside-container" gap, out of scope for v1.

## Settings

| Setting | Source |
| --- | --- |
| backend | `fw worker --sandbox container` |
| image | `fw worker --image IMAGE` (required) |
| model | `--model`, else the `model` config key; neither is `ConfigError::MissingModel` (the CLI is invoked with an explicit `--model`) |
| agent, effort | `--agent`, `--effort` |
| auth | detected per agent (above) |
| exec timeout | 1800s |
| network | `allow` |

## The seam and the example

The backend is built on the `SandboxHandle` seam (`crates/flywheel-orchestrator/src/strategy.rs`): `prepare_sandbox` returns a handle carrying `path` (the host worktree), `env_contribution`, an `invoke_wrapper` that runs the iteration in the container, and a per-task `teardown` that disposes the container after landing. See [strategy.md](strategy.md).

- `examples/container/Dockerfile` — the agent image template (the contract above).
- `examples/container/run_e2e.sh` — end-to-end check: drives `fw worker --once` on the container backend and asserts the task lands on main and the container is removed.

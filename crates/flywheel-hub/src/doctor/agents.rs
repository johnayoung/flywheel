use super::{Check, Level, PROBE_TIMEOUT};
use crate::accounts::codex;
use crate::agent::{self, SessionKind};
use crate::review::runner::{self, Spec};
use std::ffi::OsStr;
use std::path::Path;

pub(crate) fn bounded(program: &Path, args: &[&str]) -> Option<runner::Output> {
    let program = program.to_string_lossy();
    runner::run(&Spec {
        program: &program,
        dir: Path::new("/"),
        args: args.iter().map(|a| (*a).to_owned()).collect(),
        stdin: None,
        timeout: PROBE_TIMEOUT,
        limit: 64 * 1024,
    })
    .ok()
}

pub(crate) fn first_line(text: &str) -> String {
    text.lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or_default()
        .to_owned()
}

pub(crate) fn agent_check(
    kind: SessionKind,
    path: Option<&OsStr>,
    hub_path: Option<&OsStr>,
) -> Check {
    let programs = agent::AgentPrograms::default();
    let name = programs.program(kind).unwrap_or_default();
    let (id, install) = (kind.as_str(), kind.traits().install);
    let Some(program) = agent::resolve_program(name, path) else {
        let level = if kind.traits().expected {
            Level::Warn
        } else {
            Level::Info
        };
        return Check::new(
            id,
            level,
            format!("`{name}` not found on PATH: {id} sessions cannot start"),
        )
        .fix(format!("{install}, or ignore it if you do not run {id}"));
    };
    let mut check = match bounded(&program, &["--version"]) {
        Some(out) if out.success() => Check::new(
            id,
            Level::Ok,
            format!("{} ({})", program.display(), first_line(&out.stdout_text())),
        ),
        Some(out) => Check::new(
            id,
            Level::Fail,
            format!(
                "{} --version failed: {}",
                program.display(),
                first_line(&out.error_text())
            ),
        )
        .fix(format!("reinstall it ({install})")),
        None => Check::new(
            id,
            Level::Fail,
            format!("{} could not be run", program.display()),
        )
        .fix(format!("reinstall it ({install})")),
    };
    if let Some(hub_path) = hub_path {
        match agent::resolve_program(name, Some(hub_path)) {
            None => {
                check.level = check.level.max(Level::Warn);
                check = check
                    .detail(format!("the running hub's PATH has no `{name}`"))
                    .fix(
                        "restart the hub from a shell where it is on PATH (`fw hub stop`, then \
                         `fw hub start`; sessions are restored)",
                    );
            }
            Some(theirs) if theirs != program => {
                check = check.detail(format!("the running hub runs {}", theirs.display()));
            }
            Some(_) => {}
        }
    }
    check
}

pub(crate) fn claude_check(ask: impl Fn(&[&str]) -> Option<runner::Output>) -> Check {
    use agent::claude::{AUTOCOMPACT_SINCE, SAFE_AUTH_STATUS_SINCE};
    use agent::codex::hooks::version_text;
    let id = "claude setup";
    let version = ask(&["--version"])
        .filter(runner::Output::success)
        .and_then(|out| agent::parse_version(&out.stdout_text()));
    let Some(version) = version else {
        return Check::new(id, Level::Warn, "cannot tell the version of Claude Code")
            .fix("run `claude --version` by hand: a first run may wait on a prompt or an update");
    };
    let old = (version < AUTOCOMPACT_SINCE).then(|| {
        format!(
            "Claude Code {} is older than {}, the first to compact at the hub's {} token point",
            version_text(version),
            version_text(AUTOCOMPACT_SINCE),
            agent::claude::AUTOCOMPACT_WINDOW
        )
    });
    if version < SAFE_AUTH_STATUS_SINCE {
        return Check::new(id, Level::Warn, old.unwrap_or_default())
            .detail(format!(
                "sign-in not checked: before {} asking for it could sign you out",
                version_text(SAFE_AUTH_STATUS_SINCE)
            ))
            .fix("run `claude update`");
    }
    let signed_in = ask(&["auth", "status", "--json"])
        .and_then(|out| serde_json::from_slice::<serde_json::Value>(&out.stdout).ok())
        .and_then(|said| said["loggedIn"].as_bool());
    match (signed_in, old) {
        (Some(false), old) => {
            let check = Check::new(
                id,
                Level::Warn,
                "Claude Code is not signed in: its sessions stop at a login screen",
            )
            .fix("run `claude auth login`");
            match old {
                Some(old) => check.detail(format!("{old}: run `claude update` too")),
                None => check,
            }
        }
        (_, Some(old)) => Check::new(id, Level::Warn, old).fix("run `claude update`"),
        (None, None) => Check::new(
            id,
            Level::Warn,
            "Claude Code did not say whether it is signed in",
        )
        .fix("run `claude auth status` by hand"),
        (Some(true), None) => {
            Check::new(id, Level::Ok, "Claude Code is recent enough and signed in")
        }
    }
}

pub(crate) fn hooks_check(claude: Option<&Path>, exe: Option<&Path>) -> Check {
    let id = "claude hooks";
    let Some(exe) = exe else {
        return Check::new(id, Level::Warn, "cannot locate this program for the hooks");
    };
    let report = vec![exe.to_string_lossy().into_owned(), "hub".to_owned()];
    let reporter = bounded(exe, &["hub", "report", "--help"]);
    if !reporter.as_ref().is_some_and(runner::Output::success) {
        return Check::new(
            id,
            Level::Fail,
            format!(
                "the hooks' command `{} hub report` does not run",
                exe.display()
            ),
        )
        .fix("reinstall flywheel (`cargo install --path crates/flywheel`)");
    }
    let Some(claude) = claude else {
        return Check::new(id, Level::Info, "skipped (no claude)");
    };
    let value = agent::claude::hub_settings(&agent::claude::Wiring {
        report: Some(&report),
        ..agent::claude::Wiring::default()
    });
    if let Err(problem) = hooks_shape(&value) {
        return Check::new(
            id,
            Level::Fail,
            format!("the hub's --settings are malformed: {problem}"),
        )
        .fix("a flywheel bug: reinstall a released build and report it");
    }
    let events = value["hooks"].as_object().map_or(0, serde_json::Map::len);
    match bounded(claude, &["--settings", &value.to_string(), "--version"]) {
        Some(out) if out.success() => Check::new(
            id,
            Level::Ok,
            format!(
                "claude takes the hub's --settings JSON ({events} hook events, each running `{} \
                 hub report`)",
                exe.display()
            ),
        )
        .detail(
            "claude checks hook entries only when a session starts: a Claude session's dot \
             turning to working on its first prompt confirms them",
        ),
        Some(out) => Check::new(
            id,
            Level::Fail,
            format!(
                "claude refused the hub's --settings: {}",
                first_line(&out.error_text())
            ),
        )
        .fix("update Claude Code (`claude update`); status would fall back to screen reading"),
        None => Check::new(id, Level::Warn, "claude --settings did not answer in time")
            .fix("run `claude --version` by hand: a first run may wait on a prompt or an update"),
    }
}

pub(crate) fn codex_checks(program: &Path, exe: Option<&Path>, state_dir: &Path) -> Vec<Check> {
    let shared = codex::shared_home_from_env().filter(|h| h.is_dir());
    let inside_a_login = std::env::var_os(codex::HOME_ENV)
        .is_some_and(|home| codex::is_login_home(Path::new(&home)));
    let default = match shared.as_deref().filter(|_| inside_a_login) {
        Some(home) => sign_in_check(None, codex::sign_in_at(program, home), "codex login"),
        None => codex_login_check(bounded(program, &["login", "status"]).as_ref()),
    };
    let mut checks = vec![default, codex_hooks_check(program, shared.as_deref(), exe)];
    for login in codex::list(state_dir) {
        let home = codex::home(state_dir, &login.name);
        let fix = codex::login_command(state_dir, &login.name);
        checks.push(sign_in_check(
            Some(&login.name),
            codex::sign_in_at(program, &home),
            &fix,
        ));
        let mut hooks = codex_hooks_check(program, Some(&home), exe);
        hooks.summary = format!("login {}: {}", login.name, hooks.summary);
        checks.push(hooks);
    }
    checks
}

fn sign_in_check(login: Option<&str>, state: codex::SignIn, fix: &str) -> Check {
    let id = "codex login";
    let who = login.map_or_else(|| "Codex".to_owned(), |name| format!("login {name}"));
    match state {
        codex::SignIn::In => Check::new(id, Level::Ok, format!("{who}: signed in")),
        codex::SignIn::Out => Check::new(
            id,
            Level::Warn,
            format!("{who}: not signed in, its sessions stop at a login screen"),
        )
        .fix(format!("run `{fix}`")),
        codex::SignIn::Unknown => Check::new(
            id,
            Level::Warn,
            format!("{who}: `codex login status` gave no answer"),
        )
        .fix("run it by hand: a first run may wait on a prompt"),
    }
}

pub(crate) fn codex_login_check(out: Option<&runner::Output>) -> Check {
    let id = "codex login";
    match out {
        Some(out) if out.success() => {
            let said = [out.stdout_text(), out.error_text()]
                .iter()
                .map(|t| first_line(t))
                .find(|l| !l.is_empty())
                .unwrap_or_else(|| "logged in".to_owned());
            Check::new(id, Level::Ok, said)
        }
        Some(_) => Check::new(
            id,
            Level::Warn,
            "Codex is not logged in: its sessions stop at a login screen",
        )
        .fix("run `codex login`"),
        None => Check::new(
            id,
            Level::Warn,
            "`codex login status` did not answer in time",
        )
        .fix("run it by hand: a first run may wait on a prompt"),
    }
}

fn codex_hooks_check(program: &Path, home: Option<&Path>, exe: Option<&Path>) -> Check {
    use agent::codex::hooks;
    let id = "codex hooks";
    let Some(exe) = exe else {
        return Check::new(id, Level::Warn, "cannot locate this program for the hooks");
    };
    let Some(version) = hooks::installed_version(program) else {
        return Check::new(
            id,
            Level::Warn,
            format!(
                "cannot tell the version of {}: Codex sessions are read from the screen only",
                program.display()
            ),
        )
        .fix("install Codex from npm (`npm install -g @openai/codex`)");
    };
    if let Some(old) = hooks::too_old(version) {
        return Check::new(id, Level::Warn, old).fix("run `codex update`");
    }
    let report = vec![exe.to_string_lossy().into_owned(), "hub".to_owned()];
    match hooks::look_up(program, home.map(Path::as_os_str), version, &report) {
        Ok(trust) => Check::new(
            id,
            Level::Ok,
            format!(
                "Codex {} accepts the hub's {} hooks",
                hooks::version_text(version),
                trust.len()
            ),
        ),
        Err(e) => Check::new(
            id,
            Level::Warn,
            format!("{e}: Codex sessions are read from the screen only"),
        )
        .fix(
            "check that `codex features list` shows hooks on and that no managed config turns them \
             off, then start a new session",
        ),
    }
}

pub fn hooks_shape(settings: &serde_json::Value) -> Result<(), String> {
    let hooks = settings["hooks"]
        .as_object()
        .ok_or("`hooks` is not an object")?;
    if hooks.is_empty() {
        return Err("no hook events".into());
    }
    for (event, groups) in hooks {
        let groups = groups
            .as_array()
            .ok_or(format!("`{event}` is not a list"))?;
        for group in groups {
            if group.get("matcher").is_some_and(|m| !m.is_string()) {
                return Err(format!("a `{event}` matcher is not a string"));
            }
            let entries = group["hooks"]
                .as_array()
                .filter(|e| !e.is_empty())
                .ok_or(format!("a `{event}` group has no `hooks` list"))?;
            for entry in entries {
                if entry["type"] == "http" {
                    if entry["url"].as_str().is_none_or(str::is_empty) {
                        return Err(format!("a `{event}` http hook has no url"));
                    }
                    continue;
                }
                if entry["type"] != "command" {
                    return Err(format!("a `{event}` hook is not of type command"));
                }
                if entry["command"].as_str().is_none_or(str::is_empty) {
                    return Err(format!("a `{event}` hook has no command"));
                }
                if entry.get("args").is_some_and(|a| {
                    !a.as_array()
                        .is_some_and(|a| a.iter().all(serde_json::Value::is_string))
                }) {
                    return Err(format!("a `{event}` hook's args are not strings"));
                }
                if entry.get("timeout").is_some_and(|t| !t.is_u64()) {
                    return Err(format!("a `{event}` hook's timeout is not a number"));
                }
            }
        }
    }
    Ok(())
}

pub(crate) fn gemini_check(program: &Path, home: Option<&Path>) -> Check {
    use agent::gemini::{TESTED_SINCE, home_dir};
    let id = "gemini setup";
    let version = bounded(program, &["--version"])
        .filter(runner::Output::success)
        .and_then(|out| agent::parse_version(&out.stdout_text()));
    if version.is_none_or(|v| v < TESTED_SINCE) {
        let (major, minor, patch) = TESTED_SINCE;
        return Check::new(
            id,
            Level::Warn,
            format!(
                "agy is older than {major}.{minor}.{patch}, the first version the hub knows how \
                 to read"
            ),
        )
        .fix("run `agy update`");
    }
    match bounded(program, &["login", "--status"]) {
        Some(out) if out.success() => {}
        Some(_) => {
            return Check::new(id, Level::Warn, "agy is not signed in to a Google account")
                .fix("run `agy login` in a terminal");
        }
        None => {
            return Check::new(id, Level::Warn, "agy did not say whether it is signed in")
                .fix("run `agy login --status` by hand");
        }
    }
    let onboarded = home_dir(home.map(Path::as_os_str))
        .and_then(|dir| std::fs::read(dir.join("cache/onboarding.json")).ok())
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
        .is_some_and(|state| state["onboardingComplete"] == true);
    if !onboarded {
        return Check::new(id, Level::Warn, "agy's first-run setup is not finished")
            .fix("run `agy` once in a terminal and answer its questions, then quit it");
    }
    Check::new(
        id,
        Level::Ok,
        "agy is recent enough, signed in, and past its first-run setup",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn said(code: i32, stdout: &str, stderr: &str) -> runner::Output {
        runner::Output {
            code: Some(code),
            stdout: stdout.as_bytes().to_vec(),
            stderr: stderr.to_owned(),
            truncated: false,
            timed_out: false,
        }
    }

    fn claude(version: &str, auth: Option<runner::Output>) -> (Check, bool) {
        let asked = std::cell::Cell::new(false);
        let check = claude_check(|args| {
            if args == ["--version"] {
                return Some(said(0, &format!("{version} (Claude Code)\n"), ""));
            }
            assert_eq!(args, ["auth", "status", "--json"]);
            asked.set(true);
            auth.clone()
        });
        (check, asked.get())
    }

    #[test]
    fn claude_is_checked_for_sign_in_and_version_without_repeating_who_is_signed_in() {
        let signed_in = said(
            0,
            r#"{"loggedIn": true, "email": "someone@example.com"}"#,
            "",
        );
        let signed_out = said(1, r#"{"loggedIn": false}"#, "");
        let (ok, _) = claude("2.1.330", Some(signed_in.clone()));
        assert_eq!(ok.level, Level::Ok);
        assert!(!format!("{ok:?}").contains("someone"));
        let (out, _) = claude("2.1.354", Some(signed_out.clone()));
        assert_eq!(out.level, Level::Warn);
        assert_eq!(out.fix.as_deref(), Some("run `claude auth login`"));
        let (silent, _) = claude("2.1.354", None);
        assert_eq!(silent.level, Level::Warn);
        assert!(silent.summary.contains("did not say"));
        let (old, asked) = claude("2.1.329", Some(signed_in));
        assert!(asked);
        assert!(old.summary.contains("2.1.330"));
        assert_eq!(old.fix.as_deref(), Some("run `claude update`"));
        let (both, _) = claude("2.1.317", Some(signed_out));
        assert!(format!("{both:?}").contains("claude update"));
        assert_eq!(both.fix.as_deref(), Some("run `claude auth login`"));
    }

    #[test]
    fn an_old_claude_is_never_asked_for_its_sign_in() {
        let (check, asked) = claude("2.1.316", None);
        assert!(!asked);
        assert_eq!(check.level, Level::Warn);
        assert_eq!(check.fix.as_deref(), Some("run `claude update`"));
        assert!(!claude_check(|_| None).summary.is_empty());
    }

    #[test]
    fn a_codex_login_is_read_from_its_exit_code_and_a_failure_says_what_to_run() {
        let ok = codex_login_check(Some(&said(0, "", "Logged in using ChatGPT\n")));
        assert_eq!(ok.level, Level::Ok);
        assert!(ok.summary.contains("Logged in using ChatGPT"));
        for out in [Some(said(1, "", "Not logged in\n")), None] {
            let failed = codex_login_check(out.as_ref());
            assert_eq!(failed.level, Level::Warn);
            assert!(failed.fix.is_some());
        }
    }
}

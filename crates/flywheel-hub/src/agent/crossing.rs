use super::{AgentLaunch, SessionKind, claude, codex, gemini};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    ReadOnly,
    Ask,
    Edits,
    Auto,
    Unchecked,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Crossing {
    pub launch: AgentLaunch,
    pub note: String,
}

pub fn level(kind: SessionKind, launch: &AgentLaunch) -> Level {
    if launch.bypasses_permissions() {
        return Level::Unchecked;
    }
    let mode = launch.permission_mode.as_deref();
    match kind {
        SessionKind::Claude => match mode {
            Some("plan" | claude::READ_ONLY_MODE) => Level::ReadOnly,
            Some("acceptEdits") => Level::Edits,
            Some("auto") => Level::Auto,
            _ => Level::Ask,
        },
        SessionKind::Codex => match (launch.approval.as_deref(), launch.sandbox.as_deref()) {
            (Some("never"), Some("read-only")) => Level::ReadOnly,
            (Some("untrusted"), _) => Level::Ask,
            (_, Some("workspace-write")) => Level::Edits,
            (_, Some("danger-full-access")) => Level::Auto,
            _ => Level::Ask,
        },
        SessionKind::Gemini => match mode {
            Some("plan" | gemini::READ_ONLY_MODE) => Level::ReadOnly,
            Some("accept-edits") => Level::Edits,
            Some("auto") => Level::Auto,
            _ => Level::Ask,
        },
        SessionKind::Shell => Level::ReadOnly,
    }
}

pub fn launch_at(kind: SessionKind, level: Level) -> AgentLaunch {
    let mode = |mode: &str| AgentLaunch {
        permission_mode: Some(mode.to_owned()),
        ..AgentLaunch::default()
    };
    let policy = |approval: &str, sandbox: &str| AgentLaunch {
        approval: Some(approval.to_owned()),
        sandbox: Some(sandbox.to_owned()),
        ..AgentLaunch::default()
    };
    match (kind, level) {
        (kind, Level::ReadOnly) => AgentLaunch::read_only(kind),
        (SessionKind::Claude, Level::Ask) => mode("manual"),
        (SessionKind::Claude, Level::Edits) => mode("acceptEdits"),
        (SessionKind::Claude, Level::Auto) => mode("auto"),
        (SessionKind::Claude, Level::Unchecked) => mode(claude::BYPASS_MODE),
        (SessionKind::Codex, Level::Ask | Level::Edits) => policy("on-request", "read-only"),
        (SessionKind::Codex, Level::Auto) => policy("on-request", "workspace-write"),
        (SessionKind::Codex, Level::Unchecked) => policy("never", "danger-full-access"),
        (SessionKind::Gemini, Level::Ask) => mode(gemini::ASK_MODE),
        (SessionKind::Gemini, Level::Edits) => mode("accept-edits"),
        (SessionKind::Gemini, Level::Auto) => mode("auto"),
        (SessionKind::Gemini, Level::Unchecked) => mode(gemini::BYPASS_MODE),
        (SessionKind::Shell, _) => AgentLaunch::default(),
    }
}

pub fn permission_words(launch: &AgentLaunch) -> String {
    let words: Vec<String> = [
        launch.permission_mode.clone(),
        launch.approval.as_ref().map(|a| format!("approval {a}")),
        launch.sandbox.as_ref().map(|s| format!("sandbox {s}")),
    ]
    .into_iter()
    .flatten()
    .collect();
    if words.is_empty() {
        "its CLI's default".to_owned()
    } else {
        words.join(", ")
    }
}

fn narrower(from: SessionKind, launch: &AgentLaunch, to: SessionKind) -> Option<&'static str> {
    let level = level(from, launch);
    let sandboxed = from == SessionKind::Codex && level == Level::Edits;
    let open = from == SessionKind::Codex && level == Level::Auto;
    match (to, level) {
        _ if launch.permission_mode.is_none()
            && launch.approval.is_none()
            && launch.sandbox.is_none() =>
        {
            Some("the hub cannot read a CLI's own default, so it asks")
        }
        (SessionKind::Codex, Level::Edits) => {
            Some("Codex cannot free edits and still ask about commands, so it asks about both")
        }
        (SessionKind::Codex, Level::Auto) => {
            Some("its commands stay in the workspace, with no network, unless you approve")
        }
        (SessionKind::Claude | SessionKind::Gemini, _) if sandboxed => {
            Some("it has no such sandbox, so commands ask")
        }
        (SessionKind::Claude | SessionKind::Gemini, _) if open => {
            Some("it still asks about what it judges unsafe")
        }
        _ => None,
    }
}

pub fn cross(from: SessionKind, launch: &AgentLaunch, to: SessionKind) -> Crossing {
    let crossed = launch_at(to, level(from, launch));
    let why =
        narrower(from, launch, to).map_or_else(String::new, |why| format!("; narrower: {why}"));
    let note = format!(
        "It runs on {}, permissions: {} (the nearest to {}'s {} that is not wider{why}).",
        to.traits().label,
        permission_words(&crossed),
        from.traits().label,
        permission_words(launch),
    );
    Crossing {
        launch: crossed,
        note,
    }
}

pub fn reviewer_words(kind: SessionKind) -> &'static str {
    match kind {
        SessionKind::Claude => {
            "Read-only: it has no edit tools, and the hub's hook refuses any command it does not \
             know to only read."
        }
        SessionKind::Codex | SessionKind::Gemini | SessionKind::Shell => read_only_words(kind),
    }
}

pub fn read_only_words(kind: SessionKind) -> &'static str {
    match kind {
        SessionKind::Claude => "Read-only: Claude Code's plan mode refuses edits.",
        SessionKind::Codex => "Read-only: Codex's sandbox blocks every write.",
        SessionKind::Gemini => {
            "Read-only: the hub's hook refuses edits and any command it does not know to only read \
             (agy has no read-only mode of its own)."
        }
        SessionKind::Shell => "",
    }
}

pub fn check_model(kind: SessionKind, model: &str) -> Result<(), String> {
    super::validate_model(model)?;
    let fits = match kind {
        SessionKind::Claude => claude::takes_model(model),
        SessionKind::Codex => codex::takes_model(model),
        SessionKind::Gemini => gemini::takes_model(model),
        SessionKind::Shell => false,
    };
    if fits {
        return Ok(());
    }
    Err(format!(
        "model {model:?} is not one {} runs: name {}, or leave model out for its default",
        kind.traits().label,
        kind.traits().models
    ))
}

pub fn chosen(raw: Option<&str>) -> Result<Option<SessionKind>, String> {
    match raw.map(str::trim).filter(|r| !r.is_empty()) {
        None => Ok(None),
        Some(name) => SessionKind::parse(&name.to_ascii_lowercase())
            .filter(|kind| kind.is_agent())
            .map(Some)
            .ok_or_else(|| format!("agent {name:?} is not one of {}", super::agents_or())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use SessionKind::{Claude, Codex, Gemini};

    fn mode(mode: &str) -> AgentLaunch {
        AgentLaunch {
            permission_mode: Some(mode.into()),
            ..AgentLaunch::default()
        }
    }

    fn policy(approval: &str, sandbox: &str) -> AgentLaunch {
        AgentLaunch {
            approval: Some(approval.into()),
            sandbox: Some(sandbox.into()),
            ..AgentLaunch::default()
        }
    }

    #[test]
    fn every_level_maps_to_a_launch_its_agent_takes_and_never_a_wider_one() {
        let mut launches: Vec<(SessionKind, AgentLaunch)> = Vec::new();
        for m in claude::PERMISSION_MODES {
            launches.push((Claude, mode(m)));
        }
        for m in gemini::PERMISSION_MODES {
            launches.push((Gemini, mode(m)));
        }
        for approval in codex::APPROVALS {
            for sandbox in codex::SANDBOXES {
                launches.push((Codex, policy(approval, sandbox)));
            }
        }
        for kind in SessionKind::agents() {
            launches.push((kind, AgentLaunch::default()));
        }
        for (from, launch) in &launches {
            for to in SessionKind::agents().filter(|to| to != from) {
                let crossed = cross(*from, launch, to);
                crossed.launch.validated(to).unwrap();
                assert!(
                    level(to, &crossed.launch) <= level(*from, launch),
                    "{from:?} {launch:?} -> {crossed:?}"
                );
                assert!(crossed.launch.model.is_none());
                assert!(crossed.note.contains("not wider"), "{}", crossed.note);
            }
        }
    }

    #[test]
    fn the_documented_table_holds() {
        let to = |from, launch: &AgentLaunch, to| cross(from, launch, to).launch;
        assert_eq!(
            to(Claude, &mode("manual"), Codex),
            policy("on-request", "read-only")
        );
        assert_eq!(
            to(Claude, &mode("acceptEdits"), Codex),
            policy("on-request", "read-only")
        );
        assert_eq!(
            to(Claude, &mode("auto"), Codex),
            policy("on-request", "workspace-write")
        );
        assert_eq!(
            to(Claude, &mode("bypassPermissions"), Codex),
            policy("never", "danger-full-access")
        );
        assert_eq!(
            to(Claude, &mode("plan"), Gemini),
            mode(gemini::READ_ONLY_MODE)
        );
        assert_eq!(to(Claude, &mode("dontAsk"), Gemini), mode("default"));
        assert_eq!(to(Gemini, &mode("auto"), Claude), mode("auto"));
        assert_eq!(
            to(Codex, &policy("on-request", "workspace-write"), Claude),
            mode("acceptEdits")
        );
        assert_eq!(
            to(Codex, &policy("never", "read-only"), Claude),
            mode("plan")
        );
        assert_eq!(
            to(Codex, &policy("on-request", "danger-full-access"), Gemini),
            mode("auto")
        );
        assert_eq!(to(Codex, &AgentLaunch::default(), Claude), mode("manual"));
    }

    #[test]
    fn a_narrower_level_says_why() {
        let note = cross(Claude, &mode("acceptEdits"), Codex).note;
        assert!(note.contains("narrower: Codex cannot free edits"), "{note}");
        let note = cross(Claude, &AgentLaunch::default(), Gemini).note;
        assert!(note.contains("cannot read a CLI's own default"), "{note}");
        let same = cross(Claude, &mode("plan"), Codex).note;
        assert!(!same.contains("narrower"), "{same}");
    }

    #[test]
    fn a_model_of_another_agent_is_refused_with_the_ones_that_fit() {
        for (kind, good) in [
            (Claude, "opus"),
            (Claude, "claude-haiku-5-5"),
            (Claude, "claude-opus-5-5[1m]"),
            (Codex, "gpt-6-luna"),
            (Codex, "my-local-model"),
            (Gemini, "gemini-4-hydrogen-low"),
            (Gemini, "claude-opus-5-5-low"),
        ] {
            check_model(kind, good).unwrap();
        }
        for (kind, bad, names) in [
            (Claude, "gpt-6-luna", "haiku"),
            (Claude, "gemini-4-hydrogen-low", "haiku"),
            (Claude, "claude-opus-5-5-low", "haiku"),
            (Codex, "haiku", "fw hub models --agent codex"),
            (Codex, "claude-haiku-5-5", "fw hub models --agent codex"),
            (
                Codex,
                "gemini-4-hydrogen-low",
                "fw hub models --agent codex",
            ),
            (Gemini, "sonnet", "fw hub models --agent gemini"),
            (Gemini, "claude-haiku-5-5", "fw hub models --agent gemini"),
            (Gemini, "gpt-6-luna", "fw hub models --agent gemini"),
        ] {
            let why = check_model(kind, bad).unwrap_err();
            assert!(why.contains(names) && why.contains(bad), "{why}");
        }
    }

    #[test]
    fn an_agent_is_named_or_refused() {
        assert_eq!(chosen(None), Ok(None));
        assert_eq!(chosen(Some(" ")), Ok(None));
        assert_eq!(chosen(Some("Codex")), Ok(Some(Codex)));
        for bad in ["shell", "gpt"] {
            assert!(
                chosen(Some(bad))
                    .unwrap_err()
                    .contains("claude, codex or gemini")
            );
        }
    }
}

use crate::agent::SessionKind;
use crate::state::SessionRecord;
use std::path::Path;

const INTERACTIVE_SHELLS: [&str; 10] = [
    "sh", "bash", "zsh", "fish", "dash", "ksh", "mksh", "tcsh", "csh", "nu",
];
const INTERACTIVE_FLAGS: [&str; 3] = ["-l", "-i", "--login"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestorePlan {
    pub command: Vec<String>,
    pub how: RestoreHow,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestoreHow {
    Relaunch,
    Resume,
    Shell,
}

impl RestoreHow {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Relaunch => "relaunched",
            Self::Resume => "resumed its conversation",
            Self::Shell => "as a fresh shell",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Resumable {
    pub enabled: bool,
    pub conversation_exists: bool,
}

pub fn plan(record: &SessionRecord, default_shell: &[String], resume: Resumable) -> RestorePlan {
    match record.kind {
        SessionKind::Shell if is_interactive_shell(&record.command) => RestorePlan {
            command: record.command.clone(),
            how: RestoreHow::Relaunch,
        },
        SessionKind::Claude | SessionKind::Codex
            if resume.enabled
                && resume.conversation_exists
                && record.agent_session_id.is_some()
                && !record.command.is_empty() =>
        {
            RestorePlan {
                command: record.command.clone(),
                how: RestoreHow::Resume,
            }
        }
        SessionKind::Shell | SessionKind::Claude | SessionKind::Codex => {
            shell_fallback(default_shell)
        }
    }
}

fn shell_fallback(default_shell: &[String]) -> RestorePlan {
    RestorePlan {
        command: default_shell.to_vec(),
        how: RestoreHow::Shell,
    }
}

fn is_interactive_shell(argv: &[String]) -> bool {
    let Some((program, args)) = argv.split_first() else {
        return false;
    };
    let name = Path::new(program)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let name = name.trim_start_matches('-');
    INTERACTIVE_SHELLS.contains(&name)
        && args.iter().all(|a| INTERACTIVE_FLAGS.contains(&a.as_str()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::SessionState;
    use chrono::Utc;

    const RESUMABLE: Resumable = Resumable {
        enabled: true,
        conversation_exists: true,
    };
    const NOTHING: Resumable = Resumable {
        enabled: true,
        conversation_exists: false,
    };

    fn record(kind: SessionKind, command: &[&str]) -> SessionRecord {
        SessionRecord {
            id: "s".into(),
            workspace_id: "w".into(),
            name: "n".into(),
            kind,
            cwd: "/tmp".into(),
            command: command.iter().map(|s| (*s).to_owned()).collect(),
            agent_session_id: None,
            created_at: Utc::now(),
            state: SessionState::stopped(Utc::now(), true),
            fallback_command: None,
            worktree: None,
            companion_of: None,
            launch: None,
            reviewer: None,
            review_of: None,
            reviewing: None,
            account: None,
            continues: None,
            opened_by: None,
            handoffs: Vec::new(),
            rulings: Vec::new(),
            work_state: None,
            first_prompt: None,
            answer: None,
            start_sessions: None,
            start_requests: Vec::new(),
            starts_made: 0,
            remote_children: Vec::new(),
            owner: None,
            ending: None,
            ended: None,
            end_requests: Vec::new(),
            stale: None,
            never_relaunch: false,
            no_build_budget: false,
            labels: Default::default(),
        }
    }

    #[test]
    fn interactive_shells_relaunch_as_recorded() {
        let shell = vec!["/bin/zsh".to_owned()];
        for argv in [
            &["/bin/bash"][..],
            &["zsh", "-l"],
            &["/usr/bin/fish", "--login", "-i"],
            &["-bash"],
        ] {
            let plan = plan(&record(SessionKind::Shell, argv), &shell, RESUMABLE);
            assert_eq!(plan.how, RestoreHow::Relaunch, "{argv:?}");
            assert_eq!(plan.command, argv.to_vec(), "{argv:?}");
        }
    }

    #[test]
    fn a_previous_fallback_does_not_change_the_plan() {
        let shell = vec!["/bin/zsh".to_owned()];
        let mut agent = record(SessionKind::Claude, &["/usr/bin/claude"]);
        agent.fallback_command = Some(vec!["/bin/bash".to_owned()]);
        assert_eq!(plan(&agent, &shell, NOTHING).command, shell);
        let mut interactive = record(SessionKind::Shell, &["/bin/bash"]);
        interactive.fallback_command = Some(vec!["/bin/zsh".to_owned()]);
        assert_eq!(
            plan(&interactive, &shell, NOTHING).how,
            RestoreHow::Relaunch
        );
    }

    #[test]
    fn commands_and_agents_come_back_as_a_fresh_shell() {
        let shell = vec!["/bin/zsh".to_owned()];
        for (kind, argv) in [
            (SessionKind::Shell, &["/bin/sh", "-c", "make deploy"][..]),
            (SessionKind::Shell, &["bash", "script.sh"]),
            (SessionKind::Shell, &["vim", "notes"]),
            (SessionKind::Shell, &[]),
            (SessionKind::Claude, &["/usr/bin/claude"]),
            (SessionKind::Codex, &["codex"]),
        ] {
            let plan = plan(&record(kind, argv), &shell, NOTHING);
            assert_eq!(
                plan,
                RestorePlan {
                    command: shell.clone(),
                    how: RestoreHow::Shell,
                },
                "{kind:?} {argv:?}"
            );
        }
    }

    #[test]
    fn agents_with_a_conversation_resume_as_themselves() {
        let shell = vec!["/bin/zsh".to_owned()];
        for (kind, argv) in [
            (SessionKind::Claude, &["/usr/bin/claude"][..]),
            (SessionKind::Codex, &["codex"]),
        ] {
            let mut agent = record(kind, argv);
            agent.agent_session_id = Some("0b9f6c1e-2f43-4c55-9a51-6d1e4b0d8c11".into());
            agent.fallback_command = Some(vec!["/bin/bash".to_owned()]);
            assert_eq!(
                plan(&agent, &shell, RESUMABLE),
                RestorePlan {
                    command: argv.iter().map(|s| (*s).to_owned()).collect(),
                    how: RestoreHow::Resume,
                },
                "{kind:?}"
            );
            assert_eq!(plan(&agent, &shell, NOTHING).how, RestoreHow::Shell);
            let off = Resumable {
                enabled: false,
                conversation_exists: true,
            };
            assert_eq!(plan(&agent, &shell, off).how, RestoreHow::Shell);
            agent.agent_session_id = None;
            assert_eq!(plan(&agent, &shell, RESUMABLE).how, RestoreHow::Shell);
        }
        let mut script = record(SessionKind::Shell, &["/bin/sh", "-c", "x"]);
        script.agent_session_id = Some("0b9f6c1e-2f43-4c55-9a51-6d1e4b0d8c11".into());
        assert_eq!(plan(&script, &shell, RESUMABLE).how, RestoreHow::Shell);
    }
}

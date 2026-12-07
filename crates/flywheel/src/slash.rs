pub const SLASH_HELP: &str = "help";
pub const SLASH_STATUS: &str = "status";
pub const SLASH_APPROVE: &str = "approve";
pub const SLASH_REJECT: &str = "reject";
pub const SLASH_INTERRUPT: &str = "interrupt";
pub const SLASH_ARCHIVE: &str = "archive";
pub const SLASH_HISTORY: &str = "history";
pub const SLASH_WORKER: &str = "worker";
pub const SLASH_AUTOPILOT: &str = "autopilot";
pub const SLASH_QUIT: &str = "quit";
pub const SLASH_EXIT: &str = "exit";

pub const SLASH_COMMANDS: [&str; 11] = [
    SLASH_HELP,
    SLASH_STATUS,
    SLASH_APPROVE,
    SLASH_REJECT,
    SLASH_INTERRUPT,
    SLASH_ARCHIVE,
    SLASH_HISTORY,
    SLASH_WORKER,
    SLASH_AUTOPILOT,
    SLASH_QUIT,
    SLASH_EXIT,
];

pub const HELP_LINES: [&str; 12] = [
    "available slash commands",
    "  /help               show this list",
    "  /status             show the selected/viewed run's lifecycle status",
    "  /approve            approve the parked manual gate",
    "  /reject [feedback]  reject the parked manual gate (optional feedback)",
    "  /interrupt          interrupt the run",
    "  /archive            archive completed phases",
    "  /history            list finished runs (enter opens a run's session)",
    "  /worker start|stop  spawn or gracefully stop the supervised worker",
    "  /autopilot start|stop  spawn or stop the supervised autopilot daemon",
    "  /quit               exit (prompts to detach or stop running daemons)",
    "  /exit               stop ALL supervised daemons and exit immediately",
];

pub fn help_text() -> String {
    HELP_LINES.join("\n")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlashCommand {
    pub verb: String,
    pub argument: String,
    pub raw: String,
}

pub fn is_slash(text: &str) -> bool {
    text.starts_with('/') && text.trim().len() > 1
}

pub fn parse_slash(text: &str) -> Option<SlashCommand> {
    let stripped = text.trim_start();
    let body = stripped.strip_prefix('/')?;
    if body.is_empty() || body.starts_with(char::is_whitespace) {
        return Some(SlashCommand {
            verb: String::new(),
            argument: String::new(),
            raw: body.to_owned(),
        });
    }
    let (head, tail) = match body.split_once(' ') {
        Some((head, tail)) => (head, tail),
        None => (body, ""),
    };
    Some(SlashCommand {
        verb: head.trim().to_owned(),
        argument: tail.trim().to_owned(),
        raw: body.to_owned(),
    })
}

pub fn unknown_command_notice(verb: &str) -> String {
    format!("unknown slash command /{verb}; try /help")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_slash_requires_a_verb_after_the_sigil() {
        assert!(is_slash("/help"));
        assert!(is_slash("/reject needs work"));
        assert!(!is_slash("/"));
        assert!(!is_slash("/   "));
        assert!(!is_slash(""));
        assert!(!is_slash("help"));
        assert!(!is_slash(" /help"));
    }

    #[test]
    fn parse_slash_splits_verb_and_argument() {
        let cmd = parse_slash("/reject needs more tests ").unwrap();
        assert_eq!(cmd.verb, "reject");
        assert_eq!(cmd.argument, "needs more tests");
        assert_eq!(cmd.raw, "reject needs more tests ");
    }

    #[test]
    fn parse_slash_isolated_verb_has_empty_argument() {
        let cmd = parse_slash("/approve").unwrap();
        assert_eq!(cmd.verb, "approve");
        assert_eq!(cmd.argument, "");
        assert_eq!(cmd.raw, "approve");
    }

    #[test]
    fn parse_slash_bare_sigil_or_leading_space_yields_empty_verb() {
        let cmd = parse_slash("/").unwrap();
        assert_eq!(cmd.verb, "");
        assert_eq!(cmd.raw, "");
        let cmd = parse_slash("/ status").unwrap();
        assert_eq!(cmd.verb, "");
        assert_eq!(cmd.argument, "");
        assert_eq!(cmd.raw, " status");
    }

    #[test]
    fn parse_slash_tolerates_leading_whitespace_and_rejects_non_slash() {
        let cmd = parse_slash("   /worker start").unwrap();
        assert_eq!(cmd.verb, "worker");
        assert_eq!(cmd.argument, "start");
        assert!(parse_slash("worker start").is_none());
    }

    #[test]
    fn help_text_names_every_verb() {
        let text = help_text();
        for verb in SLASH_COMMANDS {
            assert!(text.contains(&format!("/{verb}")), "missing /{verb}");
        }
        assert!(text.starts_with("available slash commands\n"));
        assert_eq!(text.lines().count(), HELP_LINES.len());
    }

    #[test]
    fn unknown_command_notice_names_verb_and_help() {
        assert_eq!(
            unknown_command_notice("nope"),
            "unknown slash command /nope; try /help"
        );
        assert_eq!(
            unknown_command_notice(""),
            "unknown slash command /; try /help"
        );
    }
}

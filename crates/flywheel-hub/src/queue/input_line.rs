mod claude;
mod codex;
mod gemini;

use crate::agent::SessionKind;

fn dialog_up(rows: &[&str]) -> bool {
    rows.iter()
        .rev()
        .filter(|r| !r.trim().is_empty())
        .take(4)
        .any(|r| r.to_lowercase().contains("esc to cancel"))
}

fn is_rule(row: &str) -> bool {
    let row = row.trim();
    row.chars().count() >= 20 && row.chars().all(|c| c == '─')
}

fn chars<'a>(rows: impl IntoIterator<Item = &'a str>) -> usize {
    let words: Vec<&str> = rows.into_iter().flat_map(str::split_whitespace).collect();
    words.join(" ").chars().count()
}

pub(crate) fn unsent_on_screen(kind: SessionKind, rows: &[String]) -> Option<usize> {
    let rows: Vec<&str> = rows.iter().map(|r| r.trim_end()).collect();
    if dialog_up(&rows) {
        return None;
    }
    match kind {
        SessionKind::Claude => claude::unsent(&rows),
        SessionKind::Codex => codex::unsent(&rows),
        SessionKind::Gemini => gemini::unsent(&rows),
        SessionKind::Shell => None,
    }
}

pub(crate) fn menu_took_the_input(kind: SessionKind, rows: &[String], typed: &str) -> bool {
    let rows: Vec<&str> = rows.iter().map(|r| r.trim_end()).collect();
    match kind {
        SessionKind::Codex => {
            codex::unsent(&rows).is_none()
                && !typed.trim_start().starts_with(|c: char| c.is_ascii_digit())
        }
        SessionKind::Gemini => gemini::menu(&rows),
        SessionKind::Claude | SessionKind::Shell => false,
    }
}

pub(crate) fn gemini_text(rows: &[String]) -> Option<String> {
    let rows: Vec<&str> = rows.iter().map(|r| r.trim_end()).collect();
    gemini::text(&rows)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows(text: &str) -> Vec<String> {
        text.lines().map(str::to_owned).collect()
    }

    fn fixture(name: &str) -> Vec<String> {
        let path = format!("{}/detect/fixtures/{name}.txt", env!("CARGO_MANIFEST_DIR"));
        rows(&std::fs::read_to_string(path).unwrap())
    }

    #[test]
    fn claudes_prompt_box_is_read_empty_or_holding_text() {
        for name in [
            "claude-idle",
            "claude-done",
            "claude-working",
            "claude-question-cancelled",
        ] {
            assert_eq!(
                unsent_on_screen(SessionKind::Claude, &fixture(name)),
                Some(0),
                "{name}"
            );
        }
        let rule = "─".repeat(60);
        let held = rows(&format!(
            "● Done.\n\n{rule}\n❯ Is Wintermute doing LP activity?\n{rule}\n  ⏵⏵ bypass permissions on · 1 shell still running\n"
        ));
        assert_eq!(unsent_on_screen(SessionKind::Claude, &held), Some(32));
        let two_lines = rows(&format!("{rule}\n❯ one\n  two three\n{rule}\n"));
        assert_eq!(unsent_on_screen(SessionKind::Claude, &two_lines), Some(13));
    }

    #[test]
    fn a_dialog_or_a_screen_without_the_box_is_not_read() {
        for name in [
            "claude-ask-question",
            "claude-ask-question-narrow",
            "claude-permission-bash",
            "claude-permission-write",
            "claude-trust",
            "claude-transcript-view",
        ] {
            assert_eq!(
                unsent_on_screen(SessionKind::Claude, &fixture(name)),
                None,
                "{name}"
            );
        }
        for name in ["codex-approval-exec", "codex-approval-patch", "codex-trust"] {
            assert_eq!(
                unsent_on_screen(SessionKind::Codex, &fixture(name)),
                None,
                "{name}"
            );
        }
        assert_eq!(
            unsent_on_screen(SessionKind::Shell, &rows("$ ls -la")),
            None
        );
    }

    #[test]
    fn codexs_composer_is_read_empty_or_holding_text() {
        let empty = rows("  /status - show current session configuration\n›\n  ? for shortcuts\n");
        assert_eq!(unsent_on_screen(SessionKind::Codex, &empty), Some(0));
        let held = rows("• Done.\n› fix the tests\n  ? for shortcuts\n");
        assert_eq!(unsent_on_screen(SessionKind::Codex, &held), Some(13));
    }

    #[test]
    fn a_menu_or_a_dialog_is_no_prompt_line_and_takes_no_enter() {
        let codex = SessionKind::Codex;
        for name in [
            "codex-rate-limit-switch",
            "codex-hooks-review",
            "codex-trust",
        ] {
            assert_eq!(unsent_on_screen(codex, &fixture(name)), None, "{name}");
            assert!(
                menu_took_the_input(codex, &fixture(name), "go on"),
                "{name}"
            );
        }
        let typed = rows("• Done.\n› 1. fix the tests\n  ? for shortcuts\n");
        assert!(!menu_took_the_input(codex, &typed, "1. fix the tests"));
        assert!(!menu_took_the_input(codex, &fixture("codex-idle"), "go on"));
        let gemini = SessionKind::Gemini;
        for name in ["gemini-approval-command", "gemini-trust", "gemini-question"] {
            assert_eq!(unsent_on_screen(gemini, &fixture(name)), None, "{name}");
            assert!(
                menu_took_the_input(gemini, &fixture(name), "go on"),
                "{name}"
            );
        }
        for name in ["gemini-idle", "gemini-working", "gemini-completion"] {
            assert!(
                !menu_took_the_input(gemini, &fixture(name), "go on"),
                "{name}"
            );
        }
    }

    #[test]
    fn gemini_input_is_read_between_its_rules() {
        let unsent = |name: &str| unsent_on_screen(SessionKind::Gemini, &fixture(name));
        assert_eq!(unsent("gemini-idle"), Some(0));
        assert_eq!(unsent("gemini-working"), Some(0));
        assert_eq!(unsent("gemini-approval-command"), None);
        assert_eq!(unsent("gemini-mcp-screen"), None);
        assert_eq!(unsent("gemini-mode-hint"), Some(0));
        let rule = "─".repeat(40);
        let screen = |typed: &str| rows(&format!("{rule}\n> {typed}\n{rule}\nstatus"));
        let typed = |text: &str| unsent_on_screen(SessionKind::Gemini, &screen(text));
        assert_eq!(
            typed("Plan mode: research & plan only (shift+tab\n  to cycle)"),
            Some(0)
        );
        assert_eq!(typed("fix it"), Some(6));
        assert_eq!(unsent("gemini-mode-hint-narrow"), Some(0));
        assert_eq!(typed("Fix mode: this..."), Some(17));
        assert_eq!(gemini_text(&screen("/mcp")).as_deref(), Some("/mcp"));
        assert_eq!(gemini_text(&screen("")).as_deref(), Some(""));
        assert_eq!(gemini_text(&fixture("gemini-mcp-screen")), None);
        assert_eq!(gemini_text(&fixture("gemini-approval-command")), None);
        assert_eq!(unsent("gemini-completion"), Some(4));
        assert_eq!(
            gemini_text(&fixture("gemini-completion")).as_deref(),
            Some("/mcp")
        );
    }
}

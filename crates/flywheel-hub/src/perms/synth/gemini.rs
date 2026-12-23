use super::*;
use crate::perms::gemini as rules;
use crate::util::shell_quote;

pub fn from_hook(payload: &serde_json::Value, cwd: &Path) -> Option<Request> {
    let claude = claude::from_hook(payload, cwd)?;
    Some(Request::new(
        SessionKind::Gemini,
        claude.tool,
        claude.target,
        "hook",
    ))
}

fn screen(tool: &str, target: Target) -> Option<Request> {
    Some(Request::new(
        SessionKind::Gemini,
        tool.to_owned(),
        target,
        "screen",
    ))
}

fn is_rule(row: &str) -> bool {
    let row = row.trim();
    row.chars().count() >= 20 && row.chars().all(|c| c == '─')
}

fn banner(rows: &[&str]) -> Option<Request> {
    let end = rows.iter().rposition(|r| {
        r.trim()
            .strip_prefix('┃')
            .is_some_and(|t| t.trim().starts_with("ctrl+k approve"))
    })?;
    let start = rows[..end]
        .iter()
        .rposition(|r| r.contains(" needs approval for "))?;
    let tool = rows[start].rsplit(" needs approval for ").next()?.trim();
    let body: Vec<&str> = rows[start + 1..end]
        .iter()
        .map(|r| r.trim().trim_start_matches('┃').trim())
        .filter(|r| !r.is_empty() && !is_rule(r))
        .collect();
    if tool != "Bash" || body.is_empty() {
        return None;
    }
    screen(
        "Bash",
        Target::Command {
            command: body.join("\n"),
        },
    )
}

pub fn from_screen(rows: &[String], cwd: &Path) -> Option<Request> {
    let rows: Vec<&str> = rows.iter().map(|r| r.trim_end()).collect();
    let Some(ask) = rows.iter().rposition(|r| {
        let row = r.trim();
        row == "Run this command?" || (row.starts_with("Allow ") && row.ends_with('?'))
    }) else {
        return banner(&rows);
    };
    let top = rows[..ask].iter().rposition(|r| is_rule(r))?;
    let title = rows[..top].last()?.trim();
    let mut body = rows[top + 1..ask]
        .iter()
        .copied()
        .filter(|r| !r.trim().is_empty());
    match title {
        "Command" => {
            let command: Vec<&str> = body
                .skip_while(|r| r.trim() != "Requesting permission for:")
                .skip(1)
                .map(str::trim)
                .collect();
            let command = command.join("\n");
            (!command.is_empty())
                .then(|| screen("Bash", Target::Command { command }))
                .flatten()
        }
        "MCP" => {
            let (server, tool) = body.next()?.trim().split_once('/')?;
            let name = format!("mcp__{server}__{tool}");
            screen(&name.clone(), Target::Tool { name })
        }
        title => {
            let tool = match title {
                "Create file" => "Write",
                "Edit file" | "Edit files" => "Edit",
                _ => return None,
            };
            let row = body.next()?.trim();
            let path = row
                .split_once("  ")
                .map_or(row, |(path, _)| path)
                .to_owned();
            screen(
                tool,
                Target::Edit {
                    path: absolute(&path, cwd),
                },
            )
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Candidate {
    pub text: String,
    pub kind: &'static str,
    pub risk: Risk,
    pub sentence: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Proposal {
    pub rules: Vec<Candidate>,
    pub candidates: Vec<Candidate>,
    pub notes: Vec<String>,
}

pub fn candidate(
    raw: &str,
    kind: &'static str,
    anchors: &Anchors,
    repo: &Path,
) -> Result<Candidate, String> {
    let text = rules::parse(raw)?;
    let (Some(risk), Some(sentence)) = (
        rules::risk(&text, anchors, repo),
        rules::describe(&text, anchors),
    ) else {
        return Err(format!("{text:?}: the hub cannot tell what this covers"));
    };
    Ok(Candidate {
        text,
        kind,
        risk,
        sentence,
    })
}

fn propose_command(request: &Request, anchors: &Anchors, repo: &Path) -> Proposal {
    let found = super::codex::propose(request, anchors, repo);
    let as_rules = |list: Vec<super::codex::Candidate>| -> Vec<Candidate> {
        list.into_iter()
            .filter_map(|c| {
                let words: Vec<String> = c.pattern.iter().map(|w| shell_quote(w)).collect();
                let text = format!("command({})", words.join(" "));
                candidate(&text, c.kind, anchors, repo).ok()
            })
            .collect()
    };
    let wanted = found.rules.len();
    let mut proposal = Proposal {
        rules: as_rules(found.rules),
        candidates: as_rules(found.candidates),
        notes: found.notes,
    };
    if proposal.rules.len() < wanted {
        proposal.rules.clear();
        proposal
            .notes
            .push("agy's rules hold plain words only, not these quotes: approve it once".into());
    }
    proposal
}

pub fn propose(request: &Request, anchors: &Anchors, repo: &Path) -> Proposal {
    let mut proposal = Proposal::default();
    let mut texts: Vec<(String, &'static str)> = Vec::new();
    match &request.target {
        Target::Command { .. } => return propose_command(request, anchors, repo),
        Target::Edit { path } | Target::Read { path } => {
            let action = if matches!(request.target, Target::Edit { .. }) {
                "write_file"
            } else {
                "read_file"
            };
            texts.push((format!("{action}({})", path.display()), "file"));
            if let Some(dir) = path.parent().filter(|dir| *dir != Path::new("/")) {
                texts.push((format!("{action}({})", dir.display()), "dir"));
            }
        }
        Target::Fetch { url } => match rule::url_host(url) {
            Some(host) => texts.push((format!("read_url({host})"), "domain")),
            None => proposal.notes.push("the URL has no host".into()),
        },
        Target::Tool { name } => {
            match name
                .strip_prefix("mcp__")
                .and_then(|rest| rest.split_once("__"))
            {
                Some((server, tool)) => {
                    texts.push((format!("mcp({server}/{tool})"), "tool"));
                    texts.push((format!("mcp({server}/*)"), "server"));
                }
                None => proposal
                    .notes
                    .push(format!("agy has no allow rule for {name}: approve it once")),
            }
        }
    }
    proposal.candidates = texts
        .iter()
        .filter_map(|(text, kind)| candidate(text, kind, anchors, repo).ok())
        .collect();
    match proposal.candidates.first() {
        Some(first) if !first.risk.dangerous => proposal.rules.push(first.clone()),
        Some(_) => proposal
            .notes
            .push("no rule narrow enough to offer: only a typed confirmation writes one".into()),
        None => {}
    }
    proposal
}

pub(crate) fn yes_key(options: &[String]) -> Option<&'static str> {
    if let Some(yes) = options
        .iter()
        .map(|o| o.trim_start_matches(['>', ' ']))
        .find(|o| o.starts_with("1. Yes"))
    {
        return (!yes.contains("always") && !yes.contains("settings.json")).then_some("1");
    }
    options
        .iter()
        .any(|o| {
            o.trim_start_matches('┃')
                .trim()
                .starts_with("ctrl+k approve")
        })
        .then_some("\u{b}")
}

pub(crate) fn no_key(options: &[String]) -> Option<String> {
    options.iter().rev().find_map(|o| {
        let (digit, label) = o.trim_start_matches(['>', ' ']).split_once(". ")?;
        let once =
            label.starts_with("No") && !label.starts_with("No, and") && !label.contains("always");
        (once && digit.len() == 1 && digit.bytes().all(|b| b.is_ascii_digit()))
            .then(|| digit.to_owned())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows(name: &str) -> Vec<String> {
        let path = format!(
            "{}/detect/fixtures/gemini-{name}.txt",
            env!("CARGO_MANIFEST_DIR")
        );
        std::fs::read_to_string(path)
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    #[test]
    fn a_command_is_read_off_its_dialog_and_off_a_subagents_banner() {
        for (name, command) in [
            ("approval-command", "touch c.txt"),
            ("approval-subagent", "touch sub.txt"),
        ] {
            let ask = from_screen(&rows(name), Path::new("/r")).unwrap();
            assert_eq!(ask.tool, "Bash", "{name}");
            assert!(
                matches!(&ask.target, Target::Command { command: c } if c == command),
                "{name}"
            );
        }
        assert!(from_screen(&rows("question"), Path::new("/r")).is_none());
        assert!(from_screen(&rows("idle"), Path::new("/r")).is_none());
    }

    #[test]
    fn an_edit_and_an_mcp_call_name_their_target() {
        let edit = from_screen(&rows("approval-edit"), Path::new("/r")).unwrap();
        assert!(matches!(edit.target, Target::Edit { .. }), "{}", edit.tool);
        let mcp = from_screen(&rows("approval-mcp"), Path::new("/r")).unwrap();
        assert!(mcp.tool.starts_with("mcp__"), "{}", mcp.tool);
    }

    #[test]
    fn no_presses_the_dialogs_own_refusal_and_never_one_that_lasts() {
        for (name, key) in [
            ("approval-command", Some("4")),
            ("approval-edit", Some("2")),
            ("approval-mcp", Some("4")),
            ("approval-subagent", None),
            ("idle", None),
        ] {
            assert_eq!(no_key(&rows(name)).as_deref(), key, "{name}");
        }
        let wrapped = [
            "1. Yes, allow",
            "2. No, deny tool",
            "3. No, and",
            "always deny",
        ];
        assert_eq!(
            no_key(&wrapped.map(str::to_owned)).as_deref(),
            Some("2"),
            "a wrapped option"
        );
    }

    #[test]
    fn yes_never_presses_an_option_that_lasts() {
        let options = |all: &[&str]| all.iter().map(|o| (*o).to_owned()).collect::<Vec<_>>();
        assert_eq!(
            yes_key(&options(&["1. Yes, run command", "2. No, cancel"])),
            Some("1")
        );
        assert_eq!(yes_key(&options(&["1. Yes, and always allow"])), None);
        assert_eq!(
            yes_key(&options(&["1. Yes (Persist to settings.json)"])),
            None
        );
        assert_eq!(
            yes_key(&options(&["┃ ctrl+k approve · alt+j manage"])),
            Some("\u{b}")
        );
    }
}

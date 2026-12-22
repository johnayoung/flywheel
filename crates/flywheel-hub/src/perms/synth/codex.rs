use super::*;

fn option_row(line: &str) -> bool {
    let t = line.trim_start().trim_start_matches('›').trim_start();
    let digits = t.chars().take_while(char::is_ascii_digit).count();
    digits > 0 && t[digits..].starts_with(". ")
}

fn patched_files(patch: &str, cwd: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    for line in patch.lines() {
        let Some((verb, path)) = line
            .strip_prefix("*** ")
            .and_then(|rest| rest.split_once(": "))
        else {
            continue;
        };
        let path = absolute(path.trim(), cwd);
        let named = matches!(verb, "Update File" | "Add File" | "Delete File" | "Move to");
        if named && !files.contains(&path) {
            files.push(path);
        }
    }
    files
}

pub fn from_hook(payload: &serde_json::Value, cwd: &Path) -> Option<Request> {
    let tool = payload.get("tool_name")?.as_str()?.trim();
    let command = payload
        .pointer("/tool_input/command")
        .and_then(serde_json::Value::as_str)
        .filter(|c| !c.trim().is_empty());
    let mut also = Vec::new();
    let (tool, target) = match tool {
        "" => return None,
        "Bash" => (
            "exec",
            Target::Command {
                command: command?.trim().to_owned(),
            },
        ),
        "apply_patch" => {
            let mut files = patched_files(command?, cwd).into_iter();
            let path = files.next()?;
            also.extend(files);
            ("patch", Target::Edit { path })
        }
        other => (
            other,
            Target::Tool {
                name: other.to_owned(),
            },
        ),
    };
    Some(Request::new(SessionKind::Codex, tool.to_owned(), target, "hook").with_also(also))
}

fn mcp_request(rows: &[&str]) -> Option<Request> {
    let ask = rows
        .iter()
        .rposition(|r| r.trim().to_ascii_lowercase().starts_with("field 1/1"))
        .and_then(|at| {
            rows[at + 1..]
                .iter()
                .map(|r| r.trim())
                .find(|r| !r.is_empty())
        })?;
    let (server, tool) = ask
        .strip_prefix("Allow the ")?
        .strip_suffix("\"?")?
        .split_once(" MCP server to run tool \"")?;
    let name = format!("mcp__{server}__{tool}");
    Some(Request::new(
        SessionKind::Codex,
        name.clone(),
        Target::Tool { name },
        "screen",
    ))
}

pub fn from_screen(rows: &[String], cwd: &Path) -> Option<Request> {
    let rows: Vec<&str> = rows.iter().map(|r| r.trim_end()).collect();
    if let Some(at) = rows
        .iter()
        .rposition(|r| r.trim() == "Would you like to run the following command?")
    {
        let start = (at + 1..rows.len()).find(|&i| rows[i].trim_start().starts_with("$ "))?;
        let indent = rows[start].len() - rows[start].trim_start().len();
        let mut command = vec![rows[start].trim_start()[2..].to_owned()];
        for row in &rows[start + 1..] {
            if option_row(row) || row.trim_start().starts_with("Press enter") {
                break;
            }
            let cut = row.len() - row.trim_start().len();
            command.push(row[cut.min(indent)..].to_owned());
        }
        while command.last().is_some_and(|l| l.trim().is_empty()) {
            command.pop();
        }
        let command = command.join("\n").trim().to_owned();
        return (!command.is_empty()).then(|| {
            Request::new(
                SessionKind::Codex,
                "exec".into(),
                Target::Command { command },
                "screen",
            )
        });
    }
    if let Some(at) = rows.iter().rposition(|r| r.contains("Allow command?")) {
        let line = rows[at + 1..]
            .iter()
            .map(|r| r.trim().trim_matches('│').trim())
            .find(|r| r.starts_with("$ "))?;
        return Some(Request::new(
            SessionKind::Codex,
            "exec".into(),
            Target::Command {
                command: line[2..].trim().to_owned(),
            },
            "screen",
        ));
    }
    if let Some(at) = rows
        .iter()
        .rposition(|r| r.trim() == "Would you like to make the following edits?")
    {
        let path = rows[at + 1..]
            .iter()
            .take_while(|r| !option_row(r))
            .find_map(|r| r.trim().strip_prefix("Destination: "))
            .map(str::to_owned)
            .or_else(|| {
                rows[at + 1..].iter().find_map(|r| {
                    let t = r.trim();
                    let (path, rest) = t.split_once(" (+")?;
                    rest.ends_with(')').then(|| path.to_owned())
                })
            })?;
        return Some(Request::new(
            SessionKind::Codex,
            "patch".into(),
            Target::Edit {
                path: absolute(&path, cwd),
            },
            "screen",
        ));
    }
    mcp_request(&rows)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Candidate {
    pub pattern: Vec<String>,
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

fn starlark(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| "\"\"".into())
}

pub fn rule_text(pattern: &[String]) -> String {
    let items: Vec<String> = pattern.iter().map(|p| starlark(p)).collect();
    format!(
        "prefix_rule(pattern = [{}], decision = \"allow\", justification = \"allowed from fw hub\")",
        items.join(", ")
    )
}

pub fn candidate(
    pattern: Vec<String>,
    kind: &'static str,
    anchors: &Anchors,
    repo: &Path,
) -> Result<Candidate, String> {
    if pattern.is_empty() || pattern.len() > 32 {
        return Err("a prefix rule names 1-32 words".into());
    }
    if pattern
        .iter()
        .any(|w| w.is_empty() || w.chars().any(char::is_control) || w.len() > 200)
    {
        return Err("a prefix rule's words are 1-200 characters, no control characters".into());
    }
    let as_bash = Rule {
        tool: "Bash".into(),
        spec: Some(format!(
            "{} *",
            pattern
                .iter()
                .map(|w| crate::util::shell_quote(w))
                .collect::<Vec<_>>()
                .join(" ")
        )),
    };
    let risk = rule::risk(&as_bash, anchors, repo);
    let shown = pattern
        .iter()
        .map(|w| crate::util::shell_quote(w))
        .collect::<Vec<_>>()
        .join(" ");
    Ok(Candidate {
        text: rule_text(&pattern),
        sentence: format!("run `{shown}` (with any further arguments)"),
        pattern,
        kind,
        risk,
    })
}

pub fn propose(request: &Request, anchors: &Anchors, repo: &Path) -> Proposal {
    let mut proposal = Proposal::default();
    if let Target::Command { command } = &request.target
        && rule::pipes_to_shell(command)
    {
        proposal.notes.push(
            "this pipes into a shell or interpreter: approve it each time (no rule is safe)".into(),
        );
        return proposal;
    }
    if let Target::Tool { .. } = &request.target {
        proposal.notes.push(
            "Codex keeps its own answer for an MCP tool: pick \"Always allow\" in the terminal"
                .into(),
        );
        return proposal;
    }
    let Target::Command { command } = &request.target else {
        proposal.notes.push(
            "Codex has no per-file allow rule: its sandbox_mode (workspace-write) decides which edits need no approval".into(),
        );
        return proposal;
    };
    let parts = match shell::split(command) {
        Ok(parts) => parts,
        Err(e) => {
            proposal
                .notes
                .push(format!("cannot read the command ({e}): approve it once"));
            return proposal;
        }
    };
    let mut needing = Vec::new();
    for part in &parts {
        let words = shell::effective_words(&part.words);
        if words.is_empty() {
            continue;
        }
        if part.substitution || part.heredoc {
            proposal.notes.push(format!(
                "`{}` runs code a rule cannot see (a substitution, subshell, or heredoc): approve it each time",
                part.raw
            ));
            return proposal;
        }
        if needs_no_rule(part, words) {
            continue;
        }
        needing.push(words.to_vec());
    }
    if needing.is_empty() || needing.len() > MAX_PART_RULES {
        proposal
            .notes
            .push("no command here to write a rule for".into());
        return proposal;
    }
    let single = needing.len() == 1;
    let mut all_safe = true;
    for words in &needing {
        let texts: Vec<String> = words.iter().map(|w| w.text.clone()).collect();
        let (len, has_sub) = scoped_len(words);
        let mut list: Vec<Candidate> = Vec::new();
        let mut add = |pattern: Vec<String>, kind| {
            if list.iter().any(|c| c.pattern == pattern) {
                return;
            }
            if let Ok(c) = candidate(pattern, kind, anchors, repo) {
                list.push(c);
            }
        };
        add(texts.clone(), "exact");
        if has_sub {
            add(texts[..len].to_vec(), "scoped");
        }
        add(texts[..1].to_vec(), "program");
        let default = list
            .iter()
            .position(|c| c.kind == "scoped" && !c.risk.dangerous)
            .or_else(|| list.first().filter(|c| !c.risk.dangerous).map(|_| 0));
        match default {
            Some(i) => proposal.rules.push(list[i].clone()),
            None => all_safe = false,
        }
        if single {
            proposal.candidates = list;
        } else if let Some(i) = default {
            proposal.candidates.push(list[i].clone());
        }
    }
    if !all_safe {
        proposal.rules.clear();
        proposal
            .notes
            .push("no rule narrow enough to offer: only a typed confirmation writes one".into());
    }
    proposal
}

pub fn yes_key(options: &[String]) -> Option<&'static str> {
    options
        .iter()
        .any(|o| o == "1. Yes, proceed (y)" || o == "Yes (y)")
        .then_some("y")
}

pub fn form_key(rows: &[String]) -> Option<&'static str> {
    let rows: Vec<&str> = rows.iter().map(|r| r.trim_end()).collect();
    mcp_request(&rows)?;
    rows.iter()
        .any(|r| r.trim_start().starts_with("› 1. Allow "))
        .then_some("\r")
}

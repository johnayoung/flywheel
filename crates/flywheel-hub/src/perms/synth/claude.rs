use super::*;

const NOT_PERMISSIONS: &[&str] = &["AskUserQuestion", "ExitPlanMode", "EnterPlanMode"];

pub fn from_hook(payload: &serde_json::Value, cwd: &Path) -> Option<Request> {
    let tool = payload.get("tool_name")?.as_str()?.trim();
    if tool.is_empty() || NOT_PERMISSIONS.contains(&tool) {
        return None;
    }
    let input = payload
        .get("tool_input")
        .unwrap_or(&serde_json::Value::Null);
    let text = |key: &str| {
        input
            .get(key)
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
    };
    let target = match tool {
        "Bash" => Target::Command {
            command: text("command")?.to_owned(),
        },
        "Edit" | "Write" | "MultiEdit" | "NotebookEdit" => Target::Edit {
            path: absolute(text("file_path").or_else(|| text("notebook_path"))?, cwd),
        },
        "Read" | "Glob" | "Grep" | "LS" => Target::Read {
            path: absolute(text("file_path").or_else(|| text("path"))?, cwd),
        },
        "WebFetch" => Target::Fetch {
            url: text("url")?.to_owned(),
        },
        _ => Target::Tool {
            name: tool.to_owned(),
        },
    };
    Some(Request::new(
        SessionKind::Claude,
        tool.to_owned(),
        target,
        "hook",
    ))
}

fn is_rule_line(line: &str, c: char) -> bool {
    let t = line.trim();
    t.chars().count() >= 20 && t.chars().all(|x| x == c)
}

pub fn from_screen(rows: &[String], cwd: &Path) -> Option<Request> {
    let rows: Vec<&str> = rows.iter().map(|r| r.trim_end()).collect();
    let last = rows.iter().rposition(|r| !r.trim().is_empty())?;
    let footer = (last.saturating_sub(4)..=last)
        .rev()
        .find(|&i| rows[i].to_lowercase().contains("esc to cancel"))?;
    let top = rows[..footer].iter().rposition(|r| is_rule_line(r, '─'))?;
    let body: Vec<&str> = rows[top + 1..footer].to_vec();
    let mut lines = body.iter().copied().filter(|l| !l.trim().is_empty());
    let header = lines.next()?.trim();
    match header {
        "Bash command" => {
            let dashes: Vec<usize> = body
                .iter()
                .enumerate()
                .filter(|(_, l)| is_rule_line(l, '╌'))
                .map(|(i, _)| i)
                .collect();
            let (&a, &b) = (dashes.first()?, dashes.get(1)?);
            let command: Vec<&str> = body[a + 1..b]
                .iter()
                .map(|l| l.strip_prefix(' ').unwrap_or(l))
                .collect();
            let command = command.join("\n").trim().to_owned();
            (!command.is_empty()).then(|| {
                Request::new(
                    SessionKind::Claude,
                    "Bash".into(),
                    Target::Command { command },
                    "screen",
                )
            })
        }
        "Create file" | "Edit file" | "Overwrite file" => {
            let path = lines.next()?.trim();
            Some(Request::new(
                SessionKind::Claude,
                if header == "Edit file" {
                    "Edit"
                } else {
                    "Write"
                }
                .into(),
                Target::Edit {
                    path: absolute(path, cwd),
                },
                "screen",
            ))
        }
        "Read file" => {
            let path = lines
                .find_map(|l| l.trim().strip_prefix("Read(")?.strip_suffix(')'))
                .filter(|path| !path.is_empty())?;
            Some(Request::new(
                SessionKind::Claude,
                "Read".into(),
                Target::Read {
                    path: absolute(path, cwd),
                },
                "screen",
            ))
        }
        h if h.starts_with("Fetch") => {
            let url = body
                .iter()
                .flat_map(|l| l.split_whitespace())
                .find(|w| w.starts_with("https://") || w.starts_with("http://"))?;
            Some(Request::new(
                SessionKind::Claude,
                "WebFetch".into(),
                Target::Fetch {
                    url: url.to_owned(),
                },
                "screen",
            ))
        }
        _ => None,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Candidate {
    pub rule: String,
    pub kind: &'static str,
    pub risk: Risk,
    pub sentence: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Proposal {
    pub rules: Vec<String>,
    pub candidates: Vec<Candidate>,
    pub notes: Vec<String>,
}

fn bash_candidates(
    words: &[Word],
    anchors: &Anchors,
    repo: &Path,
) -> (Vec<Candidate>, Option<usize>) {
    let mut out: Vec<Candidate> = Vec::new();
    let mut push = |spec: String, kind: &'static str| {
        let raw = format!("Bash({spec})");
        let Ok(rule) = Rule::parse(&raw) else {
            return;
        };
        if out.iter().any(|c| rule::same(&c.rule, &raw)) {
            return;
        }
        out.push(Candidate {
            risk: rule::risk(&rule, anchors, repo),
            sentence: rule::describe(&rule, anchors),
            rule: raw,
            kind,
        });
    };
    let exact = rule::words_raw(words);
    push(exact, "exact");
    let (len, has_sub) = scoped_len(words);
    if has_sub {
        push(format!("{} *", rule::words_raw(&words[..len])), "scoped");
    }
    push(format!("{} *", words[0].raw), "program");
    let exact_ok = out.first().is_some_and(|c| !c.risk.dangerous);
    let scoped = out
        .iter()
        .position(|c| c.kind == "scoped" && !c.risk.dangerous);
    let default = scoped.or(exact_ok.then_some(0));
    (out, default)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Anchor {
    Project,
    User,
}

fn path_spec(path: &Path, anchors: &Anchors, anchor: Anchor) -> String {
    match (anchor, path.strip_prefix(&anchors.cwd)) {
        (Anchor::Project, Ok(rel)) if !rel.as_os_str().is_empty() => format!("/{}", rel.display()),
        _ => format!("/{}", path.display()),
    }
}

pub fn propose(request: &Request, anchors: &Anchors, repo: &Path, anchor: Anchor) -> Proposal {
    let mut proposal = Proposal::default();
    let candidate = |raw: String, kind: &'static str| -> Option<Candidate> {
        let rule = Rule::parse(&raw).ok()?;
        Some(Candidate {
            risk: rule::risk(&rule, anchors, repo),
            sentence: rule::describe(&rule, anchors),
            rule: raw,
            kind,
        })
    };
    match &request.target {
        Target::Command { command } if rule::pipes_to_shell(command) => {
            proposal.notes.push(
                "this pipes into a shell or interpreter: approve it each time (no rule is safe)"
                    .into(),
            );
        }
        Target::Command { command } => {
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
                let skip = part
                    .words
                    .iter()
                    .take_while(|w| shell::is_assignment(w))
                    .count();
                let words = shell::effective_words(&part.words[skip..]);
                if words.is_empty() {
                    continue;
                }
                if part.substitution || part.heredoc {
                    proposal.notes.push(format!(
                        "`{}` runs code a rule cannot see (a substitution, subshell, or heredoc): approve it each time",
                        part.raw
                    ));
                    proposal.rules.clear();
                    proposal.candidates.clear();
                    return proposal;
                }
                if skip > 0 {
                    proposal.notes.push(format!(
                        "`{}` starts with a variable assignment: Claude Code matches allow rules past known-safe variables only",
                        part.raw
                    ));
                }
                if part.redirect {
                    proposal.notes.push(format!(
                        "`{}` redirects to or from a file: Claude Code may still ask about that file",
                        part.raw
                    ));
                }
                if needs_no_rule(part, words) {
                    continue;
                }
                needing.push(words.to_vec());
            }
            if needing.is_empty() {
                proposal
                    .notes
                    .push("nothing in this command needs a rule".into());
                return proposal;
            }
            if needing.len() > MAX_PART_RULES {
                proposal.notes.push(format!(
                    "{} commands in one line: more than the {MAX_PART_RULES} rules one approval may add",
                    needing.len()
                ));
                return proposal;
            }
            let single = needing.len() == 1;
            let mut all_safe = true;
            for words in &needing {
                let (candidates, default) = bash_candidates(words, anchors, repo);
                match default {
                    Some(i) => proposal.rules.push(candidates[i].rule.clone()),
                    None => all_safe = false,
                }
                if single {
                    proposal.candidates = candidates;
                } else if let Some(i) = default {
                    proposal.candidates.push(candidates[i].clone());
                }
            }
            if !all_safe {
                proposal.rules.clear();
                proposal.notes.push(
                    "no rule narrow enough to offer: only a typed confirmation writes one".into(),
                );
            }
        }
        Target::Edit { path } | Target::Read { path } => {
            let tool = if matches!(request.target, Target::Edit { .. }) {
                "Edit"
            } else {
                "Read"
            };
            let file = path_spec(path, anchors, anchor);
            proposal
                .candidates
                .extend(candidate(format!("{tool}({file})"), "file"));
            if let Some(dir) = path.parent()
                && dir != Path::new("/")
            {
                let dir_spec = path_spec(dir, anchors, anchor);
                let dir_spec = if dir == anchors.cwd {
                    "/".to_owned()
                } else {
                    format!("{dir_spec}/")
                };
                proposal
                    .candidates
                    .extend(candidate(format!("{tool}({dir_spec}**)"), "dir"));
            }
            if let Some(first) = proposal.candidates.iter().find(|c| !c.risk.dangerous) {
                proposal.rules.push(first.rule.clone());
            } else {
                proposal
                    .notes
                    .push("this path is outside the repo or protected: only a typed confirmation writes a rule".into());
            }
            if tool == "Edit" {
                proposal.notes.push(
                    "Claude Code saves no file-edit approval on its own (it lasts the session); a rule here makes it standing".into(),
                );
            }
        }
        Target::Fetch { url } => {
            let Some(host) = rule::url_host(url) else {
                proposal.notes.push("the URL has no host".into());
                return proposal;
            };
            proposal
                .candidates
                .extend(candidate(format!("WebFetch(domain:{host})"), "domain"));
            let labels: Vec<&str> = host.split('.').collect();
            if labels.len() >= 3 {
                proposal.candidates.extend(candidate(
                    format!("WebFetch(domain:*.{})", labels[1..].join(".")),
                    "subdomains",
                ));
            }
            if let Some(first) = proposal.candidates.first().filter(|c| !c.risk.dangerous) {
                proposal.rules.push(first.rule.clone());
            }
        }
        Target::Tool { name } => {
            proposal.candidates.extend(candidate(name.clone(), "tool"));
            if let Some(rest) = name.strip_prefix("mcp__")
                && let Some((server, _)) = rest.split_once("__")
            {
                proposal
                    .candidates
                    .extend(candidate(format!("mcp__{server}__*"), "server"));
            }
            if let Some(first) = proposal.candidates.first().filter(|c| !c.risk.dangerous) {
                proposal.rules.push(first.rule.clone());
            }
        }
    }
    proposal
}

pub fn yes_key(options: &[String]) -> Option<&'static str> {
    options.iter().any(|o| o == "1. Yes").then_some("1")
}

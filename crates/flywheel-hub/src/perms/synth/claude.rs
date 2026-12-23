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

const WRAP_SLACK: usize = 2;

const GUTTER: char = '│';

const MCP_TOOL: &str = " Tool: (MCP)";

const HEADERS: [&str; 5] = [
    "Bash command",
    "Create file",
    "Edit file",
    "Overwrite file",
    "Read file",
];

fn header_of<'a>(rows: &[&'a str]) -> (&'a str, usize) {
    let title = rows[0];
    let Some(at) = title.find("· from ") else {
        let title = title.trim();
        return (title.split("   ").next().unwrap_or(title).trim(), 1);
    };
    let mut header = title[..at].trim();
    let column = title[..at].chars().count();
    let mut used = 1;
    for row in &rows[1..] {
        let left: String = row.chars().take(column).collect();
        let whole = format!("{header} {}", left.trim());
        if row.trim().is_empty() {
            break;
        } else if left.trim().is_empty() {
            used += 1;
        } else if let Some(known) = HEADERS.iter().find(|h| **h == whole) {
            header = known;
            used += 1;
        } else {
            break;
        }
    }
    (header, used)
}

struct Dialog<'a> {
    header: &'a str,
    body: Vec<&'a str>,
    width: usize,
}

impl<'a> Dialog<'a> {
    fn on(rows: &'a [String]) -> Option<Self> {
        let rows: Vec<&str> = rows.iter().map(|r| r.trim_end()).collect();
        let last = rows.iter().rposition(|r| !r.trim().is_empty())?;
        let footer = (last.saturating_sub(4)..=last)
            .rev()
            .find(|&i| rows[i].to_lowercase().contains("esc to cancel"))?;
        let top = rows[..footer].iter().rposition(|r| is_rule_line(r, '─'))?;
        let width = rows[top].trim().chars().count();
        let title = top
            + 1
            + rows[top + 1..footer]
                .iter()
                .position(|r| !r.trim().is_empty())?;
        let (header, rest) = header_of(&rows[title..footer]);
        Some(Self {
            header,
            body: rows[title + rest..footer].to_vec(),
            width,
        })
    }

    fn framed(&self) -> Option<Text<'a>> {
        let edge = |l: &&str| is_rule_line(l, '╌');
        let first = self.body.iter().position(&edge)?;
        let last = self.body.iter().rposition(edge)?;
        (first < last).then(|| Text::of(&self.body[first + 1..last], self.width))
    }

    fn named(&self) -> Text<'a> {
        let from = self
            .body
            .iter()
            .position(|l| !l.trim().is_empty())
            .unwrap_or(self.body.len());
        let rows: Vec<&str> = self.body[from..]
            .iter()
            .copied()
            .take_while(|l| !l.trim().is_empty() && !is_rule_line(l, '╌'))
            .collect();
        let gutter: Vec<&str> = rows
            .iter()
            .copied()
            .filter(|l| l.trim_start().starts_with(GUTTER))
            .collect();
        match (gutter.is_empty(), rows.first()) {
            (false, _) => Text::of(&gutter, self.width),
            (true, Some(first)) => Text::of(&[*first], self.width),
            (true, None) => Text::of(&[], self.width),
        }
    }

    fn asks_about(&self, name: &str) -> bool {
        let Some(at) = self
            .body
            .iter()
            .position(|l| l.trim_start().starts_with("Do you want to "))
        else {
            return false;
        };
        let asked: String = self.body[at..]
            .iter()
            .take_while(|l| !l.trim().is_empty() && !l.contains("1. Yes"))
            .flat_map(|l| l.chars())
            .filter(|c| !c.is_whitespace())
            .collect();
        let name: String = name.chars().filter(|c| !c.is_whitespace()).collect();
        ["createfile", "create", "makethiseditto", "overwrite"]
            .iter()
            .any(|verb| asked == format!("Doyouwantto{verb}{name}?"))
    }

    fn names_tool(&self, name: &str) -> bool {
        let mut shown = String::new();
        for row in self.body.iter().skip_while(|l| l.trim().is_empty()) {
            if row.trim().is_empty() || is_rule_line(row, '╌') {
                return false;
            }
            if !shown.is_empty() {
                shown.push(' ');
            }
            shown.push_str(row.trim());
            if shown.ends_with(MCP_TOOL) {
                break;
            }
        }
        let asked = name
            .strip_prefix("mcp__")
            .and_then(|rest| rest.split_once("__"));
        let title = shown
            .strip_suffix(MCP_TOOL)
            .and_then(|rest| rest.split_once(" — "));
        let (Some((server, tool)), Some((from, title))) = (asked, title) else {
            return false;
        };
        let words: Vec<String> = title.split_whitespace().map(str::to_lowercase).collect();
        from == server && words.join("_") == tool.to_lowercase().replace('-', "_")
    }

    fn url(&self) -> Option<Text<'a>> {
        let starts = |l: &str| {
            let l = l.trim_start().trim_start_matches(GUTTER).trim_start();
            let l = l.strip_prefix("url:").map_or(l, str::trim_start);
            l.starts_with("https://") || l.starts_with("http://")
        };
        let at = self.body.iter().position(|l| starts(l))?;
        let gutter = self.body[at].trim_start().starts_with(GUTTER);
        let mut rows = vec![self.body[at]];
        for row in &self.body[at + 1..] {
            let goes_on = if gutter {
                row.trim_start().starts_with(GUTTER)
            } else {
                rows.last().is_some_and(|l| full(l, self.width))
                    && !row.trim().is_empty()
                    && !is_rule_line(row, '╌')
                    && !row.trim_start().starts_with("prompt:")
            };
            if !goes_on {
                break;
            }
            rows.push(row);
        }
        let mut text = Text::of(&rows, self.width);
        if let Some(first) = text.rows.first_mut() {
            first.0 = first
                .0
                .strip_prefix("url:")
                .map_or(first.0, str::trim_start);
        }
        Some(text)
    }
}

fn columns_of(row: &str) -> usize {
    unicode_width::UnicodeWidthStr::width(row)
}

fn full(row: &str, width: usize) -> bool {
    columns_of(row) + 1 >= width
}

struct Text<'a> {
    rows: Vec<(&'a str, usize)>,
    width: usize,
}

impl<'a> Text<'a> {
    fn of(rows: &[&'a str], width: usize) -> Self {
        let filled = || rows.iter().filter(|r| !r.trim().is_empty());
        let gutter =
            filled().next().is_some() && filled().all(|r| r.trim_start().starts_with(GUTTER));
        let rows = rows
            .iter()
            .map(|row| {
                let inner = if gutter {
                    let inner = row.trim_start().strip_prefix(GUTTER).unwrap_or("");
                    inner.strip_prefix(' ').unwrap_or(inner)
                } else {
                    row.strip_prefix(' ').unwrap_or(row)
                };
                (inner, columns_of(row))
            })
            .collect();
        Self { rows, width }
    }

    fn joined(&self) -> String {
        let mut text = String::new();
        let mut before: Option<usize> = None;
        for (row, columns) in &self.rows {
            if let Some(used) = before {
                let lead = row.chars().take_while(|c| c.is_whitespace()).count();
                let word = row.split_whitespace().next().unwrap_or("");
                let gap = lead.max(1);
                let cut = columns_of(text.rsplit(char::is_whitespace).next().unwrap_or(""));
                let filled = used + 1 >= self.width && cut + columns_of(word) + 4 >= self.width;
                if row.is_empty() || used + gap + columns_of(word) < self.width {
                    text.push('\n');
                } else if lead == 0 && !filled {
                    text.push(' ');
                }
            }
            text.push_str(row);
            before = Some(*columns);
        }
        text.trim().to_owned()
    }

    fn says(&self, wanted: &str) -> bool {
        let mut left = wanted.trim();
        let mut before: Option<usize> = None;
        for (row, columns) in &self.rows {
            let row = row.trim_end();
            if row.is_empty() {
                continue;
            }
            let mut words = row.trim_start();
            if let Some(used) = before {
                let rest = left.trim_start();
                let gap = &left[..left.len() - rest.len()];
                let word = words.split_whitespace().next().unwrap_or("");
                let same_row =
                    used + gap.chars().count() + columns_of(word) + WRAP_SLACK < self.width;
                let shown_apart = match gap {
                    "" => words.len() == row.len() && used + 1 >= self.width,
                    gap => gap.contains('\n') || !same_row,
                };
                if !shown_apart {
                    return false;
                }
                left = rest;
            }
            loop {
                let end = words.find(char::is_whitespace).unwrap_or(words.len());
                let Some(rest) = left.strip_prefix(&words[..end]) else {
                    return false;
                };
                left = rest;
                words = words[end..].trim_start();
                if words.is_empty() {
                    break;
                }
                let rest = left.trim_start();
                let gap = &left[..left.len() - rest.len()];
                if gap.is_empty() || gap.contains('\n') {
                    return false;
                }
                left = rest;
            }
            before = Some(*columns);
        }
        before.is_some() && left.is_empty()
    }
}

fn read_path(framed: &Text<'_>) -> Option<String> {
    let text = framed.joined();
    let path = text.strip_prefix("Read(")?.strip_suffix(')')?;
    (!path.is_empty()).then(|| path.to_owned())
}

pub fn from_screen(rows: &[String], cwd: &Path) -> Option<Request> {
    let dialog = Dialog::on(rows)?;
    let (tool, target) = match dialog.header {
        "Bash command" => {
            let command = dialog.framed()?.joined();
            if command.is_empty() || command.starts_with(WITHHELD) {
                return None;
            }
            ("Bash", Target::Command { command })
        }
        header @ ("Create file" | "Edit file" | "Overwrite file") => {
            let path = dialog.named().joined();
            if path.is_empty() || path.starts_with('…') {
                return None;
            }
            let tool = if header == "Edit file" {
                "Edit"
            } else {
                "Write"
            };
            let path = absolute(&path, cwd);
            (tool, Target::Edit { path })
        }
        "Read file" => {
            let path = absolute(&read_path(&dialog.framed()?)?, cwd);
            ("Read", Target::Read { path })
        }
        header if header.starts_with("Fetch") => {
            let url = dialog.url()?.joined();
            let url = url.split_whitespace().next()?.to_owned();
            ("WebFetch", Target::Fetch { url })
        }
        _ => return None,
    };
    Some(Request::new(
        SessionKind::Claude,
        tool.into(),
        target,
        "screen",
    ))
}

const WITHHELD: &str = "(value cannot be shown in full";

pub fn cut_off(rows: &[String]) -> bool {
    let Some(footer) = rows
        .iter()
        .rposition(|r| r.to_lowercase().contains("esc to cancel"))
    else {
        return false;
    };
    let hidden = |row: &String| {
        row.trim()
            .strip_prefix("↑ ")
            .and_then(|r| r.split_once(" more line"))
            .is_some_and(|(n, _)| n.chars().all(|c| c.is_ascii_digit()))
    };
    rows[footer.saturating_sub(4)..footer].iter().any(hidden) || Dialog::on(rows).is_none()
}

pub fn shows(rows: &[String], request: &Request, cwd: &Path) -> bool {
    let Some(dialog) = Dialog::on(rows) else {
        return false;
    };
    match (&request.target, dialog.header) {
        (Target::Command { command }, "Bash command") => {
            dialog.framed().is_some_and(|t| t.says(command))
        }
        (Target::Edit { path }, "Create file" | "Edit file" | "Overwrite file") => {
            let shown = dialog.named().joined();
            match shown.strip_prefix('…') {
                Some(tail) => {
                    !tail.is_empty()
                        && path.to_string_lossy().ends_with(tail)
                        && path
                            .file_name()
                            .is_some_and(|name| dialog.asks_about(&name.to_string_lossy()))
                }
                None => !shown.is_empty() && absolute(&shown, cwd) == *path,
            }
        }
        (Target::Read { path }, "Read file") => dialog.framed().is_some_and(|text| {
            read_path(&text).is_some_and(|shown| absolute(&shown, cwd) == *path)
                || text.says(&format!("Read({})", path.display()))
        }),
        (Target::Fetch { url }, header) if header.starts_with("Fetch") => {
            dialog.url().is_some_and(|text| text.says(url))
        }
        (Target::Tool { name }, "Tool use") => dialog.names_tool(name),
        _ => false,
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

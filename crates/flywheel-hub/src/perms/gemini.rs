use super::rule::{self, Anchors, Risk, Rule, Target};
use super::{Decision, Env, claude, edit, shell};
use std::path::Path;

pub const USER_FILE: &str = "user";

const MAX_RULE_CHARS: usize = 1000;

const FORMS: &str = "command(words), write_file(/path), read_file(/path), read_url(host), \
                     mcp(server/tool) or mcp(server/*)";

fn plain_words(text: &str) -> bool {
    shell::split(text).is_ok_and(|parts| {
        let [part] = parts.as_slice() else {
            return false;
        };
        !part.substitution
            && !part.heredoc
            && !part.redirect
            && !part.words.is_empty()
            && part.words.iter().all(|w| w.raw == w.text)
    })
}

fn readings(action: &str, target: &str) -> Option<Vec<Rule>> {
    let made = |tool: &str, spec: Option<String>| Rule {
        tool: tool.to_owned(),
        spec,
    };
    let path = |target: &str| {
        let literal = !target.contains(['*', '?', '[']);
        let target = target.trim_end_matches('/');
        match target.strip_prefix("~/") {
            Some(rest) if literal => Some(format!("~/{rest}")),
            None if literal && target.starts_with('/') => Some(format!("/{target}")),
            _ => None,
        }
    };
    Some(match (action, target) {
        ("command", "*") => vec![made("Bash", None)],
        ("command", prefix) if !prefix.contains('*') && plain_words(prefix) => {
            vec![made("Bash", Some(format!("{prefix} *")))]
        }
        ("write_file", "*") => vec![made("Edit", None), made("Read", None)],
        ("write_file", target) => {
            let path = path(target)?;
            vec![made("Edit", Some(path.clone())), made("Read", Some(path))]
        }
        ("read_file", "*") => vec![made("Read", None)],
        ("read_file", target) => vec![made("Read", Some(path(target)?))],
        ("read_url", "*") => vec![made("WebFetch", None)],
        ("read_url", host) if !host.contains(['*', '/', ':', ' ']) => vec![
            made("WebFetch", Some(format!("domain:{host}"))),
            made("WebFetch", Some(format!("domain:*.{host}"))),
        ],
        ("mcp", "*") => vec![made("mcp__*", None)],
        ("mcp", target) => {
            let (server, tool) = target.split_once('/')?;
            let named = |name: &str| !name.is_empty() && !name.contains(['*', '/', ' ']);
            if !named(server) || !(tool == "*" || named(tool)) {
                return None;
            }
            vec![made(&format!("mcp__{server}__{tool}"), None)]
        }
        _ => return None,
    })
}

fn read(raw: &str) -> Option<Vec<Rule>> {
    let (action, rest) = raw.trim().split_once('(')?;
    readings(action, rest.strip_suffix(')')?)
}

pub fn parse(raw: &str) -> Result<String, String> {
    let raw = raw.trim();
    if raw.chars().count() > MAX_RULE_CHARS {
        return Err(format!("a rule is at most {MAX_RULE_CHARS} characters"));
    }
    if raw.chars().any(char::is_control) {
        return Err("a rule cannot hold control characters (a newline, a tab)".into());
    }
    read(raw).map(|_| raw.to_owned()).ok_or_else(|| {
        format!("{raw:?}: the hub cannot tell what this covers, so it does not write it: {FORMS}")
    })
}

pub fn covers(raw: &str, target: &Target, anchors: &Anchors) -> bool {
    read(raw).is_some_and(|rules| rules.iter().any(|r| rule::covers(r, target, anchors)))
}

pub fn allows(raw: &str, target: &Target, anchors: &Anchors) -> bool {
    covers(raw, target, anchors) && !rule::opens_file(target)
}

pub fn subsumes(broad: &str, narrow: &str, anchors: &Anchors) -> bool {
    if broad.trim() == narrow.trim() {
        return true;
    }
    let (Some(broad), Some(narrow)) = (read(broad), read(narrow)) else {
        return false;
    };
    narrow
        .iter()
        .all(|n| broad.iter().any(|b| rule::subsumes(b, n, anchors)))
}

pub fn risk(raw: &str, anchors: &Anchors, repo: &Path) -> Option<Risk> {
    let risks: Vec<Risk> = read(raw)?
        .into_iter()
        .map(|mut r| {
            if matches!(r.tool.as_str(), "Edit" | "Read") {
                r.spec = r.spec.map(|path| format!("{path}/**"));
            }
            rule::risk(&r, anchors, repo)
        })
        .collect();
    let worst = risks.iter().position(|r| r.dangerous).unwrap_or(0);
    risks.into_iter().nth(worst)
}

pub fn describe(raw: &str, anchors: &Anchors) -> Option<String> {
    let first = read(raw)?.into_iter().next()?;
    let text = rule::describe(&first, anchors);
    Some(match first.tool.as_str() {
        "Edit" | "Read" if first.spec.is_some() => format!("{text} (and all under it)"),
        "WebFetch" if first.spec.is_some() => format!("{text} and its subdomains"),
        _ => text,
    })
}

pub fn source(env: &Env, anchors: &Anchors) -> claude::Source {
    let mut source = claude::Source {
        scope: USER_FILE,
        label: "agy's settings.json".into(),
        file: Some(claude::File::User),
        ..claude::Source::default()
    };
    let value = claude::read_settings(&mut source, &env.gemini_home.join("settings.json"));
    source.default_mode = value
        .as_ref()
        .and_then(|v| v["agentMode"].as_str())
        .filter(|mode| !mode.is_empty())
        .map(str::to_owned);
    let marks = source
        .allow
        .iter()
        .filter_map(|allow| overriding(&source, allow, anchors))
        .collect();
    source.overridden = marks;
    source
}

pub fn overriding(
    source: &claude::Source,
    allow: &str,
    anchors: &Anchors,
) -> Option<claude::Override> {
    [("deny", &source.deny), ("ask", &source.ask)]
        .into_iter()
        .find_map(|(decision, list)| {
            let by = list.iter().find(|by| subsumes(by, allow, anchors))?;
            Some(claude::Override {
                rule: allow.to_owned(),
                by: by.clone(),
                decision,
                scope: source.scope,
            })
        })
}

pub fn decide(source: &claude::Source, target: &Target, anchors: &Anchors) -> Decision {
    let found = [
        ("deny", &source.deny),
        ("ask", &source.ask),
        ("allow", &source.allow),
    ]
    .into_iter()
    .find_map(|(outcome, list)| {
        let holds = if outcome == "allow" { allows } else { covers };
        let rule = list.iter().find(|r| holds(r, target, anchors))?;
        Some((outcome, rule.clone()))
    });
    let Some((outcome, rule)) = found else {
        return Decision {
            outcome: "none",
            rule: None,
            path: None,
            text: "no rule matches: agy's mode decides (it asks)".into(),
        };
    };
    let place = source.path.as_deref().unwrap_or(Path::new("")).display();
    Decision {
        text: match outcome {
            "deny" => format!("denied by {rule} in {place}: no allow rule can override it"),
            "ask" => {
                format!("the ask rule {rule} in {place} prompts even when an allow rule matches")
            }
            _ => format!("already allowed by {rule} in {place}: sessions started since have it"),
        },
        outcome,
        rule: Some(rule),
        path: source.path.clone(),
    }
}

pub fn plan(env: &Env, rules: &[String]) -> Result<(Option<String>, String, Vec<String>), String> {
    let path = env.gemini_home.join("settings.json");
    let old = claude::read_for_edit(&path)?;
    let (new, added) = edit::add_allow_rules(old.as_deref().unwrap_or(""), rules)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    Ok((old, new, added))
}

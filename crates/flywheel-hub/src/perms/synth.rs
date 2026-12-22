pub mod claude;
pub mod codex;
pub mod gemini;

use super::rule::{self, Anchors, Risk, Rule, Target};
use super::shell::{self, Part, Word};
use crate::agent::SessionKind;
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Request {
    pub agent: SessionKind,
    pub tool: String,
    pub target: Target,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub also: Vec<PathBuf>,
    pub source: &'static str,
    pub key: String,
}

impl Request {
    pub fn restore(agent: &str, tool: String, target: Target, source: &str) -> Option<Self> {
        let agent = SessionKind::parse(agent).filter(|kind| kind.is_agent())?;
        let source = ["hook", "screen"].into_iter().find(|s| *s == source)?;
        Some(Self::new(agent, tool, target, source))
    }

    fn new(agent: SessionKind, tool: String, target: Target, source: &'static str) -> Self {
        let digest = Sha256::new()
            .chain_update(agent.as_str().as_bytes())
            .chain_update([0])
            .chain_update(tool.as_bytes())
            .chain_update([0])
            .chain_update(
                serde_json::to_string(&target)
                    .unwrap_or_default()
                    .as_bytes(),
            )
            .finalize();
        let key = digest[..8].iter().map(|b| format!("{b:02x}")).collect();
        Self {
            agent,
            tool,
            target,
            also: Vec::new(),
            source,
            key,
        }
    }

    pub(in crate::perms) fn with_also(mut self, also: Vec<PathBuf>) -> Self {
        if !also.is_empty() {
            let digest = also
                .iter()
                .fold(Sha256::new().chain_update(&self.key), |digest, path| {
                    digest
                        .chain_update([0])
                        .chain_update(path.as_os_str().as_encoded_bytes())
                })
                .finalize();
            self.key = digest[..8].iter().map(|b| format!("{b:02x}")).collect();
            self.also = also;
        }
        self
    }

    pub fn edited(&self, path: &Path) -> String {
        let mut text = path.display().to_string();
        for more in &self.also {
            text.push_str(&format!(", {}", more.display()));
        }
        text
    }

    pub fn hook_tool(&self) -> &str {
        match (self.agent, self.tool.as_str()) {
            (SessionKind::Codex, "exec") => "Bash",
            (SessionKind::Codex, "patch") => "apply_patch",
            (_, tool) => tool,
        }
    }

    pub fn summary(&self) -> String {
        let what = match &self.target {
            Target::Command { command } => command.lines().next().unwrap_or("").to_owned(),
            Target::Edit { path } | Target::Read { path } => self.edited(path),
            Target::Fetch { url } => url.clone(),
            Target::Tool { name } => name.clone(),
        };
        format!("{}: {what}", self.tool)
    }
}

pub fn from_hook(kind: SessionKind, payload: &serde_json::Value, cwd: &Path) -> Option<Request> {
    match kind {
        SessionKind::Claude => claude::from_hook(payload, cwd),
        SessionKind::Codex => codex::from_hook(payload, cwd),
        SessionKind::Gemini => gemini::from_hook(payload, cwd),
        SessionKind::Shell => None,
    }
}

pub fn from_screen(kind: SessionKind, rows: &[String], cwd: &Path) -> Option<Request> {
    match kind {
        SessionKind::Claude => claude::from_screen(rows, cwd),
        SessionKind::Codex => codex::from_screen(rows, cwd),
        SessionKind::Gemini => gemini::from_screen(rows, cwd),
        SessionKind::Shell => None,
    }
}

fn absolute(path: &str, cwd: &Path) -> PathBuf {
    let path = Path::new(path.trim());
    rule::normalize(&if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd.join(path)
    })
}

struct Program {
    names: &'static [&'static str],
    depth: usize,
    scoping: &'static [(&'static str, bool)],
}

const PROGRAMS: &[Program] = &[
    Program {
        names: &["cargo"],
        depth: 1,
        scoping: &[
            ("-p", true),
            ("--package", true),
            ("--bin", true),
            ("--test", true),
            ("--example", true),
            ("--features", true),
            ("-F", true),
            ("--workspace", false),
            ("--all", false),
            ("--lib", false),
            ("--bins", false),
            ("--tests", false),
            ("--all-targets", false),
            ("--all-features", false),
            ("--release", false),
            ("--locked", false),
            ("--offline", false),
        ],
    },
    Program {
        names: &["git"],
        depth: 1,
        scoping: &[],
    },
    Program {
        names: &["go"],
        depth: 1,
        scoping: &[],
    },
    Program {
        names: &["npm", "pnpm", "yarn", "bun", "uv", "poetry", "pdm", "deno"],
        depth: 1,
        scoping: &[
            ("-w", true),
            ("--workspace", true),
            ("--filter", true),
            ("-F", true),
            ("-r", false),
        ],
    },
    Program {
        names: &["gh"],
        depth: 2,
        scoping: &[],
    },
    Program {
        names: &[
            "docker",
            "podman",
            "kubectl",
            "helm",
            "terraform",
            "make",
            "just",
            "brew",
            "pip",
            "pip3",
            "dotnet",
            "mvn",
            "gradle",
            "./gradlew",
            "rustup",
            "mix",
            "bundle",
            "rake",
            "swift",
            "flutter",
            "dart",
            "zig",
        ],
        depth: 1,
        scoping: &[],
    },
];

const RUNNERS: &[&str] = &["run", "compose", "exec", "x"];

fn subcommand_word(word: &Word) -> bool {
    let t = &word.text;
    !word.quoted
        && t.len() <= 40
        && t.starts_with(|c: char| c.is_ascii_lowercase())
        && t.chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
}

fn script_word(word: &Word) -> bool {
    let t = &word.text;
    !word.quoted
        && !t.is_empty()
        && t.len() <= 60
        && !t.starts_with('-')
        && t.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | ':' | '.' | '@' | '/'))
        && !t.contains("..")
}

fn scoped_len(words: &[Word]) -> (usize, bool) {
    let Some(first) = words.first() else {
        return (0, false);
    };
    let name = first.text.rsplit('/').next().unwrap_or(&first.text);
    let mut i = 1;
    if matches!(name, "python" | "python3")
        && words.get(1).is_some_and(|w| w.text == "-m")
        && words.get(2).is_some_and(script_word)
    {
        return (3, true);
    }
    let Some(program) = PROGRAMS
        .iter()
        .find(|p| p.names.contains(&name) || p.names.contains(&first.text.as_str()))
    else {
        return (1, false);
    };
    loop {
        match words.get(i) {
            Some(w) if name == "git" && w.text == "-C" && words.get(i + 1).is_some() => i += 2,
            Some(w) if name == "cargo" && w.text.starts_with('+') && !w.quoted => i += 1,
            _ => break,
        }
    }
    let mut depth = program.depth;
    let mut subcommands = 0;
    while depth > 0 {
        let Some(w) = words.get(i) else { break };
        if !subcommand_word(w) {
            break;
        }
        i += 1;
        subcommands += 1;
        depth -= 1;
        if RUNNERS.contains(&w.text.as_str())
            && let Some(next) = words.get(i)
            && script_word(next)
        {
            i += 1;
            break;
        }
    }
    if subcommands == 0 {
        return (1, false);
    }
    while let Some(w) = words.get(i) {
        let (flag, inline) = match w.text.split_once('=') {
            Some((flag, _)) if flag.starts_with("--") => (flag, true),
            _ => (w.text.as_str(), false),
        };
        let Some((_, takes_value)) = program.scoping.iter().find(|(f, _)| *f == flag) else {
            break;
        };
        if *takes_value && !inline {
            match words.get(i + 1) {
                Some(v) if script_word(v) => i += 2,
                _ => break,
            }
        } else {
            i += 1;
        }
    }
    (i, true)
}

fn needs_no_rule(part: &Part, words: &[Word]) -> bool {
    if part.redirect {
        return false;
    }
    let texts: Vec<&str> = words.iter().map(|w| w.text.as_str()).collect();
    matches!(
        texts.as_slice(),
        ["cd", ..]
            | ["pwd"]
            | ["true"]
            | ["false"]
            | ["echo", ..]
            | ["ls", ..]
            | ["wc", ..]
            | ["which", ..]
            | ["git", "status", ..]
            | ["git", "log", ..]
            | ["git", "diff", ..]
    )
}

pub const MAX_PART_RULES: usize = 5;

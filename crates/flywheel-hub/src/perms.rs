pub mod claude;
pub mod codex;
pub mod edit;
pub mod gemini;
pub mod journal;
mod read_danger;
mod read_git;
pub mod read_only;
mod read_options;
pub mod rule;
pub mod shell;
pub mod synth;

mod hub_side;
#[cfg(test)]
mod read_attack;
#[cfg(test)]
mod tests;

pub(crate) use hub_side::same_request;
pub use hub_side::{AllowBody, Where};

use crate::agent::SessionKind;
use crate::util::Canonical;
use rule::{Anchors, Rule, Target};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use synth::Request;

#[derive(Debug, Clone)]
pub struct Env {
    pub home: PathBuf,
    pub claude_dir: PathBuf,
    pub codex_home: PathBuf,
    pub gemini_home: PathBuf,
    pub managed_dir: PathBuf,
    pub state_dir: Option<PathBuf>,
    pub no_claude_user: bool,
    pub no_codex_user: bool,
    pub no_gemini_user: bool,
}

pub fn managed_dir() -> PathBuf {
    if cfg!(target_os = "macos") {
        PathBuf::from("/Library/Application Support/ClaudeCode")
    } else {
        PathBuf::from("/etc/claude-code")
    }
}

impl Env {
    pub fn new(
        home: Option<PathBuf>,
        claude_dir: Option<PathBuf>,
        codex_home: Option<PathBuf>,
        gemini_home: Option<PathBuf>,
    ) -> Self {
        let (no_claude_user, no_codex_user) = (claude_dir.is_none(), codex_home.is_none());
        let no_gemini_user = gemini_home.is_none();
        let home = home.unwrap_or_else(|| PathBuf::from("/nonexistent"));
        Self {
            claude_dir: claude_dir.unwrap_or_else(|| home.join(".claude")),
            codex_home: codex_home.unwrap_or_else(|| home.join(".codex")),
            gemini_home: gemini_home.unwrap_or_else(|| home.join(".gemini/antigravity-cli")),
            managed_dir: managed_dir(),
            state_dir: None,
            no_claude_user,
            no_codex_user,
            no_gemini_user,
            home,
        }
    }

    pub fn user_layer(&self, kind: SessionKind) -> Result<(), String> {
        let (missing, var) = match kind {
            SessionKind::Claude => (self.no_claude_user, "CLAUDE_CONFIG_DIR"),
            SessionKind::Codex => (self.no_codex_user, "CODEX_HOME"),
            SessionKind::Gemini => {
                return match self.no_gemini_user {
                    true => Err(
                        "the hub runs with no HOME set: there is no agy settings file to write"
                            .into(),
                    ),
                    false => Ok(()),
                };
            }
            SessionKind::Shell => return Ok(()),
        };
        if missing {
            return Err(format!(
                "the hub runs with neither HOME nor {var} set: there is no user settings file to write"
            ));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Folder {
    pub dir: PathBuf,
    pub top: Option<PathBuf>,
    pub main: Option<PathBuf>,
}

impl Folder {
    pub fn resolve(dir: &Path) -> Result<Self, String> {
        let dir = dir
            .canonical()
            .map_err(|e| format!("{}: {e}", dir.display()))?;
        if !dir.is_dir() {
            return Err(format!("{} is not a directory", dir.display()));
        }
        let top = crate::review::runner::run(&crate::review::runner::Spec {
            program: "git",
            dir: &dir,
            args: vec!["rev-parse".into(), "--show-toplevel".into()],
            stdin: None,
            timeout: std::time::Duration::from_secs(10),
            limit: 64 * 1024,
        })
        .ok()
        .filter(|o| o.success())
        .map(|o| PathBuf::from(o.stdout_text().trim()))
        .filter(|p| p.is_absolute())
        .map(|p| p.canonical().unwrap_or(p));
        let main = top
            .as_ref()
            .and_then(|_| crate::git::main_worktree(&dir).ok())
            .filter(|(_, bare)| !bare)
            .map(|(m, _)| m);
        Ok(Self { dir, top, main })
    }

    pub fn local_root(&self, env: &Env) -> PathBuf {
        match &self.main {
            Some(main) if *main != env.home => main.clone(),
            _ => self.dir.clone(),
        }
    }

    pub fn repo(&self) -> &Path {
        self.top.as_deref().unwrap_or(&self.dir)
    }

    pub fn key(&self) -> String {
        self.main
            .as_deref()
            .unwrap_or(&self.dir)
            .to_string_lossy()
            .into_owned()
    }

    pub fn anchors(&self, env: &Env, file: claude::File) -> Anchors {
        Anchors {
            cwd: self.dir.clone(),
            slash: match file {
                claude::File::User => env.claude_dir.clone(),
                _ => self.dir.clone(),
            },
            home: env.home.clone(),
            secrets: [
                Some((
                    &env.claude_dir,
                    "Claude Code's config: its credentials and settings",
                )),
                Some((
                    &env.codex_home,
                    "Codex's config: its credentials and settings",
                )),
                env.state_dir
                    .as_ref()
                    .map(|d| (d, "the hub's state dir: its login token")),
            ]
            .into_iter()
            .flatten()
            .map(|(d, what)| (d.clone(), what))
            .collect(),
        }
    }
}

pub const PENDING_EXPORT_VERSION: u32 = 1;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingExport {
    pub version: u32,
    pub requests: Vec<PendingRequestExport>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingRequestExport {
    pub session: String,
    pub agent: String,
    pub tool: String,
    pub target: rule::Target,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub also: Vec<PathBuf>,
    pub source: String,
    pub journaled: bool,
}

#[derive(Debug)]
pub struct Runtime {
    env: Env,
    pending: Mutex<HashMap<String, Request>>,
    journaled: Mutex<HashMap<String, String>>,
    journal: journal::Journal,
    writes: Mutex<()>,
}

impl Runtime {
    pub fn new(state_dir: &Path, mut env: Env) -> Self {
        env.state_dir = Some(state_dir.to_path_buf());
        Self {
            env,
            pending: Mutex::default(),
            journaled: Mutex::default(),
            journal: journal::Journal::new(state_dir),
            writes: Mutex::default(),
        }
    }

    pub fn write_lock(&self) -> std::sync::MutexGuard<'_, ()> {
        self.writes.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn env(&self) -> &Env {
        &self.env
    }

    pub fn journal(&self) -> &journal::Journal {
        &self.journal
    }

    fn pending(&self) -> std::sync::MutexGuard<'_, HashMap<String, Request>> {
        self.pending.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn set_pending(&self, session: &str, request: Request) {
        self.pending().insert(session.to_owned(), request);
    }

    pub fn clear_pending(&self, session: &str) {
        self.pending().remove(session);
    }

    pub fn pending_for(&self, session: &str) -> Option<Request> {
        self.pending().get(session).cloned()
    }

    pub fn handoff_export(&self) -> PendingExport {
        let journaled = self
            .journaled
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let mut requests: Vec<PendingRequestExport> = self
            .pending()
            .iter()
            .map(|(session, r)| PendingRequestExport {
                session: session.clone(),
                agent: r.agent.as_str().to_owned(),
                tool: r.tool.clone(),
                target: r.target.clone(),
                also: r.also.clone(),
                source: r.source.to_owned(),
                journaled: journaled.get(session) == Some(&r.key),
            })
            .collect();
        requests.sort_by(|a, b| a.session.cmp(&b.session));
        PendingExport {
            version: PENDING_EXPORT_VERSION,
            requests,
        }
    }

    pub fn handoff_import(&self, export: PendingExport) -> Result<usize, String> {
        if export.version != PENDING_EXPORT_VERSION {
            if export.version == 0 && export.requests.is_empty() {
                return Ok(0);
            }
            return Err(format!(
                "pending permission requests in format v{} (this hub reads v{PENDING_EXPORT_VERSION}) were dropped",
                export.version
            ));
        }
        let mut taken = 0;
        let mut pending = self.pending();
        let mut journaled = self
            .journaled
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        for r in export.requests {
            let Some(request) = Request::restore(&r.agent, r.tool, r.target, &r.source) else {
                continue;
            };
            let request = request.with_also(r.also);
            if r.journaled {
                journaled.insert(r.session.clone(), request.key.clone());
            }
            pending.insert(r.session, request);
            taken += 1;
        }
        Ok(taken)
    }

    fn journal_request(&self, session: &str, folder: &Folder, request: &Request) {
        {
            let mut journaled = self
                .journaled
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if journaled.get(session) == Some(&request.key) {
                return;
            }
            journaled.insert(session.to_owned(), request.key.clone());
        }
        let rules: Vec<serde_json::Value> = match request.agent {
            SessionKind::Codex => synth::codex::propose(
                request,
                &folder.anchors(&self.env, claude::File::Local),
                folder.repo(),
            )
            .rules
            .into_iter()
            .map(|c| serde_json::json!(c.pattern))
            .collect(),
            SessionKind::Claude => synth::claude::propose(
                request,
                &folder.anchors(&self.env, claude::File::Local),
                folder.repo(),
                synth::claude::Anchor::Project,
            )
            .rules
            .into_iter()
            .map(serde_json::Value::String)
            .collect(),
            SessionKind::Gemini => synth::gemini::propose(
                request,
                &folder.anchors(&self.env, claude::File::Local),
                folder.repo(),
            )
            .rules
            .into_iter()
            .map(|c| serde_json::Value::String(c.text))
            .collect(),
            SessionKind::Shell => Vec::new(),
        };
        self.journal.append(&journal::Entry {
            at: chrono::Utc::now().timestamp(),
            folder: folder.key(),
            agent: request.agent.as_str().to_owned(),
            tool: request.tool.clone(),
            rules,
            session: session.to_owned(),
        });
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Decision {
    pub outcome: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rule: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<PathBuf>,
    pub text: String,
}

pub fn decide(
    sources: &[claude::Source],
    target: &Target,
    folder: &Folder,
    env: &Env,
    managed_only: bool,
) -> Decision {
    for (outcome, pick) in [
        (
            "deny",
            (|s: &claude::Source| &s.deny) as fn(&claude::Source) -> &Vec<String>,
        ),
        ("ask", |s: &claude::Source| &s.ask),
        ("allow", |s: &claude::Source| &s.allow),
    ] {
        for source in sources {
            if managed_only && source.scope != "managed" {
                continue;
            }
            let anchors = folder.anchors(
                env,
                if source.scope == "user" {
                    claude::File::User
                } else {
                    claude::File::Local
                },
            );
            for raw in pick(source) {
                let Some(rule) = Rule::parse_any(raw) else {
                    continue;
                };
                let holds = if outcome == "allow" {
                    rule::allows
                } else {
                    rule::covers
                };
                if holds(&rule, target, &anchors) {
                    let place = source
                        .path
                        .as_ref()
                        .map(|p| p.display().to_string())
                        .unwrap_or_else(|| source.scope.to_owned());
                    let text = match outcome {
                        "deny" => {
                            format!("denied by {raw} in {place}: no allow rule can override it")
                        }
                        "ask" => format!(
                            "the ask rule {raw} in {place} prompts even when an allow rule matches"
                        ),
                        _ => format!(
                            "already allowed by {raw} in {place} (Claude Code may hold it until the folder is trusted)"
                        ),
                    };
                    return Decision {
                        outcome,
                        rule: Some(raw.clone()),
                        path: source.path.clone(),
                        text,
                    };
                }
            }
        }
    }
    Decision {
        outcome: "none",
        rule: None,
        path: None,
        text: if rule::opens_file(target) {
            "no command rule covers the file this redirects to: Claude Code checks it apart".into()
        } else {
            "no rule matches: the permission mode decides (Claude Code asks)".into()
        },
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct SessionInfo {
    pub id: String,
    pub name: String,
    pub kind: SessionKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<crate::status::AgentStatus>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Pending {
    pub request: Request,
    pub summary: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub claude: Option<synth::claude::Proposal>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub codex: Option<synth::codex::Proposal>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gemini: Option<synth::gemini::Proposal>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub decision: Option<Decision>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ClaudeView {
    pub sources: Vec<claude::Source>,
    pub managed_only: bool,
    pub targets: Vec<claude::Target>,
}

#[derive(Debug, Clone, Serialize)]
pub struct View {
    pub folder: PathBuf,
    pub repo: PathBuf,
    pub local_root: PathBuf,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session: Option<SessionInfo>,
    pub claude: ClaudeView,
    pub codex: codex::View,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gemini: Option<claude::Source>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pending: Option<Pending>,
}

pub fn pending_view(
    request: Request,
    folder: &Folder,
    env: &Env,
    sources: &[claude::Source],
    managed_only: bool,
) -> Pending {
    let anchors = folder.anchors(env, claude::File::Local);
    let summary = request.summary();
    match request.agent {
        SessionKind::Gemini => Pending {
            gemini: Some(synth::gemini::propose(&request, &anchors, folder.repo())),
            decision: Some(gemini::decide(
                &gemini::source(env, &anchors),
                &request.target,
                &anchors,
            )),
            codex: None,
            claude: None,
            summary,
            request,
        },
        SessionKind::Shell => Pending {
            codex: None,
            claude: None,
            gemini: None,
            decision: None,
            summary,
            request,
        },
        SessionKind::Codex => Pending {
            codex: Some(synth::codex::propose(&request, &anchors, folder.repo())),
            claude: None,
            gemini: None,
            decision: None,
            summary,
            request,
        },
        SessionKind::Claude => {
            let proposal = synth::claude::propose(
                &request,
                &anchors,
                folder.repo(),
                synth::claude::Anchor::Project,
            );
            let decision = decide(sources, &request.target, folder, env, managed_only);
            Pending {
                claude: Some(proposal),
                codex: None,
                gemini: None,
                decision: Some(decision),
                summary,
                request,
            }
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct RuleView {
    pub rule: String,
    pub risk: rule::Risk,
    pub sentence: String,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct Preview {
    pub agent: SessionKind,
    pub file: String,
    pub path: PathBuf,
    pub exists: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tracked: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ignored: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
    pub rules: Vec<RuleView>,
    pub added: Vec<String>,
    pub diff: String,
    pub sentence: String,
    pub base: String,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub can_gitignore: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gitignored: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub type_to_confirm: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
    pub written: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub answered: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub answer_note: Option<String>,
}

pub fn sentence(parts: &[String], reach: &str) -> String {
    let list = match parts {
        [] => return String::new(),
        [one] => one.clone(),
        [init @ .., last] => format!("{}, and {last}", init.join(", ")),
    };
    format!("This lets the agent {list} without asking, {reach}.")
}

use super::{
    Decision, Folder, Preview, RuleView, SessionInfo, View, claude, codex, edit, gemini,
    pending_view, rule, sentence, synth,
};
use crate::agent::SessionKind;
use crate::hub::{Hub, HubError};
use crate::pty::WriteOutcome;
use crate::state::{SessionRecord, StateError};
use crate::status::{AgentStatus, Signal};
use crate::util::Canonical;
use crate::vt::TextSource;
use serde::Deserialize;
use serde_json::{Value, json};
use std::path::Path;

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Where {
    #[serde(default)]
    pub folder: Option<String>,
    #[serde(default)]
    pub session: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AllowBody {
    #[serde(default)]
    pub folder: Option<String>,
    #[serde(default)]
    pub session: Option<String>,
    #[serde(default)]
    pub agent: Option<String>,
    #[serde(default)]
    pub rules: Vec<String>,
    #[serde(default)]
    pub patterns: Vec<Vec<String>>,
    #[serde(default)]
    pub setting: Option<String>,
    #[serde(default)]
    pub value: Option<String>,
    #[serde(default)]
    pub file: Option<String>,
    #[serde(default)]
    pub base: Option<String>,
    #[serde(default)]
    pub confirm: bool,
    #[serde(default)]
    pub typed: Option<String>,
    #[serde(default)]
    pub gitignore: bool,
    #[serde(default)]
    pub answer: bool,
    #[serde(default)]
    pub request_key: Option<String>,
}

const MAX_RULES: usize = 8;
pub const MAX_SUGGEST_DAYS: i64 = super::journal::KEEP_DAYS;

fn invalid(message: impl Into<String>) -> HubError {
    StateError::Invalid(message.into()).into()
}

fn conflict(message: impl Into<String>) -> HubError {
    StateError::Conflict(message.into()).into()
}

struct Plan {
    preview: Preview,
    new_text: String,
    tools: Vec<String>,
}

impl Hub {
    fn perms_resolve(&self, at: &Where) -> Result<(Folder, Option<SessionRecord>), HubError> {
        match (
            at.folder.as_deref().map(str::trim),
            at.session.as_deref().map(str::trim),
        ) {
            (Some(_), Some(_)) => Err(invalid("name a folder or a session, not both")),
            (None, None) | (Some(""), None) | (None, Some("")) => {
                Err(invalid("name a folder or a session"))
            }
            (None, Some(id)) => {
                let record = self.store().session(id)?.clone();
                let folder = Folder::resolve(&record.cwd).map_err(invalid)?;
                Ok((folder, Some(record)))
            }
            (Some(raw), None) => {
                let path = Path::new(raw);
                if !path.is_absolute() {
                    return Err(invalid(format!("{raw}: give an absolute path")));
                }
                let folder = Folder::resolve(path).map_err(invalid)?;
                let known = self
                    .workspaces()
                    .iter()
                    .flat_map(|w| w.folders.iter().map(|f| f.path.clone()))
                    .chain(self.sessions(None).into_iter().map(|s| s.record.cwd))
                    .any(|root| {
                        let root = root.canonical().unwrap_or(root);
                        folder.dir.starts_with(&root)
                    });
                if !known {
                    return Err(invalid(format!(
                        "{} is not in any workspace folder or session directory: make a workspace for it (`fw hub new <new-name> --folder {} --create`) or add it to an existing one in the web UI",
                        folder.dir.display(),
                        folder.dir.display()
                    )));
                }
                Ok((folder, None))
            }
        }
    }

    pub fn perms_request(&self, record: &SessionRecord, folder: &Folder) -> Option<synth::Request> {
        if !record.kind.is_agent() {
            return None;
        }
        let status = self.agent_status(&record.id)?;
        if status.status != AgentStatus::Blocked {
            return None;
        }
        if record.kind.traits().hooks_ask_permission
            && let Some(request) = self.perms().pending_for(&record.id)
        {
            return Some(request);
        }
        let rows = self
            .live_session(&record.id)?
            .screen_text(TextSource::Visible)
            .lines;
        synth::from_screen(record.kind, &rows, &folder.dir)
    }

    pub(crate) fn perms_note_report(
        &self,
        session: &str,
        event: &str,
        signal: Option<Signal>,
        payload: &Value,
    ) {
        if event == "PermissionRequest" {
            let Ok(record) = self.store().session(session).cloned() else {
                return;
            };
            let cwd = record.cwd.canonical().unwrap_or(record.cwd);
            match synth::from_hook(record.kind, payload, &cwd) {
                Some(request) => {
                    self.perms().set_pending(session, request.clone());
                    let runtime = std::sync::Arc::clone(self.perms());
                    let session = session.to_owned();
                    let spawned = std::thread::Builder::new()
                        .name("fw-hub-perms-journal".into())
                        .spawn(move || {
                            if let Ok(folder) = Folder::resolve(&cwd) {
                                runtime.journal_request(&session, &folder, &request);
                            }
                        });
                    if let Err(e) = spawned {
                        eprintln!("fw hub: cannot journal a permission request: {e}");
                    }
                }
                None => self.perms().clear_pending(session),
            }
            return;
        }
        if matches!(
            signal,
            Some(Signal::Working | Signal::Done | Signal::Ready | Signal::Ended)
        ) {
            if signal != Some(Signal::Ended)
                && let Some(request) = self.perms().pending_for(session)
            {
                self.note_permission_moved_on(session, &request);
            }
            self.perms().clear_pending(session);
        }
    }

    pub(crate) fn perms_note_blocked(&self, id: &str) {
        let Ok(record) = self.store().session(id).cloned() else {
            return;
        };
        if !record.kind.is_agent()
            || (record.kind.traits().hooks_ask_permission && self.perms().pending_for(id).is_some())
        {
            return;
        }
        let Ok(folder) = Folder::resolve(&record.cwd) else {
            return;
        };
        if let Some(request) = self.perms_request(&record, &folder) {
            self.perms().journal_request(id, &folder, &request);
        }
    }

    pub fn perms_view(&self, at: &Where) -> Result<View, HubError> {
        let (folder, record) = self.perms_resolve(at)?;
        let env = self.perms().env().clone();
        let launch = record
            .as_ref()
            .and_then(|r| r.launch.clone())
            .unwrap_or_default();
        let (is_claude_session, codex_launch) = match record.as_ref().map(|r| r.kind) {
            Some(SessionKind::Claude) => (true, None),
            Some(SessionKind::Codex) => (
                false,
                Some((launch.approval.as_deref(), launch.sandbox.as_deref())),
            ),
            Some(SessionKind::Gemini | SessionKind::Shell) | None => (false, None),
        };
        let (mut sources, managed_only) = claude::sources(
            &folder,
            &env,
            is_claude_session,
            launch.permission_mode.as_deref(),
        );
        claude::mark_overridden(&mut sources, &folder.anchors(&env, claude::File::Local));
        let codex = codex::view(&folder, &env, codex_launch);
        let pending = record
            .as_ref()
            .and_then(|r| self.perms_request(r, &folder))
            .map(|request| pending_view(request, &folder, &env, &sources, managed_only));
        let gemini = gemini::source(&env, &folder.anchors(&env, claude::File::Local));
        let is_gemini = record
            .as_ref()
            .is_some_and(|r| r.kind == SessionKind::Gemini);
        let targets = [
            claude::File::Local,
            claude::File::Project,
            claude::File::User,
        ]
        .into_iter()
        .map(|f| claude::target(f, &folder, &env))
        .collect();
        Ok(View {
            local_root: folder.local_root(&env),
            repo: folder.repo().to_path_buf(),
            session: record.as_ref().map(|r| SessionInfo {
                id: r.id.clone(),
                name: r.name.clone(),
                kind: r.kind,
                status: self.agent_status(&r.id).map(|s| s.status),
            }),
            folder: folder.dir.clone(),
            claude: super::ClaudeView {
                sources,
                managed_only,
                targets,
            },
            codex,
            gemini: (is_gemini || gemini.exists).then_some(gemini),
            pending,
        })
    }

    fn perms_agent(
        body: &AllowBody,
        record: Option<&SessionRecord>,
    ) -> Result<SessionKind, HubError> {
        match body.agent.as_deref().map(str::trim) {
            Some(name) => SessionKind::parse(name)
                .filter(|kind| kind.is_agent())
                .ok_or_else(|| {
                    invalid(format!(
                        "unknown agent {name:?}: {}",
                        crate::agent::agents_or()
                    ))
                }),
            None if !body.patterns.is_empty() || body.setting.is_some() => Ok(SessionKind::Codex),
            None => Ok(record
                .map(|r| r.kind)
                .filter(|kind| kind.is_agent())
                .unwrap_or(SessionKind::DEFAULT_AGENT)),
        }
    }

    fn perms_plan(
        &self,
        body: &AllowBody,
    ) -> Result<(Plan, Folder, Option<SessionRecord>), HubError> {
        let at = Where {
            folder: body.folder.clone(),
            session: body.session.clone(),
        };
        let (folder, record) = self.perms_resolve(&at)?;
        let env = self.perms().env().clone();
        let agent = Self::perms_agent(body, record.as_ref())?;
        let given = [
            !body.rules.is_empty(),
            !body.patterns.is_empty(),
            body.setting.is_some(),
        ]
        .iter()
        .filter(|x| **x)
        .count();
        if given != 1 {
            return Err(invalid(
                "give exactly one of rules (Claude, Gemini), patterns (Codex rules), or setting + value (Codex)",
            ));
        }
        let plan = match agent {
            SessionKind::Claude if !body.rules.is_empty() => {
                self.plan_claude(body, &folder, &env, record.as_ref())?
            }
            SessionKind::Codex if !body.rules.is_empty() => {
                return Err(invalid(
                    "rules are Claude Code's and Gemini's; Codex takes patterns or a setting",
                ));
            }
            SessionKind::Claude | SessionKind::Codex if !body.patterns.is_empty() => {
                self.plan_codex_rules(body, &folder, &env)?
            }
            SessionKind::Claude | SessionKind::Codex => {
                Self::plan_codex_setting(body, &folder, &env)?
            }
            SessionKind::Gemini if !body.rules.is_empty() => {
                self.plan_gemini(body, &folder, &env, record.as_ref())?
            }
            SessionKind::Gemini => {
                return Err(invalid("Gemini takes rules, e.g. command(cargo test)"));
            }
            SessionKind::Shell => return Err(invalid("a shell has no permission rules")),
        };
        Ok((plan, folder, record))
    }

    fn plan_claude(
        &self,
        body: &AllowBody,
        folder: &Folder,
        env: &super::Env,
        record: Option<&SessionRecord>,
    ) -> Result<Plan, HubError> {
        if body.rules.len() > MAX_RULES {
            return Err(invalid(format!("at most {MAX_RULES} rules at once")));
        }
        let file = claude::File::parse(body.file.as_deref().unwrap_or("local")).map_err(invalid)?;
        if file == claude::File::User {
            env.user_layer(SessionKind::Claude).map_err(invalid)?;
        }
        let anchors = folder.anchors(env, file);
        let mut rules = Vec::new();
        let mut views = Vec::new();
        let mut tools = Vec::new();
        for raw in &body.rules {
            let parsed = rule::Rule::parse(raw).map_err(invalid)?;
            claude::accepts(&parsed).map_err(invalid)?;
            let text = parsed.to_string();
            views.push(RuleView {
                risk: rule::risk(&parsed, &anchors, folder.repo()),
                sentence: rule::describe(&parsed, &anchors),
                rule: text.clone(),
            });
            if !tools.contains(&parsed.tool) {
                tools.push(parsed.tool.clone());
            }
            rules.push(text);
        }
        let dangerous: Vec<&RuleView> = views.iter().filter(|v| v.risk.dangerous).collect();
        if dangerous.len() > 1 {
            return Err(invalid(
                "write dangerous rules one at a time (each is typed to confirm)",
            ));
        }
        let target = claude::target(file, folder, env);
        let (old, new_text, added) = claude::plan(&target.path, &rules).map_err(invalid)?;
        let mut notes = Vec::new();
        if added.is_empty() {
            notes.push("every rule is already in this file".to_owned());
        }
        let (all_sources, _) = claude::sources(folder, env, false, None);
        for raw in &added {
            if let Some(o) = claude::overriding(&all_sources, raw, &anchors) {
                notes.push(o.text());
            }
        }
        if let Some(record) = record
            && let Some(request) = self.perms_request(record, folder)
        {
            let covered = rules
                .iter()
                .filter_map(|r| rule::Rule::parse_any(r))
                .any(|r| rule::allows(&r, &request.target, &anchors));
            if !covered {
                notes.push(
                    "these rules do not cover the request the agent is blocked on".to_owned(),
                );
            }
            let launch = record.launch.clone().unwrap_or_default();
            let (sources, managed_only) =
                claude::sources(folder, env, true, launch.permission_mode.as_deref());
            let decision: Decision =
                super::decide(&sources, &request.target, folder, env, managed_only);
            if matches!(decision.outcome, "deny" | "ask") {
                notes.push(format!(
                    "{}: the allow rule will not stop the prompt",
                    decision.text
                ));
            }
            if managed_only {
                notes.push(
                    "managed settings allow only their own rules: this rule will be ignored"
                        .to_owned(),
                );
            }
        }
        let shown: Vec<String> = views
            .iter()
            .filter(|v| added.iter().any(|a| rule::same(a, &v.rule)))
            .map(|v| v.sentence.clone())
            .collect();
        let preview = Preview {
            agent: SessionKind::Claude,
            file: file.as_str().to_owned(),
            diff: edit::unified_diff(
                &target.path.display().to_string(),
                old.as_deref().unwrap_or(""),
                &new_text,
            ),
            base: claude::digest(old.as_deref()),
            exists: old.is_some(),
            path: target.path,
            can_gitignore: file == claude::File::Local
                && target.ignored == Some(false)
                && target.tracked == Some(false),
            tracked: target.tracked,
            ignored: target.ignored,
            warning: target.warning,
            type_to_confirm: dangerous.first().map(|v| v.rule.clone()),
            sentence: sentence(&shown, &target.reach),
            rules: views,
            added,
            notes,
            ..Preview::default()
        };
        Ok(Plan {
            preview,
            new_text,
            tools,
        })
    }

    fn plan_gemini(
        &self,
        body: &AllowBody,
        folder: &Folder,
        env: &super::Env,
        record: Option<&SessionRecord>,
    ) -> Result<Plan, HubError> {
        if body.rules.len() > MAX_RULES {
            return Err(invalid(format!("at most {MAX_RULES} rules at once")));
        }
        if let Some(other) = body.file.as_deref().filter(|f| *f != gemini::USER_FILE) {
            return Err(invalid(format!(
                "agy has no {other} settings file: its rules are in one file, user"
            )));
        }
        env.user_layer(SessionKind::Gemini).map_err(invalid)?;
        let anchors = folder.anchors(env, claude::File::Local);
        let mut views = Vec::new();
        for raw in &body.rules {
            let c = synth::gemini::candidate(raw, "custom", &anchors, folder.repo())
                .map_err(invalid)?;
            views.push(RuleView {
                rule: c.text,
                risk: c.risk,
                sentence: c.sentence,
            });
        }
        let dangerous: Vec<&RuleView> = views.iter().filter(|v| v.risk.dangerous).collect();
        if dangerous.len() > 1 {
            return Err(invalid(
                "write dangerous rules one at a time (each is typed to confirm)",
            ));
        }
        let rules: Vec<String> = views.iter().map(|v| v.rule.clone()).collect();
        let (old, new_text, added) = gemini::plan(env, &rules).map_err(invalid)?;
        let source = gemini::source(env, &anchors);
        let mut notes = Vec::new();
        if added.is_empty() {
            notes.push("every rule is already in this file".to_owned());
        }
        notes.extend(
            added
                .iter()
                .filter_map(|raw| gemini::overriding(&source, raw, &anchors))
                .map(|o| o.text()),
        );
        if let Some(request) = record.and_then(|r| self.perms_request(r, folder)) {
            if !rules
                .iter()
                .any(|r| gemini::allows(r, &request.target, &anchors))
            {
                notes.push(
                    "these rules do not cover the request the agent is blocked on".to_owned(),
                );
            }
            let decision = gemini::decide(&source, &request.target, &anchors);
            if matches!(decision.outcome, "deny" | "ask") {
                notes.push(format!(
                    "{}: the allow rule will not stop the prompt",
                    decision.text
                ));
            }
        }
        notes.push(
            "agy reads its settings when it starts: a running session goes on asking".to_owned(),
        );
        let shown: Vec<String> = views
            .iter()
            .filter(|v| added.contains(&v.rule))
            .map(|v| v.sentence.clone())
            .collect();
        let path = env.gemini_home.join("settings.json");
        let preview = Preview {
            agent: SessionKind::Gemini,
            file: gemini::USER_FILE.to_owned(),
            diff: edit::unified_diff(
                &path.display().to_string(),
                old.as_deref().unwrap_or(""),
                &new_text,
            ),
            base: claude::digest(old.as_deref()),
            exists: old.is_some(),
            path,
            warning: Some(
                "agy has one settings file: the rule applies in every project on this machine"
                    .to_owned(),
            ),
            type_to_confirm: dangerous.first().map(|v| v.rule.clone()),
            sentence: sentence(&shown, "in every project on this machine"),
            rules: views,
            added,
            notes,
            ..Preview::default()
        };
        Ok(Plan {
            preview,
            new_text,
            tools: rules
                .iter()
                .filter_map(|r| r.split_once('('))
                .map(|(action, _)| action.to_owned())
                .collect(),
        })
    }

    fn plan_codex_rules(
        &self,
        body: &AllowBody,
        folder: &Folder,
        env: &super::Env,
    ) -> Result<Plan, HubError> {
        if body.patterns.len() > MAX_RULES {
            return Err(invalid(format!("at most {MAX_RULES} rules at once")));
        }
        let user = match body.file.as_deref().unwrap_or("project") {
            "project" | "local" => false,
            "user" => true,
            other => {
                return Err(invalid(format!(
                    "unknown rules file {other:?}: project or user"
                )));
            }
        };
        let anchors = folder.anchors(env, claude::File::Local);
        let mut views = Vec::new();
        let mut lines = Vec::new();
        for pattern in &body.patterns {
            let candidate =
                synth::codex::candidate(pattern.clone(), "custom", &anchors, folder.repo())
                    .map_err(invalid)?;
            lines.push((candidate.pattern.clone(), candidate.text.clone()));
            views.push(RuleView {
                rule: candidate.text,
                risk: candidate.risk,
                sentence: candidate.sentence,
            });
        }
        let dangerous: Vec<&RuleView> = views.iter().filter(|v| v.risk.dangerous).collect();
        if dangerous.len() > 1 {
            return Err(invalid(
                "write dangerous rules one at a time (each is typed to confirm)",
            ));
        }
        if user {
            env.user_layer(SessionKind::Codex).map_err(invalid)?;
        }
        let path = codex::rules_path(user, folder, env);
        if !user {
            codex::no_symlink_in_project(folder, &path).map_err(invalid)?;
        }
        let (old, new_text, added) = codex::plan_rules(&path, &lines).map_err(invalid)?;
        let view = codex::view(folder, env, None);
        let mut notes = Vec::new();
        if added.is_empty() {
            notes.push("every rule is already in this file".to_owned());
        }
        notes.push(
            "Codex reads rules when it starts: restart the session for them to apply".to_owned(),
        );
        let warning = if user {
            Some("user rules: they apply in every project on this machine".to_owned())
        } else if view.trust_level.as_deref() != Some("trusted") {
            Some(format!(
                "Codex loads {}'s .codex/rules only once the project is trusted (set trust_level = trusted)",
                codex::project_key(folder).display()
            ))
        } else {
            None
        };
        let reach = if user {
            "in every project on this machine".to_owned()
        } else {
            format!(
                "in Codex sessions in {}",
                codex::project_key(folder).display()
            )
        };
        let shown: Vec<String> = views
            .iter()
            .filter(|v| added.contains(&v.rule))
            .map(|v| v.sentence.clone())
            .collect();
        let (tracked, ignored) = if user {
            (None, None)
        } else {
            claude::git_state(&path)
        };
        let preview = Preview {
            agent: SessionKind::Codex,
            file: if user { "user" } else { "project" }.to_owned(),
            diff: edit::unified_diff(
                &path.display().to_string(),
                old.as_deref().unwrap_or(""),
                &new_text,
            ),
            base: claude::digest(old.as_deref()),
            exists: old.is_some(),
            path,
            tracked,
            ignored,
            warning,
            type_to_confirm: dangerous.first().map(|v| v.rule.clone()),
            sentence: sentence(&shown, &reach),
            rules: views,
            added,
            notes,
            ..Preview::default()
        };
        Ok(Plan {
            preview,
            new_text,
            tools: vec!["exec".to_owned()],
        })
    }

    fn plan_codex_setting(
        body: &AllowBody,
        folder: &Folder,
        env: &super::Env,
    ) -> Result<Plan, HubError> {
        let setting =
            codex::Setting::parse(body.setting.as_deref().unwrap_or("").trim()).map_err(invalid)?;
        let value = body
            .value
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .ok_or_else(|| invalid("give the setting's value"))?;
        if setting == codex::Setting::TrustLevel {
            env.user_layer(SessionKind::Codex).map_err(invalid)?;
        }
        let (path, old, new_text) =
            codex::plan_setting(setting, value, folder, env).map_err(invalid)?;
        let project = codex::project_key(folder);
        let changed = old.as_deref() != Some(new_text.as_str());
        let activation = if setting == codex::Setting::TrustLevel && value == "trusted" {
            codex::trust_activates(folder, env, &folder.anchors(env, claude::File::Local))
        } else {
            codex::Activation::default()
        };
        let activates = &activation.dangers;
        let danger: Option<String> = setting.danger(value).map(str::to_owned).or_else(|| {
            (!activates.is_empty()).then(|| {
                let n = activates.len();
                format!(
                    "trusting it turns on {n} .codex/ setting{} that run a program, send data, or drop a safeguard, each listed as \"turns on\"",
                    if n == 1 { "" } else { "s" }
                )
            })
        });
        let (_, table, key) = codex::setting_place(setting, folder, env);
        let shown = if table.is_empty() {
            format!("{key} = {value}")
        } else {
            format!("[{}] {key} = {value}", table.join("."))
        };
        let (tracked, ignored) = if setting == codex::Setting::TrustLevel {
            (None, None)
        } else {
            claude::git_state(&path)
        };
        let preview = Preview {
            agent: SessionKind::Codex,
            file: if setting == codex::Setting::TrustLevel { "user" } else { "project" }.to_owned(),
            diff: edit::unified_diff(&path.display().to_string(), old.as_deref().unwrap_or(""), &new_text),
            base: if activation == codex::Activation::default() {
                claude::digest(old.as_deref())
            } else {
                format!("{}-{}", claude::digest(old.as_deref()), activation.digest())
            },
            exists: old.is_some(),
            tracked,
            ignored,
            warning: danger.clone().or_else(|| {
                (setting != codex::Setting::TrustLevel).then(|| {
                    "a project setting applies only once the project is trusted, and is shared once committed".to_owned()
                })
            }),
            rules: vec![RuleView {
                rule: shown.clone(),
                risk: rule::Risk {
                    dangerous: danger.is_some(),
                    reason: danger.clone().unwrap_or_default(),
                },
                sentence: setting.sentence(value, &project),
            }],
            added: if changed { vec![shown] } else { Vec::new() },
            sentence: format!("{}.", setting.sentence(value, &project)),
            type_to_confirm: danger.map(|_| value.to_owned()),
            notes: if changed {
                activation
                    .dirs
                    .iter()
                    .map(|d| format!("loads {}", d.display()))
                    .chain(activates.iter().map(|a| format!("turns on {a}")))
                    .chain(["Codex reads its config when it starts: restart the session for it to apply".to_owned()])
                    .collect()
            } else {
                vec!["already set".to_owned()]
            },
            path,
            ..Preview::default()
        };
        Ok(Plan {
            preview,
            new_text,
            tools: vec![body.setting.clone().unwrap_or_default()],
        })
    }

    pub fn perms_preview(&self, body: &AllowBody) -> Result<Preview, HubError> {
        Ok(self.perms_plan(body)?.0.preview)
    }

    pub fn perms_allow(&self, body: &AllowBody) -> Result<Preview, HubError> {
        if !body.confirm {
            return Err(invalid(
                "not confirmed: preview it, then send confirm: true",
            ));
        }
        let Some(base) = body.base.as_deref() else {
            return Err(invalid(
                "give the preview's base: the file is written only if it has not changed since",
            ));
        };
        let guard = self.perms().write_lock();
        let (plan, folder, record) = self.perms_plan(body)?;
        let mut preview = plan.preview;
        if base != preview.base {
            return Err(conflict(
                if plan.tools.first().map(String::as_str) == Some("trust_level") {
                    format!(
                        "{} or a .codex/ under the project changed since the preview: preview it again",
                        preview.path.display()
                    )
                } else {
                    format!(
                        "{} changed since the preview: preview it again",
                        preview.path.display()
                    )
                },
            ));
        }
        if let Some(expected) = &preview.type_to_confirm
            && body.typed.as_deref().map(str::trim) != Some(expected.as_str())
        {
            return Err(invalid(format!(
                "this is dangerous ({}): type it back exactly to confirm: {expected}",
                preview
                    .rules
                    .iter()
                    .find(|r| r.risk.dangerous)
                    .map(|r| r.risk.reason.as_str())
                    .unwrap_or("dangerous")
            )));
        }
        if body.gitignore && !preview.can_gitignore {
            return Err(invalid(
                "gitignore: the file is already ignored, tracked, or not the local one",
            ));
        }
        if !preview.added.is_empty() {
            claude::write_atomic(&preview.path, &plan.new_text).map_err(HubError::Internal)?;
            preview.written = true;
            eprintln!(
                "fw hub: perms: {} wrote {} to {} ({} file) for {}",
                preview.agent.as_str(),
                preview.added.join(" | "),
                preview.path.display(),
                preview.file,
                folder.dir.display()
            );
            let session = record.as_ref().and_then(|r| self.event_session(&r.id));
            self.emit_lifecycle(
                "perms.allowed",
                json!({
                    "session": session,
                    "agent": preview.agent,
                    "file": preview.file,
                    "path": preview.path,
                    "rules": preview.added,
                    "tools": plan.tools,
                    "folder": folder.dir,
                    "dangerous": preview.type_to_confirm.is_some(),
                }),
            );
        }
        if body.gitignore {
            match self.perms_gitignore(&folder, &preview.path) {
                Ok(ignore) => preview.gitignored = Some(ignore),
                Err(e) => preview.notes.push(format!("not added to .gitignore: {e}")),
            }
        }
        drop(guard);
        if body.answer {
            let (answered, note) = match &record {
                Some(record) => self.perms_answer(record, &folder, body.request_key.as_deref()),
                None => (false, "no session named: nothing to answer".to_owned()),
            };
            preview.answered = Some(answered);
            preview.answer_note = Some(note);
        }
        Ok(preview)
    }

    fn perms_gitignore(&self, folder: &Folder, path: &Path) -> Result<std::path::PathBuf, String> {
        let root = folder.local_root(self.perms().env());
        let line = path
            .strip_prefix(&root)
            .map_err(|_| "the local settings file is outside its checkout".to_owned())?
            .to_string_lossy()
            .into_owned();
        let ignore = root.join(".gitignore");
        let mut text = match std::fs::read_to_string(&ignore) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(e) => return Err(format!("{}: {e}", ignore.display())),
        };
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(&format!("/{line}\n"));
        claude::write_atomic(&ignore, &text)?;
        eprintln!("fw hub: perms: added /{line} to {}", ignore.display());
        Ok(ignore)
    }

    fn perms_on_screen(
        &self,
        record: &SessionRecord,
        folder: &Folder,
        key: Option<&str>,
    ) -> Result<(synth::Request, Dialog, Vec<String>), String> {
        let request = self
            .perms_request(record, folder)
            .ok_or("the agent is not blocked on a permission now: nothing to answer")?;
        if key.is_some_and(|k| k != request.key) {
            return Err("the agent now asks something else: answer it yourself".into());
        }
        let pty = self
            .live_session(&record.id)
            .ok_or("the session has no terminal on this hub")?;
        let mut dialog = Dialog { pty, grown: None };
        let mut rows = dialog.rows();
        let shown = match record.kind {
            SessionKind::Claude => {
                let shows = |rows: &[String]| synth::claude::shows(rows, &request, &folder.dir);
                if !shows(&rows) && synth::claude::cut_off(&rows) {
                    rows = dialog.whole(shows);
                }
                shows(&rows)
            }
            SessionKind::Codex | SessionKind::Gemini | SessionKind::Shell => {
                synth::from_screen(record.kind, &rows, &folder.dir)
                    .is_some_and(|s| same_request(&s, &request))
            }
        };
        if !shown {
            return Err(
                "the dialog on screen is not the request these rules were written for: answer it yourself"
                    .into(),
            );
        }
        Ok((request, dialog, rows))
    }

    pub(crate) fn perms_answer(
        &self,
        record: &SessionRecord,
        folder: &Folder,
        key: Option<&str>,
    ) -> (bool, String) {
        let (request, dialog, rows) = match self.perms_on_screen(record, folder, key) {
            Ok(found) => found,
            Err(why) => return (false, why),
        };
        let Some(keys) = yes_key(record.kind, &rows) else {
            return (
                false,
                "no plain \"Yes\" option on the screen: answer it yourself".into(),
            );
        };
        match dialog.pty.write(keys.as_bytes().to_vec()) {
            WriteOutcome::Queued => {
                self.perms().clear_pending(&record.id);
                self.record_decision(crate::hub::permission_decision(
                    record,
                    &request,
                    "yes (once)",
                ));
                (true, "answered Yes".into())
            }
            other
            @ (WriteOutcome::Closed | WriteOutcome::Backlogged | WriteOutcome::HandingOff) => {
                (false, format!("could not type the answer ({other:?})"))
            }
        }
    }

    pub(crate) fn perms_refuse(
        &self,
        record: &SessionRecord,
        folder: &Folder,
        key: &str,
    ) -> (bool, String) {
        let (request, dialog, rows) = match self.perms_on_screen(record, folder, Some(key)) {
            Ok(found) => found,
            Err(why) => return (false, why),
        };
        let Some(keys) = no_key(record.kind, &rows) else {
            return (
                false,
                "no plain \"No\" option on the screen: answer it yourself".into(),
            );
        };
        match dialog.pty.write(keys.into_bytes()) {
            WriteOutcome::Queued => {
                self.perms().clear_pending(&record.id);
                self.record_decision(crate::hub::permission_decision(record, &request, "no"));
                (
                    true,
                    format!(
                        "answered No: that ended {}'s turn, send it a message to go on",
                        record.kind.traits().label
                    ),
                )
            }
            other => (false, format!("could not type the answer ({other:?})")),
        }
    }

    pub(crate) fn trust_answer(&self, record: &SessionRecord) -> Option<(bool, String)> {
        if !record.kind.is_agent() {
            return None;
        }
        let pty = self.live_session(&record.id)?;
        let keys = trust_keys(&pty.screen_text(TextSource::Visible).lines)?;
        Some(match pty.write(keys.into_bytes()) {
            WriteOutcome::Queued => (true, "trusted the folder".into()),
            other => (false, format!("could not type the answer ({other:?})")),
        })
    }

    pub fn perms_suggest(&self, at: &Where, days: i64) -> Result<Value, HubError> {
        if !(1..=MAX_SUGGEST_DAYS).contains(&days) {
            return Err(invalid(format!("days is 1-{MAX_SUGGEST_DAYS}")));
        }
        let (folder, _) = self.perms_resolve(at)?;
        let env = self.perms().env().clone();
        let (sources, _) = claude::sources(&folder, &env, false, None);
        let codex_view = codex::view(&folder, &env, None);
        let anchors = folder.anchors(&env, claude::File::Local);
        let since = chrono::Utc::now().timestamp() - days * 86_400;
        let allowed_claude = |raw: &str| {
            let Some(wanted) = rule::Rule::parse_any(raw) else {
                return false;
            };
            sources
                .iter()
                .filter(|s| s.error.is_none())
                .flat_map(|s| s.allow.iter().chain(&s.ask).chain(&s.deny))
                .filter_map(|a| rule::Rule::parse_any(a))
                .any(|have| rule::subsumes(&have, &wanted, &anchors))
        };
        let allowed_codex = |pattern: &[String]| {
            codex_view
                .rules
                .iter()
                .flat_map(|f| f.rules.iter())
                .any(|r| pattern.starts_with(&r.pattern))
        };
        let gemini = gemini::source(&env, &anchors);
        let allowed_gemini = |wanted: &str| {
            gemini
                .allow
                .iter()
                .chain(&gemini.ask)
                .chain(&gemini.deny)
                .any(|have| gemini::subsumes(have, wanted, &anchors))
        };
        let mut skipped = 0usize;
        let suggestions = self
            .perms()
            .journal()
            .suggestions(&folder.key(), since, |entry| {
                let agent = SessionKind::parse(&entry.agent);
                entry.rules.iter().any(|r| match agent {
                    Some(SessionKind::Claude) => {
                        r.as_str().is_some_and(|rule| !allowed_claude(rule))
                    }
                    Some(SessionKind::Codex) => {
                        words_of(r).is_some_and(|words| !allowed_codex(&words))
                    }
                    Some(SessionKind::Gemini) => {
                        r.as_str().is_some_and(|rule| !allowed_gemini(rule))
                    }
                    Some(SessionKind::Shell) | None => false,
                })
            });
        let mut out = Vec::new();
        for s in suggestions {
            let views: Vec<Value> = s
                .rules
                .iter()
                .filter_map(|r| match SessionKind::parse(&s.agent)? {
                    SessionKind::Claude => {
                        let raw = r.as_str()?;
                        let parsed = rule::Rule::parse(raw).ok()?;
                        Some(json!({
                            "rule": raw,
                            "risk": rule::risk(&parsed, &anchors, folder.repo()),
                            "sentence": rule::describe(&parsed, &anchors),
                        }))
                    }
                    SessionKind::Codex => {
                        let words = words_of(r)?;
                        let c = synth::codex::candidate(words, "suggested", &anchors, folder.repo()).ok()?;
                        Some(json!({"pattern": c.pattern, "rule": c.text, "risk": c.risk, "sentence": c.sentence}))
                    }
                    SessionKind::Gemini => {
                        let c = synth::gemini::candidate(r.as_str()?, "suggested", &anchors, folder.repo()).ok()?;
                        Some(json!({"rule": c.text, "text": c.text, "risk": c.risk, "sentence": c.sentence}))
                    }
                    SessionKind::Shell => None,
                })
                .collect();
            if views.iter().any(|v| v["risk"]["dangerous"] == true) || views.is_empty() {
                skipped += 1;
                continue;
            }
            out.push(json!({
                "agent": s.agent,
                "tool": s.tool,
                "rules": views,
                "count": s.count,
                "sessions": s.sessions,
                "last_at": s.last_at,
            }));
        }
        Ok(json!({
            "folder": folder.dir,
            "repo": folder.key(),
            "days": days,
            "suggestions": out,
            "skipped_dangerous": skipped,
        }))
    }
}

fn words_of(rule: &Value) -> Option<Vec<String>> {
    Some(
        rule.as_array()?
            .iter()
            .filter_map(|w| w.as_str().map(str::to_owned))
            .collect(),
    )
}

pub(crate) fn same_request(screen: &synth::Request, request: &synth::Request) -> bool {
    use super::rule::Target;
    if screen.key == request.key {
        return true;
    }
    match (&screen.target, &request.target) {
        (Target::Command { command: a }, Target::Command { command: b }) => {
            let squash = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ");
            let (a, b) = (squash(a), squash(b));
            !a.is_empty() && (a == b || (a.len() >= 8 && b.starts_with(&a)))
        }
        (Target::Edit { path }, _) if request.also.contains(path) => true,
        (a, b) => a == b,
    }
}

fn dialog_options(rows: &[String]) -> Vec<String> {
    rows.iter()
        .map(|r| {
            r.trim()
                .trim_start_matches(['❯', '›', '▶', '│'])
                .trim_end_matches('│')
                .trim()
                .to_owned()
        })
        .collect()
}

pub fn no_key(kind: SessionKind, rows: &[String]) -> Option<String> {
    match kind {
        SessionKind::Codex => Some("\u{1b}".to_owned()),
        SessionKind::Gemini => synth::gemini::no_key(&dialog_options(rows)),
        SessionKind::Claude | SessionKind::Shell => None,
    }
}

const WHOLE_ROWS: u16 = 240;
const REDRAW_WAIT: std::time::Duration = std::time::Duration::from_secs(3);

struct Dialog {
    pty: std::sync::Arc<crate::pty::PtySession>,
    grown: Option<(u16, u16)>,
}

impl Dialog {
    fn rows(&self) -> Vec<String> {
        self.pty.screen_text(TextSource::Visible).lines
    }

    fn whole(&mut self, shows: impl Fn(&[String]) -> bool) -> Vec<String> {
        let (cols, rows) = self.pty.size();
        if rows >= WHOLE_ROWS || self.pty.resize(cols, WHOLE_ROWS).is_err() {
            return self.rows();
        }
        self.grown = Some((cols, rows));
        let mut seen = Vec::new();
        crate::daemon::wait_until(REDRAW_WAIT, || {
            seen = self.rows();
            shows(&seen)
        });
        seen
    }
}

impl Drop for Dialog {
    fn drop(&mut self) {
        if let Some((cols, rows)) = self.grown.take()
            && self.pty.size() == (cols, WHOLE_ROWS)
            && let Err(e) = self.pty.resize(cols, rows)
        {
            eprintln!("fw hub: a terminal kept {WHOLE_ROWS} rows after an answer: {e}");
        }
    }
}

pub fn yes_key(kind: SessionKind, rows: &[String]) -> Option<&'static str> {
    let options = dialog_options(rows);
    match kind {
        SessionKind::Claude => synth::claude::yes_key(&options),
        SessionKind::Codex => {
            synth::codex::yes_key(&options).or_else(|| synth::codex::form_key(rows))
        }
        SessionKind::Gemini => synth::gemini::yes_key(&options),
        SessionKind::Shell => None,
    }
}

const GEMINI_FOOTER: &str = "navigate · enter confirm";

const TRUST_DIALOG: [&str; 7] = [
    "trust the contents of this project",
    "trust this folder",
    "trust this repository",
    "trust the files in this folder",
    "trust the contents of this directory",
    "accessing workspace",
    "quick safety check",
];

const DIALOG_BLOCK: usize = 20;

fn is_rule(row: &str) -> bool {
    let row = row.trim();
    row.chars().count() >= 3
        && row
            .chars()
            .all(|c| matches!(c, '─' | '━' | '═' | '╌' | '-'))
}

pub fn trust_keys(rows: &[String]) -> Option<String> {
    let block: Vec<usize> = rows
        .iter()
        .enumerate()
        .rev()
        .filter(|(_, r)| !r.trim().is_empty())
        .take(DIALOG_BLOCK)
        .map(|(i, _)| i)
        .collect();
    let (cursor, column) = block
        .iter()
        .take(8)
        .find_map(|&i| cursor_column(&rows[i]).map(|c| (i, c)))?;
    let sibling = |row: &str| {
        let chars: Vec<char> = row.chars().collect();
        chars.len() > column
            && chars[..column].iter().all(|c| c.is_whitespace())
            && !chars[column].is_whitespace()
            && cursor_column(row).is_none()
    };
    let mut first = cursor;
    while first > 0 && sibling(&rows[first - 1]) {
        first -= 1;
    }
    let mut last = cursor;
    while last + 1 < rows.len() && sibling(&rows[last + 1]) {
        last += 1;
    }
    if last == first {
        return None;
    }
    if first > 0 && is_rule(&rows[first - 1]) {
        return None;
    }
    let after = &rows[last + 1..];
    if after.first().is_some_and(|r| !r.trim().is_empty()) || after.iter().any(|r| is_rule(r)) {
        return None;
    }
    let footer = after.iter().find(|r| !r.trim().is_empty())?.to_lowercase();
    if !(footer.contains("enter") && footer.contains("esc") || footer.contains(GEMINI_FOOTER)) {
        return None;
    }
    let top = *block.last()?;
    let mut phrase = false;
    for row in rows[top..first].iter().rev() {
        if is_rule(row) {
            break;
        }
        let row = row.to_lowercase();
        if TRUST_DIALOG.iter().any(|p| row.contains(p)) {
            phrase = true;
            break;
        }
    }
    if !phrase {
        return None;
    }
    let yes = (first..=last).find(|&j| {
        let label: String = rows[j].chars().skip(column).collect();
        let label = label
            .trim_start_matches(|c: char| c.is_ascii_digit())
            .trim_start_matches('.')
            .trim()
            .to_lowercase();
        label.starts_with("yes") || label.starts_with("trust and continue")
    })?;
    let moves = if yes < cursor {
        "\x1b[A".repeat(cursor - yes)
    } else {
        "\x1b[B".repeat(yes - cursor)
    };
    Some(format!("{moves}\r"))
}

fn cursor_column(row: &str) -> Option<usize> {
    let lead = row.chars().take_while(|c| c.is_whitespace()).count();
    let mut rest = row.chars().skip(lead);
    if !matches!(rest.next()?, '❯' | '›' | '>' | '▶' | '➤') {
        return None;
    }
    let gap = rest.clone().take_while(|c| c.is_whitespace()).count();
    (gap > 0 && rest.nth(gap).is_some()).then_some(lead + 1 + gap)
}

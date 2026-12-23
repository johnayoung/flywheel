use super::{Env, Folder};
use super::{edit, rule};
use crate::review::runner;
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::time::Duration;

const NOT_JSON: &str = "not valid JSON";

const MAX_SETTINGS_BYTES: u64 = 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum File {
    Local,
    Project,
    User,
}

impl File {
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim() {
            "" | "local" => Ok(Self::Local),
            "project" => Ok(Self::Project),
            "user" => Ok(Self::User),
            other => Err(format!(
                "unknown settings file {other:?}: local, project, or user"
            )),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::Project => "project",
            Self::User => "user",
        }
    }

    pub fn path(self, folder: &Folder, env: &Env) -> PathBuf {
        match self {
            Self::Local => folder.local_root(env).join(".claude/settings.local.json"),
            Self::Project => folder.dir.join(".claude/settings.json"),
            Self::User => env.claude_dir.join("settings.json"),
        }
    }

    pub fn reach(self, folder: &Folder, env: &Env) -> String {
        match self {
            Self::Local => format!(
                "in your Claude Code sessions in {}{}",
                folder.local_root(env).display(),
                if folder.main.is_some() {
                    " and its worktrees"
                } else {
                    ""
                }
            ),
            Self::Project => format!(
                "for everyone whose Claude Code reads {} (shared once committed)",
                Self::Project.path(folder, env).display()
            ),
            Self::User => "in every project on this machine".to_owned(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct Source {
    pub scope: &'static str,
    pub label: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<PathBuf>,
    pub exists: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub allow: Vec<String>,
    pub ask: Vec<String>,
    pub deny: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_mode: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub additional_directories: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<File>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub overridden: Vec<Override>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Override {
    pub rule: String,
    pub by: String,
    pub decision: &'static str,
    pub scope: &'static str,
}

impl Override {
    pub fn text(&self) -> String {
        format!(
            "the {} rule {} ({}) overrides {}: {}",
            self.decision,
            self.by,
            self.scope,
            self.rule,
            if self.decision == "deny" {
                "the agent is still refused"
            } else {
                "the agent still asks"
            }
        )
    }
}

pub fn overriding(sources: &[Source], allow: &str, anchors: &rule::Anchors) -> Option<Override> {
    let allow_rule = rule::Rule::parse_any(allow)?;
    for decision in ["deny", "ask"] {
        for source in sources.iter().filter(|s| s.error.is_none()) {
            let list = if decision == "deny" {
                &source.deny
            } else {
                &source.ask
            };
            for raw in list {
                if let Some(by) = rule::Rule::parse_any(raw)
                    && rule::subsumes(&by, &allow_rule, anchors)
                {
                    return Some(Override {
                        rule: allow.to_owned(),
                        by: raw.clone(),
                        decision,
                        scope: source.scope,
                    });
                }
            }
        }
    }
    None
}

pub fn mark_overridden(sources: &mut [Source], anchors: &rule::Anchors) {
    let marks: Vec<Vec<Override>> = sources
        .iter()
        .map(|s| {
            s.allow
                .iter()
                .filter_map(|a| overriding(sources, a, anchors))
                .collect()
        })
        .collect();
    for (source, marks) in sources.iter_mut().zip(marks) {
        source.overridden = marks;
    }
}

fn strings(value: Option<&serde_json::Value>) -> Vec<String> {
    value
        .and_then(|v| v.as_array())
        .map(|items| {
            items
                .iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

fn read_into(source: &mut Source, path: &Path) -> Option<serde_json::Value> {
    let value = read_settings(source, path);
    if let Some(error) = source.error.as_mut().filter(|e| e.starts_with(NOT_JSON)) {
        error.push_str(" (Claude Code skips this file)");
    }
    value
}

pub(super) fn read_settings(source: &mut Source, path: &Path) -> Option<serde_json::Value> {
    source.path = Some(path.to_path_buf());
    let meta = match std::fs::metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(e) => {
            source.exists = true;
            source.error = Some(e.to_string());
            return None;
        }
    };
    source.exists = true;
    if meta.len() > MAX_SETTINGS_BYTES {
        source.error = Some(format!("larger than {} KiB", MAX_SETTINGS_BYTES / 1024));
        return None;
    }
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) => {
            source.error = Some(e.to_string());
            return None;
        }
    };
    if text.trim().is_empty() {
        return None;
    }
    let value: serde_json::Value = match serde_json::from_str(&text) {
        Ok(v) => v,
        Err(e) => {
            source.error = Some(format!("{NOT_JSON}: {e}"));
            return None;
        }
    };
    let perms = value.get("permissions");
    source.allow = strings(perms.and_then(|p| p.get("allow")));
    source.ask = strings(perms.and_then(|p| p.get("ask")));
    source.deny = strings(perms.and_then(|p| p.get("deny")));
    source.default_mode = perms
        .and_then(|p| p.get("defaultMode"))
        .and_then(|v| v.as_str())
        .map(str::to_owned);
    source.additional_directories = strings(perms.and_then(|p| p.get("additionalDirectories")));
    Some(value)
}

pub fn sources(
    folder: &Folder,
    env: &Env,
    session: bool,
    launch_mode: Option<&str>,
) -> (Vec<Source>, bool) {
    let mut out = Vec::new();
    let mut managed_only = false;
    let mut managed_files = vec![env.managed_dir.join("managed-settings.json")];
    if let Ok(entries) = std::fs::read_dir(env.managed_dir.join("managed-settings.d")) {
        let mut names: Vec<PathBuf> = entries
            .filter_map(Result::ok)
            .map(|e| e.path())
            .filter(|p| {
                p.extension().is_some_and(|x| x == "json")
                    && !p
                        .file_name()
                        .is_some_and(|n| n.to_string_lossy().starts_with('.'))
            })
            .collect();
        names.sort();
        managed_files.extend(names);
    }
    for path in managed_files {
        let mut source = Source {
            scope: "managed",
            label: path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default(),
            ..Source::default()
        };
        let value = read_into(&mut source, &path);
        if value
            .as_ref()
            .and_then(|v| v.get("allowManagedPermissionRulesOnly"))
            .and_then(|v| v.as_bool())
            == Some(true)
        {
            managed_only = true;
            source.notes.push(
                "allowManagedPermissionRulesOnly: rules from every other source are ignored".into(),
            );
        }
        if source.exists {
            out.push(source);
        }
    }
    if out.iter().all(|s| s.scope != "managed") {
        out.push(Source {
            scope: "managed",
            label: "managed-settings.json".into(),
            path: Some(env.managed_dir.join("managed-settings.json")),
            notes: vec![
                "none on this machine (server-managed policy, if any, is not visible here)".into(),
            ],
            ..Source::default()
        });
    }
    if session {
        out.push(Source {
            scope: "command line",
            label: "the hub's --settings: status hooks only, no rules".into(),
            exists: true,
            default_mode: launch_mode.map(str::to_owned),
            notes: launch_mode
                .map(|m| vec![format!("launched with --permission-mode {m}")])
                .unwrap_or_default(),
            ..Source::default()
        });
    }
    let local_path = File::Local.path(folder, env);
    let mut local = Source {
        scope: "local",
        label: ".claude/settings.local.json".into(),
        file: Some(File::Local),
        ..Source::default()
    };
    read_into(&mut local, &local_path);
    out.push(local);
    let legacy = folder.dir.join(".claude/settings.local.json");
    if legacy != local_path && legacy.exists() {
        let mut source = Source {
            scope: "local",
            label: "legacy .claude/settings.local.json (still read)".into(),
            ..Source::default()
        };
        read_into(&mut source, &legacy);
        out.push(source);
    }
    let mut project = Source {
        scope: "project",
        label: ".claude/settings.json".into(),
        file: Some(File::Project),
        ..Source::default()
    };
    read_into(&mut project, &File::Project.path(folder, env));
    if !project.allow.is_empty() {
        project.notes.push(
            "its allow rules apply once the folder is trusted (the workspace trust dialog)".into(),
        );
    }
    out.push(project);
    let mut user = Source {
        scope: "user",
        label: "~/.claude/settings.json".into(),
        file: Some(File::User),
        ..Source::default()
    };
    read_into(&mut user, &File::User.path(folder, env));
    out.push(user);
    for source in &mut out {
        if source.scope != "managed" && source.scope != "command line" {
            if managed_only && !source.allow.is_empty() {
                source
                    .notes
                    .push("ignored: managed settings allow only their own rules".into());
            }
            if matches!(
                source.default_mode.as_deref(),
                Some("auto" | "bypassPermissions")
            ) && matches!(source.scope, "local" | "project")
            {
                source.notes.push(
                    "defaultMode auto / bypassPermissions has no effect from this file".into(),
                );
            }
        }
    }
    (out, managed_only)
}

const GIT_TIMEOUT: Duration = Duration::from_secs(10);

fn git_code(dir: &Path, args: &[&str]) -> Option<i32> {
    let output = runner::run(&runner::Spec {
        program: "git",
        dir,
        args: args.iter().map(|a| (*a).to_owned()).collect(),
        stdin: None,
        timeout: GIT_TIMEOUT,
        limit: 64 * 1024,
    })
    .ok()?;
    if output.timed_out {
        return None;
    }
    output.code
}

pub fn git_state(path: &Path) -> (Option<bool>, Option<bool>) {
    let mut dir = path.parent();
    while let Some(d) = dir {
        if d.is_dir() {
            break;
        }
        dir = d.parent();
    }
    let Some(dir) = dir else {
        return (None, None);
    };
    if git_code(dir, &["rev-parse", "--is-inside-work-tree"]) != Some(0) {
        return (None, None);
    }
    let p = path.to_string_lossy();
    let tracked = git_code(dir, &["ls-files", "--error-unmatch", "--", &p]).map(|c| c == 0);
    let ignored = match git_code(dir, &["check-ignore", "-q", "--", &p]) {
        Some(0) => Some(true),
        Some(1) => Some(false),
        _ => None,
    };
    (tracked, ignored)
}

#[derive(Debug, Clone, Serialize)]
pub struct Target {
    pub file: File,
    pub path: PathBuf,
    pub exists: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tracked: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ignored: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
    pub reach: String,
}

pub fn target(file: File, folder: &Folder, env: &Env) -> Target {
    let path = file.path(folder, env);
    let (tracked, ignored) = if file == File::User {
        (None, None)
    } else {
        git_state(&path)
    };
    let warning = match file {
        File::Local if tracked == Some(true) => Some(
            "this local settings file is tracked by git: the rule would be committed for everyone, and Claude Code holds a tracked local file's allow rules until the folder is trusted".to_owned(),
        ),
        File::Local if tracked == Some(false) && ignored == Some(false) => Some(
            "this local settings file is not git-ignored: `git add -A` would commit it (the hub can add it to .gitignore: `--gitignore`, or the box in the preview)".to_owned(),
        ),
        File::Project => Some(
            "the project file is shared: once committed, everyone who uses the repo gets the rule (after they trust the folder)".to_owned(),
        ),
        File::User => Some("user settings: the rule applies in every project on this machine".to_owned()),
        File::Local => None,
    };
    Target {
        file,
        exists: path.exists(),
        path,
        tracked,
        ignored,
        warning,
        reach: file.reach(folder, env),
    }
}

pub fn digest(text: Option<&str>) -> String {
    use sha2::{Digest, Sha256};
    match text {
        None => String::new(),
        Some(text) => Sha256::digest(text.as_bytes())[..12]
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect(),
    }
}

pub fn read_for_edit(path: &Path) -> Result<Option<String>, String> {
    for p in [Some(path), path.parent()].into_iter().flatten() {
        if std::fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_symlink()) {
            return Err(format!("{} is a symlink: edit it by hand", p.display()));
        }
    }
    match std::fs::metadata(path) {
        Ok(meta) if meta.len() > MAX_SETTINGS_BYTES => {
            return Err(format!(
                "{} is larger than {} KiB",
                path.display(),
                MAX_SETTINGS_BYTES / 1024
            ));
        }
        _ => {}
    }
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

pub fn accepts(rule: &super::rule::Rule) -> Result<(), String> {
    let tool = rule.tool.as_str();
    let spec = rule.spec.as_deref().map(str::trim);
    if !tool.starts_with("mcp__") && !tool.starts_with(|c: char| c.is_ascii_uppercase()) {
        let hint = if matches!(tool, "command" | "cmd" | "exec" | "shell" | "sh" | "bash") {
            match spec {
                Some(spec) => format!("a command rule is Bash({spec})"),
                None => "the command tool is Bash".to_owned(),
            }
        } else {
            "write a rule like Bash(ls *) or Edit(src/**)".to_owned()
        };
        return Err(format!(
            "{:?}: Claude Code's tool names start with a capital letter, so it would skip this rule: {hint}",
            rule.to_string()
        ));
    }
    let Some(spec) = spec else {
        return Ok(());
    };
    match tool {
        "Bash" if spec == ":*" => Err(format!(
            "{:?}: `:*` needs a command before it, e.g. Bash(git status:*)",
            rule.to_string()
        )),
        "Read" | "Edit" if spec.ends_with(":*") => Err(format!(
            "{:?}: `:*` is for Bash rules only; a file rule takes a glob, e.g. {tool}(src/**)",
            rule.to_string()
        )),
        "WebSearch" if spec.contains(['*', '?']) => Err(format!(
            "{:?}: a WebSearch rule takes exact words, no * or ?",
            rule.to_string()
        )),
        _ => Ok(()),
    }
}

pub fn plan(
    path: &Path,
    rules: &[String],
) -> Result<(Option<String>, String, Vec<String>), String> {
    let old = read_for_edit(path)?;
    let (new, added) = edit::add_allow_rules(old.as_deref().unwrap_or(""), rules)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    Ok((old, new, added))
}

pub fn write_atomic(path: &Path, text: &str) -> Result<(), String> {
    let dir = path
        .parent()
        .ok_or_else(|| format!("{} has no directory", path.display()))?;
    if !dir.exists() {
        std::fs::create_dir_all(dir)
            .map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    }
    crate::util::write_atomic(path, text.as_bytes(), crate::util::FileMode::KeepOr(0o644))
        .map_err(|e| format!("cannot write {}: {e}", path.display()))
}

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use chrono::{SecondsFormat, Utc};
use serde::{Deserialize, Serialize};

pub const HOME_ENV: &str = "FLYWHEEL_HOME";
pub const CLAUDE_ACCOUNTS_DIRNAME: &str = "claude-accounts";
pub const CODEX_ACCOUNTS_DIRNAME: &str = "codex-accounts";
pub const DEFAULT_HOME_DIRNAME: &str = ".flywheel";
pub const PROJECT_ID_KEY: &str = "flywheel.projectid";
pub const META_FILENAME: &str = "meta.json";

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ProjectError {
    #[error("cannot locate the flywheel home: set ${HOME_ENV} or $HOME")]
    NoHome,
    #[error(
        "{} is not inside a git repository: flywheel identifies a project by its git repo \
         (run from a git checkout, or `git init` one)",
        dir.display()
    )]
    NotAGitRepo { dir: PathBuf },
    #[error("git {command} failed in {}: {message}", dir.display())]
    Git {
        command: String,
        dir: PathBuf,
        message: String,
    },
    #[error(
        "{}: git config {PROJECT_ID_KEY} = {value:?} is not a UUID (fix or unset it, or run \
         `fw project relink`)",
        config.display()
    )]
    MalformedId { config: PathBuf, value: String },
    #[error("{}: {message}", path.display())]
    Io { path: PathBuf, message: String },
    #[error("{0}")]
    Invalid(String),
}

fn io_err(path: &Path) -> impl FnOnce(std::io::Error) -> ProjectError + '_ {
    move |err| ProjectError::Io {
        path: path.to_path_buf(),
        message: err.to_string(),
    }
}

pub fn home_from(flywheel_home: Option<&str>, home: Option<&str>, cwd: &Path) -> Option<PathBuf> {
    if let Some(value) = flywheel_home.filter(|v| !v.is_empty()) {
        let path = Path::new(value);
        return Some(if path.is_absolute() {
            path.to_path_buf()
        } else {
            cwd.join(path)
        });
    }
    let home = home.filter(|v| !v.is_empty())?;
    Some(Path::new(home).join(DEFAULT_HOME_DIRNAME))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Home {
    root: PathBuf,
}

impl Home {
    pub fn at(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn from_env() -> Result<Self, ProjectError> {
        let flywheel_home = std::env::var(HOME_ENV).ok();
        let home = std::env::var("HOME").ok();
        let cwd = std::env::current_dir().unwrap_or_default();
        home_from(flywheel_home.as_deref(), home.as_deref(), &cwd)
            .map(Self::at)
            .ok_or(ProjectError::NoHome)
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn config_file(&self) -> PathBuf {
        self.root.join("config.toml")
    }

    pub fn trust_file(&self) -> PathBuf {
        self.root.join("trust.json")
    }

    pub fn hub_dir(&self) -> PathBuf {
        self.root.join("hub")
    }

    pub fn claude_accounts_dir(&self) -> PathBuf {
        self.hub_dir().join(CLAUDE_ACCOUNTS_DIRNAME)
    }

    pub fn account_token_path(&self, name: &str) -> PathBuf {
        self.claude_accounts_dir().join(format!("{name}.token"))
    }

    pub fn codex_login_home(&self, name: &str) -> PathBuf {
        self.hub_dir().join(CODEX_ACCOUNTS_DIRNAME).join(name)
    }

    pub fn self_update_dir(&self) -> PathBuf {
        self.root.join("self-update")
    }

    pub fn self_update_lock(&self) -> PathBuf {
        self.self_update_dir().join("lock")
    }

    pub fn self_update_previous_dir(&self) -> PathBuf {
        self.self_update_dir().join("previous")
    }

    pub fn self_update_state(&self) -> PathBuf {
        self.self_update_dir().join("state.json")
    }

    pub fn projects_dir(&self) -> PathBuf {
        self.root.join("projects")
    }

    pub fn project(&self, id: &str) -> ProjectPaths {
        ProjectPaths {
            root: self.projects_dir().join(id),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectPaths {
    root: PathBuf,
}

impl ProjectPaths {
    pub fn at(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }
    pub fn root(&self) -> &Path {
        &self.root
    }
    pub fn meta(&self) -> PathBuf {
        self.root.join(META_FILENAME)
    }
    pub fn config(&self) -> PathBuf {
        self.root.join("config.toml")
    }
    pub fn db(&self) -> PathBuf {
        self.root.join("flywheel.sqlite")
    }
    pub fn specs(&self) -> PathBuf {
        self.root.join("specs")
    }
    pub fn tasks(&self) -> PathBuf {
        self.root.join("tasks")
    }
    pub fn transcripts(&self) -> PathBuf {
        self.root.join("transcripts")
    }
    pub fn worktrees(&self) -> PathBuf {
        self.root.join("worktrees")
    }
    pub fn held_out(&self) -> PathBuf {
        self.root.join("held-out")
    }
    pub fn evals(&self) -> PathBuf {
        self.root.join("evals")
    }
    pub fn logs(&self) -> PathBuf {
        self.root.join("logs")
    }
    pub fn autopilot_logs(&self) -> PathBuf {
        self.logs().join("autopilot")
    }
    pub fn worker_logs(&self) -> PathBuf {
        self.logs().join("worker")
    }
    pub fn merge_lock(&self) -> PathBuf {
        self.root.join(".merge.lock")
    }
    pub fn landing_queue(&self) -> PathBuf {
        crate::landing_queue::queue_dir_beside(&self.merge_lock())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectMeta {
    pub id: String,
    pub path: PathBuf,
    pub git_common_dir: PathBuf,
    pub remote: Option<String>,
    pub first_seen: String,
    pub last_seen: String,
}

pub fn read_meta(paths: &ProjectPaths) -> Result<Option<ProjectMeta>, ProjectError> {
    let path = paths.meta();
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(io_err(&path)(err)),
    };
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|err| ProjectError::Io {
            path,
            message: format!("invalid meta.json: {err}"),
        })
}

pub fn write_meta(paths: &ProjectPaths, meta: &ProjectMeta) -> Result<(), ProjectError> {
    fs::create_dir_all(paths.root()).map_err(io_err(paths.root()))?;
    let path = paths.meta();
    let tmp = paths.root().join(format!(
        ".{META_FILENAME}.{}.tmp",
        uuid::Uuid::new_v4().simple()
    ));
    let mut text = serde_json::to_string_pretty(meta).map_err(|err| ProjectError::Io {
        path: path.clone(),
        message: err.to_string(),
    })?;
    text.push('\n');
    fs::write(&tmp, text).map_err(io_err(&tmp))?;
    fs::rename(&tmp, &path).map_err(|err| {
        let _ = fs::remove_file(&tmp);
        io_err(&path)(err)
    })
}

fn now_stamp() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true)
}

fn git(dir: &Path, args: &[&str]) -> Result<std::process::Output, ProjectError> {
    Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map_err(|err| ProjectError::Git {
            command: args.join(" "),
            dir: dir.to_path_buf(),
            message: err.to_string(),
        })
}

fn stdout_line(output: &std::process::Output) -> String {
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

pub fn git_common_dir(dir: &Path) -> Result<PathBuf, ProjectError> {
    let output = git(dir, &["rev-parse", "--git-common-dir"])?;
    if !output.status.success() {
        return Err(ProjectError::NotAGitRepo {
            dir: dir.to_path_buf(),
        });
    }
    let raw = PathBuf::from(stdout_line(&output));
    let joined = if raw.is_absolute() {
        raw
    } else {
        dir.join(raw)
    };
    joined.canonicalize().map_err(io_err(&joined))
}

fn main_worktree(common_dir: &Path) -> Result<PathBuf, ProjectError> {
    let output = git(common_dir, &["worktree", "list", "--porcelain"])?;
    if output.status.success()
        && let Some(path) = String::from_utf8_lossy(&output.stdout)
            .lines()
            .find_map(|line| line.strip_prefix("worktree "))
    {
        let path = PathBuf::from(path);
        return Ok(path.canonicalize().unwrap_or(path));
    }
    if common_dir.file_name().is_some_and(|n| n == ".git")
        && let Some(parent) = common_dir.parent()
    {
        return Ok(parent.to_path_buf());
    }
    Ok(common_dir.to_path_buf())
}

fn read_stored_id(common_dir: &Path) -> Result<Option<String>, ProjectError> {
    let config = common_dir.join("config");
    if !config.is_file() {
        return Ok(None);
    }
    let output = Command::new("git")
        .arg("config")
        .arg("--file")
        .arg(&config)
        .args(["--get", PROJECT_ID_KEY])
        .stdin(Stdio::null())
        .output()
        .map_err(|err| ProjectError::Git {
            command: format!("config --get {PROJECT_ID_KEY}"),
            dir: common_dir.to_path_buf(),
            message: err.to_string(),
        })?;
    if !output.status.success() {
        return Ok(None);
    }
    let value = stdout_line(&output);
    if value.is_empty() {
        return Ok(None);
    }
    match uuid::Uuid::parse_str(&value) {
        Ok(parsed) => Ok(Some(parsed.hyphenated().to_string())),
        Err(_) => Err(ProjectError::MalformedId { config, value }),
    }
}

pub fn stored_project_id(dir: &Path) -> Result<Option<String>, ProjectError> {
    read_stored_id(&git_common_dir(dir)?)
}

fn write_stored_id(common_dir: &Path, id: &str) -> Result<(), ProjectError> {
    let config = common_dir.join("config");
    let output = Command::new("git")
        .arg("config")
        .arg("--file")
        .arg(&config)
        .args([PROJECT_ID_KEY, id])
        .stdin(Stdio::null())
        .output()
        .map_err(|err| ProjectError::Git {
            command: format!("config {PROJECT_ID_KEY}"),
            dir: common_dir.to_path_buf(),
            message: err.to_string(),
        })?;
    if output.status.success() {
        return Ok(());
    }
    Err(ProjectError::Git {
        command: format!("config {PROJECT_ID_KEY}"),
        dir: common_dir.to_path_buf(),
        message: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
    })
}

fn origin_url(common_dir: &Path) -> Option<String> {
    let output = Command::new("git")
        .arg("config")
        .arg("--file")
        .arg(common_dir.join("config"))
        .args(["--get", "remote.origin.url"])
        .stdin(Stdio::null())
        .output()
        .ok()?;
    let url = stdout_line(&output);
    (output.status.success() && !url.is_empty()).then_some(url)
}

fn mint_id(common_dir: &Path) -> Result<String, ProjectError> {
    let id = uuid::Uuid::new_v4().hyphenated().to_string();
    match write_stored_id(common_dir, &id) {
        Ok(()) => Ok(id),
        Err(failure) => match read_stored_id(common_dir)? {
            Some(existing) => Ok(existing),
            None => Err(failure),
        },
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Project {
    pub id: String,
    pub paths: ProjectPaths,
    pub meta: ProjectMeta,
}

pub fn worktree_toplevel(dir: &Path) -> Result<PathBuf, ProjectError> {
    let output = git(dir, &["rev-parse", "--show-toplevel"])?;
    if !output.status.success() {
        return Err(ProjectError::NotAGitRepo {
            dir: dir.to_path_buf(),
        });
    }
    let top = PathBuf::from(stdout_line(&output));
    Ok(top.canonicalize().unwrap_or(top))
}

pub fn resolve_project(home: &Home, dir: &Path) -> Result<Project, ProjectError> {
    let common_dir = git_common_dir(dir)?;
    let path = main_worktree(&common_dir)?;
    let remote = origin_url(&common_dir);
    let now = now_stamp();

    let id = match read_stored_id(&common_dir)? {
        Some(id) => {
            let paths = home.project(&id);
            match read_meta(&paths)? {
                Some(meta) if meta.git_common_dir != common_dir && is_original(&meta, &id)? => {
                    mint_id(&common_dir)?
                }
                _ => id,
            }
        }
        None => mint_id(&common_dir)?,
    };

    let paths = home.project(&id);
    let meta = match read_meta(&paths)? {
        Some(mut meta) => {
            meta.id.clone_from(&id);
            meta.path = path;
            meta.git_common_dir = common_dir;
            meta.remote = remote;
            meta.last_seen = now;
            meta
        }
        None => ProjectMeta {
            id: id.clone(),
            path,
            git_common_dir: common_dir,
            remote,
            first_seen: now.clone(),
            last_seen: now,
        },
    };
    write_meta(&paths, &meta)?;
    Ok(Project { id, paths, meta })
}

pub fn would_mint(home: &Home, dir: &Path) -> Result<bool, ProjectError> {
    let common_dir = git_common_dir(dir)?;
    let Some(id) = read_stored_id(&common_dir)? else {
        return Ok(true);
    };
    Ok(match read_meta(&home.project(&id))? {
        Some(meta) => meta.git_common_dir != common_dir && is_original(&meta, &id)?,
        None => false,
    })
}

pub fn bind_project(home: &Home, local: &Project, id: &str) -> Result<Project, ProjectError> {
    if id == local.id {
        return Ok(local.clone());
    }
    let paths = home.project(id);
    let now = now_stamp();
    let meta = match read_meta(&paths)? {
        Some(mut meta) => {
            meta.id = id.to_owned();
            meta.path.clone_from(&local.meta.path);
            meta.git_common_dir.clone_from(&local.meta.git_common_dir);
            meta.remote.clone_from(&local.meta.remote);
            meta.last_seen = now;
            meta
        }
        None => ProjectMeta {
            id: id.to_owned(),
            path: local.meta.path.clone(),
            git_common_dir: local.meta.git_common_dir.clone(),
            remote: local.meta.remote.clone(),
            first_seen: now.clone(),
            last_seen: now,
        },
    };
    write_meta(&paths, &meta)?;
    Ok(Project {
        id: id.to_owned(),
        paths,
        meta,
    })
}

fn is_original(meta: &ProjectMeta, id: &str) -> Result<bool, ProjectError> {
    if !meta.git_common_dir.is_dir() {
        return Ok(false);
    }
    Ok(read_stored_id(&meta.git_common_dir)
        .ok()
        .flatten()
        .is_some_and(|stored| stored == id))
}

pub fn resolve_cwd_project() -> Result<Project, ProjectError> {
    let home = Home::from_env()?;
    let cwd = std::env::current_dir().map_err(|err| ProjectError::Io {
        path: PathBuf::from("."),
        message: format!("cannot resolve the working directory: {err}"),
    })?;
    resolve_project(&home, &cwd)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ProjectEntry {
    pub id: String,
    pub path: PathBuf,
}

fn is_uuid(name: &str) -> bool {
    uuid::Uuid::parse_str(name).is_ok()
}

fn project_dirs(home: &Home) -> Result<Vec<(String, Option<ProjectMeta>)>, ProjectError> {
    let dir = home.projects_dir();
    let entries = match fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(io_err(&dir)(err)),
    };
    let mut out = Vec::new();
    for entry in entries {
        let entry = entry.map_err(io_err(&dir))?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if !entry.path().is_dir() || !is_uuid(&name) {
            continue;
        }
        let meta = read_meta(&home.project(&name)).ok().flatten();
        out.push((name, meta));
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}

pub fn list_projects(home: &Home) -> Result<Vec<ProjectEntry>, ProjectError> {
    let mut rows: Vec<ProjectEntry> = project_dirs(home)?
        .into_iter()
        .filter_map(|(id, meta)| {
            meta.map(|meta| ProjectEntry {
                id,
                path: meta.path,
            })
        })
        .collect();
    rows.sort_by(|a, b| a.path.cmp(&b.path).then_with(|| a.id.cmp(&b.id)));
    Ok(rows)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pruned {
    pub id: String,
    pub path: Option<PathBuf>,
    pub reason: String,
}

pub fn prune_projects(home: &Home) -> Result<Vec<Pruned>, ProjectError> {
    let mut pruned = Vec::new();
    for (id, meta) in project_dirs(home)? {
        let reason = match &meta {
            None => Some("no readable meta.json".to_owned()),
            Some(meta) if !meta.git_common_dir.is_dir() => Some(format!(
                "recorded repo {} no longer exists",
                meta.path.display()
            )),
            Some(meta)
                if crate::config::declared_project_id(&meta.path).as_deref() == Some(&id) =>
            {
                None
            }
            Some(meta) => match read_stored_id(&meta.git_common_dir) {
                Ok(Some(stored)) if stored == id => None,
                Ok(Some(stored)) => Some(format!(
                    "recorded repo {} now carries id {stored}",
                    meta.path.display()
                )),
                Ok(None) => Some(format!(
                    "recorded repo {} no longer carries a project id",
                    meta.path.display()
                )),
                Err(err) => Some(format!("recorded repo unreadable: {err}")),
            },
        };
        let Some(reason) = reason else { continue };
        let dir = home.project(&id);
        fs::remove_dir_all(dir.root()).map_err(io_err(dir.root()))?;
        pruned.push(Pruned {
            id,
            path: meta.map(|m| m.path),
            reason,
        });
    }
    Ok(pruned)
}

pub fn relink_project(
    home: &Home,
    dir: &Path,
    target: Option<&str>,
) -> Result<Project, ProjectError> {
    let common_dir = git_common_dir(dir)?;
    let path = main_worktree(&common_dir)?;
    let id = match target {
        Some(target) => relink_target_id(home, target)?,
        None => {
            let matches: Vec<String> = project_dirs(home)?
                .into_iter()
                .filter(|(_, meta)| meta.as_ref().is_some_and(|m| m.path == path))
                .map(|(id, _)| id)
                .collect();
            match matches.as_slice() {
                [only] => only.clone(),
                [] => {
                    return Err(ProjectError::Invalid(format!(
                        "no project records {} as its path; pass the project dir to relink to \
                         (see `fw project ls`)",
                        path.display()
                    )));
                }
                many => {
                    return Err(ProjectError::Invalid(format!(
                        "{} projects record {} as their path ({}); pass the one to relink to",
                        many.len(),
                        path.display(),
                        many.join(", ")
                    )));
                }
            }
        }
    };
    write_stored_id(&common_dir, &id)?;
    let paths = home.project(&id);
    let now = now_stamp();
    let remote = origin_url(&common_dir);
    let meta = match read_meta(&paths)? {
        Some(mut meta) => {
            meta.id.clone_from(&id);
            meta.path = path;
            meta.git_common_dir = common_dir;
            meta.remote = remote;
            meta.last_seen = now;
            meta
        }
        None => ProjectMeta {
            id: id.clone(),
            path,
            git_common_dir: common_dir,
            remote,
            first_seen: now.clone(),
            last_seen: now,
        },
    };
    write_meta(&paths, &meta)?;
    Ok(Project { id, paths, meta })
}

fn relink_target_id(home: &Home, target: &str) -> Result<String, ProjectError> {
    let as_path = Path::new(target);
    if as_path.is_dir() {
        let canonical = as_path.canonicalize().map_err(io_err(as_path))?;
        let name = canonical
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        if !is_uuid(&name) {
            return Err(ProjectError::Invalid(format!(
                "{} is not a project dir (its name must be the project id; see `fw project ls`)",
                canonical.display()
            )));
        }
        let expected = home.projects_dir().canonicalize().ok();
        if expected.as_deref() != canonical.parent() {
            return Err(ProjectError::Invalid(format!(
                "{} is not under {}",
                canonical.display(),
                home.projects_dir().display()
            )));
        }
        return Ok(uuid::Uuid::parse_str(&name)
            .map(|u| u.hyphenated().to_string())
            .unwrap_or(name));
    }
    if is_uuid(target) {
        let id = uuid::Uuid::parse_str(target)
            .map(|u| u.hyphenated().to_string())
            .unwrap_or_else(|_| target.to_owned());
        if home.project(&id).root().is_dir() {
            return Ok(id);
        }
    }
    Err(ProjectError::Invalid(format!(
        "no project dir at {target} (see `fw project ls`)"
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn run_git(dir: &Path, args: &[&str]) {
        let status = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?}");
    }

    fn init_repo(dir: &Path) {
        fs::create_dir_all(dir).unwrap();
        run_git(dir, &["init", "-q"]);
        run_git(dir, &["config", "user.email", "t@example.com"]);
        run_git(dir, &["config", "user.name", "t"]);
        fs::write(dir.join("README"), "x").unwrap();
        run_git(dir, &["add", "README"]);
        run_git(dir, &["commit", "-q", "-m", "init"]);
    }

    fn stored(dir: &Path) -> Option<String> {
        read_stored_id(&git_common_dir(dir).unwrap()).unwrap()
    }

    fn project_count(home: &Home) -> usize {
        fs::read_dir(home.projects_dir()).map_or(0, Iterator::count)
    }

    #[test]
    fn home_rule_prefers_the_env_then_home() {
        let cwd = Path::new("/work");
        assert_eq!(
            home_from(Some("/x/fw"), Some("/home/u"), cwd),
            Some(PathBuf::from("/x/fw"))
        );
        assert_eq!(
            home_from(Some("rel"), Some("/home/u"), cwd),
            Some(PathBuf::from("/work/rel"))
        );
        assert_eq!(
            home_from(Some(""), Some("/home/u"), cwd),
            Some(PathBuf::from("/home/u/.flywheel"))
        );
        assert_eq!(
            home_from(None, Some("/home/u"), cwd),
            Some(PathBuf::from("/home/u/.flywheel"))
        );
        assert_eq!(home_from(None, None, cwd), None);
        assert_eq!(home_from(None, Some(""), cwd), None);
    }

    #[test]
    fn layout_paths_are_fixed_under_the_home() {
        let home = Home::at("/h");
        assert_eq!(home.config_file(), Path::new("/h/config.toml"));
        assert_eq!(home.trust_file(), Path::new("/h/trust.json"));
        assert_eq!(home.hub_dir(), Path::new("/h/hub"));
        assert_eq!(home.self_update_dir(), Path::new("/h/self-update"));
        assert_eq!(home.self_update_lock(), Path::new("/h/self-update/lock"));
        assert_eq!(
            home.self_update_previous_dir(),
            Path::new("/h/self-update/previous")
        );
        assert_eq!(
            home.self_update_state(),
            Path::new("/h/self-update/state.json")
        );
        let p = home.project("abc");
        assert_eq!(p.root(), Path::new("/h/projects/abc"));
        assert_eq!(p.meta(), Path::new("/h/projects/abc/meta.json"));
        assert_eq!(p.config(), Path::new("/h/projects/abc/config.toml"));
        assert_eq!(p.db(), Path::new("/h/projects/abc/flywheel.sqlite"));
        assert_eq!(p.specs(), Path::new("/h/projects/abc/specs"));
        assert_eq!(p.tasks(), Path::new("/h/projects/abc/tasks"));
        assert_eq!(p.transcripts(), Path::new("/h/projects/abc/transcripts"));
        assert_eq!(p.worktrees(), Path::new("/h/projects/abc/worktrees"));
        assert_eq!(p.held_out(), Path::new("/h/projects/abc/held-out"));
        assert_eq!(p.logs(), Path::new("/h/projects/abc/logs"));
    }

    #[test]
    fn a_fresh_repo_mints_a_uuid_and_records_meta() {
        let tmp = TempDir::new().unwrap();
        let home = Home::at(tmp.path().join("home"));
        let repo = tmp.path().join("repo");
        init_repo(&repo);
        let project = resolve_project(&home, &repo.join(".")).unwrap();
        let parsed = uuid::Uuid::parse_str(&project.id).unwrap();
        assert_eq!(parsed.get_version_num(), 4);
        assert_eq!(project.id, project.id.to_lowercase());
        assert_eq!(stored(&repo).as_deref(), Some(project.id.as_str()));
        let meta = read_meta(&home.project(&project.id)).unwrap().unwrap();
        assert_eq!(meta.path, repo.canonicalize().unwrap());
        assert_eq!(
            meta.git_common_dir,
            repo.join(".git").canonicalize().unwrap()
        );
        assert_eq!(meta.remote, None);
        let entries: Vec<_> = fs::read_dir(&repo)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(entries.len(), 2, "{entries:?}");
        fs::create_dir_all(repo.join("sub")).unwrap();
        let again = resolve_project(&home, &repo.join("sub")).unwrap();
        assert_eq!(again.id, project.id);
        assert_eq!(again.meta.first_seen, meta.first_seen);
        assert_eq!(project_count(&home), 1);
    }

    #[test]
    fn records_the_origin_remote() {
        let tmp = TempDir::new().unwrap();
        let home = Home::at(tmp.path().join("home"));
        let repo = tmp.path().join("repo");
        init_repo(&repo);
        run_git(
            &repo,
            &["remote", "add", "origin", "https://example.com/r.git"],
        );
        let project = resolve_project(&home, &repo).unwrap();
        assert_eq!(
            project.meta.remote.as_deref(),
            Some("https://example.com/r.git")
        );
    }

    #[test]
    fn a_linked_worktree_shares_the_project() {
        let tmp = TempDir::new().unwrap();
        let home = Home::at(tmp.path().join("home"));
        let repo = tmp.path().join("repo");
        init_repo(&repo);
        let main = resolve_project(&home, &repo).unwrap();
        let linked = tmp.path().join("linked");
        run_git(
            &repo,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "side",
                linked.to_str().unwrap(),
            ],
        );
        let other = resolve_project(&home, &linked).unwrap();
        assert_eq!(other.id, main.id);
        assert_eq!(other.meta.path, repo.canonicalize().unwrap());
        assert_eq!(project_count(&home), 1);
    }

    #[test]
    fn a_moved_repo_keeps_its_id_and_meta_follows() {
        let tmp = TempDir::new().unwrap();
        let home = Home::at(tmp.path().join("home"));
        let repo = tmp.path().join("repo");
        init_repo(&repo);
        let before = resolve_project(&home, &repo).unwrap();
        let moved = tmp.path().join("moved");
        fs::rename(&repo, &moved).unwrap();
        let after = resolve_project(&home, &moved).unwrap();
        assert_eq!(after.id, before.id);
        assert_eq!(after.meta.path, moved.canonicalize().unwrap());
        let meta = read_meta(&home.project(&before.id)).unwrap().unwrap();
        assert_eq!(meta.path, moved.canonicalize().unwrap());
        assert_eq!(project_count(&home), 1);
    }

    #[test]
    fn a_copy_mints_a_new_id_and_leaves_the_original() {
        let tmp = TempDir::new().unwrap();
        let home = Home::at(tmp.path().join("home"));
        let repo = tmp.path().join("repo");
        init_repo(&repo);
        let original = resolve_project(&home, &repo).unwrap();
        let copy = tmp.path().join("copy");
        let status = Command::new("cp")
            .arg("-a")
            .arg(&repo)
            .arg(&copy)
            .status()
            .unwrap();
        assert!(status.success());
        let copied = resolve_project(&home, &copy).unwrap();
        assert_ne!(copied.id, original.id);
        assert_eq!(stored(&copy).as_deref(), Some(copied.id.as_str()));
        assert_eq!(stored(&repo).as_deref(), Some(original.id.as_str()));
        assert_eq!(copied.meta.path, copy.canonicalize().unwrap());
        let meta = read_meta(&home.project(&original.id)).unwrap().unwrap();
        assert_eq!(meta.path, repo.canonicalize().unwrap());
        assert_eq!(project_count(&home), 2);
        assert_eq!(resolve_project(&home, &repo).unwrap().id, original.id);
    }

    #[test]
    fn a_non_git_dir_is_refused_naming_git() {
        let tmp = TempDir::new().unwrap();
        let home = Home::at(tmp.path().join("home"));
        let bare = tmp.path().join("plain");
        fs::create_dir_all(&bare).unwrap();
        let err = resolve_project(&home, &bare).unwrap_err();
        assert!(matches!(err, ProjectError::NotAGitRepo { .. }));
        assert!(err.to_string().contains("git"), "{err}");
        assert!(!home.root().exists());
    }

    #[test]
    fn a_malformed_stored_id_is_refused() {
        let tmp = TempDir::new().unwrap();
        let home = Home::at(tmp.path().join("home"));
        let repo = tmp.path().join("repo");
        init_repo(&repo);
        run_git(&repo, &["config", PROJECT_ID_KEY, "not-a-uuid"]);
        let err = resolve_project(&home, &repo).unwrap_err();
        assert!(matches!(err, ProjectError::MalformedId { .. }), "{err}");
    }

    #[test]
    fn list_prune_and_relink() {
        let tmp = TempDir::new().unwrap();
        let home = Home::at(tmp.path().join("home"));
        let keep = tmp.path().join("keep");
        let gone = tmp.path().join("gone");
        init_repo(&keep);
        init_repo(&gone);
        let kept = resolve_project(&home, &keep).unwrap();
        let lost = resolve_project(&home, &gone).unwrap();
        let rows = list_projects(&home).unwrap();
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().any(|r| r.id == kept.id));

        run_git(&keep, &["config", "--unset", PROJECT_ID_KEY]);
        let relinked = relink_project(&home, &keep, None).unwrap();
        assert_eq!(relinked.id, kept.id);
        assert_eq!(stored(&keep).as_deref(), Some(kept.id.as_str()));

        fs::remove_dir_all(&gone).unwrap();
        let pruned = prune_projects(&home).unwrap();
        assert_eq!(pruned.len(), 1);
        assert_eq!(pruned[0].id, lost.id);
        assert!(!home.project(&lost.id).root().exists());
        assert!(home.project(&kept.id).root().exists());

        let other = tmp.path().join("other");
        init_repo(&other);
        let target = home.project(&kept.id).root().display().to_string();
        assert_eq!(
            relink_project(&home, &other, Some(&target)).unwrap().id,
            kept.id
        );
        assert_eq!(stored(&other).as_deref(), Some(kept.id.as_str()));
        assert!(relink_project(&home, &other, Some("nope")).is_err());
        assert_eq!(
            relink_project(&home, &keep, Some(&kept.id)).unwrap().id,
            kept.id
        );
    }
}

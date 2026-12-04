//! The living map (vision M6, see [`crate::map`]): a repo's components and
//! imports at its main checkout's HEAD, with the work in flight bound to
//! the components it changed. Work is every agent session whose directory
//! is in the repo (its own worktree, or the main checkout): the files it
//! changed against its base (committed or not) name its boxes, and its
//! stage is witnessed, never claimed: `claimed` (no change yet),
//! `changing` (uncommitted only), `committed`, `reviewed` (a passing review
//! covers every commit ahead).

use super::{Hub, HubError};
use crate::map::{self, Component, Drift, Edge, Model};
use crate::state::SessionState;
use serde::Serialize;
use std::collections::{BTreeMap, HashMap};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

/// A blob larger than this is placed but not read (lines 0, no imports).
const MAX_BLOB: u64 = 1024 * 1024;

/// A component and the work on it.
#[derive(Debug, Clone, Serialize)]
pub struct MapComponent {
    #[serde(flatten)]
    pub component: Component,
    /// The most advanced work on it (`on-main` when none).
    pub stage: &'static str,
    /// Sessions working on it, the most advanced first.
    pub work: Vec<String>,
}

/// One session's work, bound to the map.
#[derive(Debug, Clone, Serialize)]
pub struct MapWork {
    pub session: String,
    pub name: String,
    /// Its state: working, asking, blocked, failed, done, idle, ended.
    pub state: String,
    pub stage: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub doing: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    /// The components it changed (none yet: `claimed`).
    pub components: Vec<String>,
    pub files: Vec<String>,
    /// It shares its checkout (no worktree of its own) with another
    /// session: its changes are the checkout's, not shown to be its own,
    /// so they never make a component contested.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub shared: bool,
    /// What its commits did to the structure (worktree sessions with
    /// commits): imports added, cycles made.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub drift: Option<Drift>,
}

/// The map of one repo.
#[derive(Debug, Clone, Serialize)]
pub struct MapView {
    /// The main checkout.
    pub repo: PathBuf,
    /// The commit the structure was read at.
    pub head: String,
    pub components: Vec<MapComponent>,
    pub edges: Vec<Edge>,
    /// Import cycles between components.
    pub cycles: Vec<Vec<String>>,
    pub work: Vec<MapWork>,
    /// Components two or more sessions are changing at once.
    pub contested: Vec<Contested>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Contested {
    pub component: String,
    pub sessions: Vec<String>,
}

/// The stages, least advanced first.
pub const STAGES: [&str; 5] = ["on-main", "claimed", "changing", "committed", "reviewed"];

fn invalid(message: impl Into<String>) -> HubError {
    HubError::State(crate::state::StateError::Invalid(message.into()))
}

fn rank(stage: &str) -> usize {
    STAGES.iter().position(|s| *s == stage).unwrap_or(0)
}

/// The last model derived per common git dir, with its commit.
type ModelCache = Mutex<HashMap<PathBuf, (String, Arc<Model>)>>;

fn cache() -> &'static ModelCache {
    static CACHE: OnceLock<ModelCache> = OnceLock::new();
    CACHE.get_or_init(Default::default)
}

impl Hub {
    /// The map of a workspace folder's repo (`folder`: its index, default
    /// the first). Blocking: runs git.
    pub fn map(&self, workspace: &str, folder: Option<usize>) -> Result<MapView, HubError> {
        let workspace = self.workspace(workspace)?;
        let folder = workspace
            .folders
            .get(folder.unwrap_or(0))
            .ok_or_else(|| invalid("no such folder in the workspace"))?;
        let (repo, bare) = crate::git::main_worktree(&folder.path).map_err(invalid)?;
        if bare {
            return Err(invalid(format!(
                "{} is a bare repository: no tree to map",
                repo.display()
            )));
        }
        let common = crate::git::common_dir(&repo).map_err(invalid)?;
        let head = crate::git::commit_id(&repo, "HEAD").map_err(invalid)?;
        let model = model_at(&common, &repo, &head).map_err(invalid)?;
        let work = self.map_work(&common, &model);
        Ok(view(repo, head, &model, work))
    }

    /// Every agent session in the repo whose common git dir is `common`,
    /// with what it changed.
    fn map_work(&self, common: &Path, model: &Model) -> Vec<MapWork> {
        let members: HashMap<String, crate::workstreams::Member> = self
            .workstreams()
            .into_iter()
            .flat_map(|w| std::iter::once(w.lead).chain(w.members))
            .map(|m| (m.id.clone(), m))
            .collect();
        let mut out = Vec::new();
        let mut dirs: Vec<(PathBuf, bool)> = Vec::new();
        for view in self.sessions(None) {
            let record = &view.record;
            if !record.runs_agent() || matches!(record.state, SessionState::Exited { .. }) {
                continue;
            }
            let dir = record
                .worktree
                .as_ref()
                .map_or(record.cwd.clone(), |w| w.path.clone());
            if crate::git::common_dir(&dir).ok().as_deref() != Some(common) {
                continue;
            }
            let Some(member) = members.get(&record.id) else {
                continue;
            };
            let base = record.worktree.as_ref().map(|w| w.base.as_str());
            let files = changed_files(&dir, base);
            let top = git_text(&dir, &["rev-parse", "--show-toplevel"])
                .map_or_else(|| dir.clone(), |t| PathBuf::from(t.trim()));
            dirs.push((top, record.worktree.is_some()));
            let stage = match member.step() {
                "reviewed" => "reviewed",
                "committed" => "committed",
                _ if !files.is_empty() => "changing",
                _ => "claimed",
            };
            let drift = base
                .and_then(|base| drift_of(&dir, base, "HEAD").ok())
                .filter(|d| !d.is_empty());
            out.push(MapWork {
                session: record.id.clone(),
                name: record.name.clone(),
                state: member.state.clone(),
                stage,
                doing: member.doing.clone(),
                branch: member.branch.clone(),
                components: map::components_of(model, &files),
                files,
                shared: false,
                drift,
            });
        }
        for (i, item) in out.iter_mut().enumerate() {
            let (top, own) = &dirs[i];
            item.shared = !own && dirs.iter().filter(|(d, _)| d == top).count() > 1;
        }
        out.sort_by(|a, b| rank(b.stage).cmp(&rank(a.stage)).then(a.name.cmp(&b.name)));
        out
    }
}

/// Fold a model and the work on it into the view.
fn view(repo: PathBuf, head: String, model: &Model, work: Vec<MapWork>) -> MapView {
    let mut on: BTreeMap<&str, Vec<&MapWork>> = BTreeMap::new();
    for item in &work {
        for component in &item.components {
            on.entry(component.as_str()).or_default().push(item);
        }
    }
    let mut components: Vec<MapComponent> = model
        .components
        .iter()
        .map(|c| {
            let here = on.get(c.id.as_str()).cloned().unwrap_or_default();
            MapComponent {
                component: c.clone(),
                stage: here.first().map_or("on-main", |w| w.stage),
                work: here.iter().map(|w| w.session.clone()).collect(),
            }
        })
        .collect();
    // A component only the work has (a new module): placed by its path.
    for (id, here) in &on {
        if components.iter().any(|c| c.component.id == *id) {
            continue;
        }
        let (layer, name) = id.split_once('/').unwrap_or((id, id));
        components.push(MapComponent {
            component: Component {
                id: (*id).to_owned(),
                layer: layer.to_owned(),
                name: name.to_owned(),
                files: 0,
                lines: 0,
            },
            stage: here.first().map_or("on-main", |w| w.stage),
            work: here.iter().map(|w| w.session.clone()).collect(),
        });
    }
    components.sort_by(|a, b| {
        a.component
            .layer
            .cmp(&b.component.layer)
            .then(a.component.name.cmp(&b.component.name))
    });
    let contested = on
        .iter()
        .filter(|(_, here)| {
            here.iter()
                .filter(|w| w.stage != "claimed" && !w.shared)
                .count()
                > 1
        })
        .map(|(id, here)| Contested {
            component: (*id).to_owned(),
            sessions: here.iter().map(|w| w.session.clone()).collect(),
        })
        .collect();
    MapView {
        repo,
        head,
        components,
        edges: model.edges.clone(),
        cycles: model.cycles.clone(),
        work,
        contested,
    }
}

/// The files a session in `dir` changed: committed since `base` (its
/// worktree's), staged, unstaged, and untracked.
fn changed_files(dir: &Path, base: Option<&str>) -> Vec<String> {
    let mut files: Vec<String> = Vec::new();
    let mut add = |out: Option<String>| {
        for path in out.unwrap_or_default().split('\0') {
            if !path.is_empty() && !files.iter().any(|f| f == path) {
                files.push(path.to_owned());
            }
        }
    };
    // Repo-relative and unquoted (`-z`), wherever in the tree `dir` is.
    if let Some(base) = base {
        add(git_text(
            dir,
            &["diff", "--name-only", "-z", &format!("{base}...HEAD")],
        ));
    }
    add(git_text(dir, &["diff", "--name-only", "-z", "HEAD"]));
    add(git_text(
        dir,
        &[
            "ls-files",
            "--others",
            "--exclude-standard",
            "--full-name",
            "-z",
        ],
    ));
    files
}

fn git_text(dir: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// What `head` (in `dir`'s repo) did to the structure since it left
/// `base`: the model at their merge base against the model at `head`.
/// Cached by the two commits.
pub fn drift_of(dir: &Path, base: &str, head: &str) -> Result<Drift, String> {
    static CACHE: OnceLock<Mutex<HashMap<(String, String), Drift>>> = OnceLock::new();
    let rev = |r: &str| {
        git_text(
            dir,
            &[
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("{r}^{{commit}}"),
            ],
        )
        .map(|t| t.trim().to_owned())
        .filter(|t| !t.is_empty())
        .ok_or_else(|| format!("no commit {r}"))
    };
    let tip = rev(head)?;
    let fork = git_text(dir, &["merge-base", base, &tip])
        .map(|t| t.trim().to_owned())
        .filter(|t| !t.is_empty())
        .map_or_else(|| rev(base), Ok)?;
    let key = (fork.clone(), tip.clone());
    let cache = CACHE.get_or_init(Default::default);
    if let Some(hit) = cache
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(&key)
    {
        return Ok(hit.clone());
    }
    let drift = if fork == tip {
        Drift::default()
    } else {
        let mut blobs = BlobCache::default();
        let before = map::derive(&read_tree(dir, &fork, &mut blobs)?);
        let after = map::derive(&read_tree(dir, &tip, &mut blobs)?);
        map::diff(&before, &after)
    };
    let mut cache = cache.lock().unwrap_or_else(PoisonError::into_inner);
    if cache.len() >= 256 {
        cache.clear();
    }
    cache.insert(key, drift.clone());
    Ok(drift)
}

/// The model of `repo` at `commit`, derived once per commit.
fn model_at(common: &Path, repo: &Path, commit: &str) -> Result<Arc<Model>, String> {
    if let Some((at, model)) = cache()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(common)
        && at == commit
    {
        return Ok(Arc::clone(model));
    }
    let mut blobs = BlobCache::default();
    let model = Arc::new(map::derive(&read_tree(repo, commit, &mut blobs)?));
    cache()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(
            common.to_path_buf(),
            (commit.to_owned(), Arc::clone(&model)),
        );
    Ok(model)
}

/// Blob texts already read, by object id (a replay reads each once).
#[derive(Default)]
pub struct BlobCache {
    texts: HashMap<String, Option<String>>,
}

/// Every tracked path at `commit` and its text (`None`: binary or too
/// large).
pub fn read_tree(
    repo: &Path,
    commit: &str,
    blobs: &mut BlobCache,
) -> Result<Vec<(String, Option<String>)>, String> {
    let listing = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["ls-tree", "-r", "-l", "-z", commit])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("cannot run git: {e}"))?;
    if !listing.status.success() {
        return Err(format!(
            "git ls-tree {commit}: {}",
            String::from_utf8_lossy(&listing.stderr).trim()
        ));
    }
    // `<mode> blob <sha> <size>\t<path>`, NUL-separated.
    let mut entries: Vec<(String, String, u64)> = Vec::new();
    for record in listing.stdout.split(|b| *b == 0) {
        let record = String::from_utf8_lossy(record);
        let Some((meta, path)) = record.split_once('\t') else {
            continue;
        };
        let parts: Vec<&str> = meta.split_whitespace().collect();
        if parts.len() < 4 || !matches!(parts[1], "blob" | "commit") {
            continue;
        }
        // A submodule (`commit`) is placed, never read.
        let size = if parts[1] == "commit" {
            u64::MAX
        } else {
            parts[3].parse().unwrap_or(u64::MAX)
        };
        entries.push((path.to_owned(), parts[2].to_owned(), size));
    }
    let wanted: Vec<String> = entries
        .iter()
        .filter(|(_, sha, size)| *size <= MAX_BLOB && !blobs.texts.contains_key(sha))
        .map(|(_, sha, _)| sha.clone())
        .collect();
    for (sha, text) in cat_blobs(repo, &wanted)? {
        blobs.texts.insert(sha, text);
    }
    Ok(entries
        .into_iter()
        .map(|(path, sha, _)| {
            let text = blobs.texts.get(&sha).cloned().flatten();
            (path, text)
        })
        .collect())
}

/// `git cat-file --batch` over `shas`: each one's text, `None` when it is
/// not UTF-8.
fn cat_blobs(repo: &Path, shas: &[String]) -> Result<Vec<(String, Option<String>)>, String> {
    if shas.is_empty() {
        return Ok(Vec::new());
    }
    let mut child = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["cat-file", "--batch"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("cannot run git: {e}"))?;
    let mut stdin = child.stdin.take().expect("piped");
    let request: String = shas.iter().map(|s| format!("{s}\n")).collect();
    let writer = std::thread::spawn(move || {
        let _ = stdin.write_all(request.as_bytes());
    });
    let mut reader = BufReader::new(child.stdout.take().expect("piped"));
    let read = read_batch(&mut reader, shas);
    if read.is_err() {
        let _ = child.kill();
    }
    // Reaped and joined either way: a failed read leaves no git behind.
    drop(reader);
    let _ = child.wait();
    let _ = writer.join();
    read
}

/// The bodies `git cat-file --batch` prints for `shas`, in order.
fn read_batch(
    reader: &mut impl BufRead,
    shas: &[String],
) -> Result<Vec<(String, Option<String>)>, String> {
    let mut out = Vec::with_capacity(shas.len());
    let mut header = String::new();
    for sha in shas {
        header.clear();
        if reader.read_line(&mut header).map_err(|e| e.to_string())? == 0 {
            break;
        }
        let parts: Vec<&str> = header.split_whitespace().collect();
        if parts.get(1) == Some(&"missing") || parts.len() < 3 {
            out.push((sha.clone(), None));
            continue;
        }
        let size: usize = parts[2]
            .parse()
            .map_err(|_| "bad cat-file header".to_owned())?;
        let mut body = vec![0u8; size + 1];
        reader.read_exact(&mut body).map_err(|e| e.to_string())?;
        body.pop();
        out.push((sha.clone(), String::from_utf8(body).ok()));
    }
    Ok(out)
}

/// One commit of a replay.
#[derive(Debug, Clone, Serialize)]
pub struct ReplayStep {
    pub commit: String,
    pub subject: String,
    pub components: usize,
    pub edges: usize,
    /// Components and edges that appeared or went away with it.
    pub added: Vec<String>,
    pub removed: Vec<String>,
    /// Paths it changed that the model did not place (empty unless the
    /// reader drops a tracked path: every one has a component).
    pub unplaced: Vec<String>,
    pub millis: u64,
}

/// Derive the map at each of the last `count` commits of `repo`'s HEAD
/// (oldest first): what changed structurally, and that every path each
/// commit changed is on the map.
pub fn replay(repo: &Path, count: usize) -> Result<Vec<ReplayStep>, String> {
    let list = git_text(
        repo,
        &[
            "rev-list",
            "--no-merges",
            "--reverse",
            &format!("-{count}"),
            "HEAD",
        ],
    )
    .ok_or("git rev-list failed")?;
    let mut blobs = BlobCache::default();
    let mut before: Option<Model> = None;
    let mut steps = Vec::new();
    for commit in list.lines() {
        let started = std::time::Instant::now();
        let model = map::derive(&read_tree(repo, commit, &mut blobs)?);
        let changed = git_text(
            repo,
            &[
                "diff-tree",
                "--no-commit-id",
                "-r",
                "--name-only",
                "-z",
                "--root",
                commit,
            ],
        )
        .unwrap_or_default();
        let deleted = git_text(
            repo,
            &[
                "diff-tree",
                "--no-commit-id",
                "-r",
                "--name-only",
                "-z",
                "--diff-filter=D",
                "--root",
                commit,
            ],
        )
        .unwrap_or_default();
        let unplaced: Vec<String> = changed
            .split('\0')
            .filter(|p| !p.is_empty() && !deleted.split('\0').any(|d| d == *p))
            .filter(|p| !model.files.contains_key(*p))
            .map(str::to_owned)
            .collect();
        let keys = |m: &Model| -> Vec<String> {
            m.components
                .iter()
                .map(|c| c.id.clone())
                .chain(m.edges.iter().map(|e| format!("{} -> {}", e.from, e.to)))
                .collect()
        };
        let now = keys(&model);
        let (added, removed) = match &before {
            Some(prev) => {
                let was = keys(prev);
                (
                    now.iter().filter(|k| !was.contains(k)).cloned().collect(),
                    was.iter().filter(|k| !now.contains(k)).cloned().collect(),
                )
            }
            None => (Vec::new(), Vec::new()),
        };
        steps.push(ReplayStep {
            commit: commit.chars().take(10).collect(),
            subject: git_text(repo, &["log", "-1", "--format=%s", commit])
                .unwrap_or_default()
                .trim()
                .to_owned(),
            components: model.components.len(),
            edges: model.edges.len(),
            added,
            removed,
            unplaced,
            millis: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
        });
        before = Some(model);
    }
    Ok(steps)
}

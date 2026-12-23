use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::git;
use crate::store::{EvalStore, EvalStoreError, SetRow};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Source {
    Landed,
    HardParked,
    HardRetried,
    HardFailed,
    DontAct,
    Session,
}

impl Source {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Landed => "landed",
            Self::HardParked => "hard-parked",
            Self::HardRetried => "hard-retried",
            Self::HardFailed => "hard-failed",
            Self::DontAct => "dont-act",
            Self::Session => "session",
        }
    }

    pub fn is_hard(self) -> bool {
        matches!(
            self,
            Self::HardParked | Self::HardRetried | Self::HardFailed
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Tier {
    #[default]
    Uncalibrated,
    Frontier,
    Discriminating,
    Regression,
}

impl Tier {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Uncalibrated => "uncalibrated",
            Self::Frontier => "frontier",
            Self::Discriminating => "discriminating",
            Self::Regression => "regression",
        }
    }

    pub fn of(passes: u32, trials: u32) -> Self {
        match (passes, trials) {
            (_, 0) => Self::Uncalibrated,
            (0, _) => Self::Frontier,
            (p, n) if p >= n => Self::Regression,
            _ => Self::Discriminating,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Split {
    #[default]
    Dev,
    Val,
    Test,
}

impl Split {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Dev => "dev",
            Self::Val => "val",
            Self::Test => "test",
        }
    }

    pub fn parse(s: &str) -> Result<Self, String> {
        match s {
            "dev" => Ok(Self::Dev),
            "val" => Ok(Self::Val),
            "test" => Ok(Self::Test),
            other => Err(format!("split {other:?}: dev, val, or test")),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TaskKind {
    #[default]
    Build,
    DontAct,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Provenance {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_task: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SetTask {
    pub id: String,
    pub source: Source,
    #[serde(default)]
    pub tier: Tier,
    #[serde(default)]
    pub split: Split,
    #[serde(default)]
    pub kind: TaskKind,
    pub base: String,
    pub reference: String,
    #[serde(default)]
    pub files_digest: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parallel_safe: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prior_cost_usd: Option<f64>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub prior_cost_estimated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oracle_secs: Option<f64>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub prerequisites: BTreeMap<String, String>,
    #[serde(default)]
    pub provenance: Provenance,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SetManifest {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<u32>,
    pub project_id: String,
    pub repo: PathBuf,
    pub created_at: DateTime<Utc>,
    pub tasks: Vec<SetTask>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hash: Option<String>,
}

impl SetManifest {
    pub fn task(&self, id: &str) -> Option<&SetTask> {
        self.tasks.iter().find(|t| t.id == id)
    }

    pub fn label(&self) -> String {
        match self.version {
            Some(v) => format!("{}@v{v}", self.name),
            None => format!("{}@draft", self.name),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProofCheck {
    pub name: String,
    pub passed: bool,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Proof {
    pub task_id: String,
    pub passed: bool,
    pub files_digest: String,
    pub base: String,
    pub reference: String,
    pub parallel_safe: bool,
    pub oracle_secs: f64,
    pub checks: Vec<ProofCheck>,
    pub at: DateTime<Utc>,
}

#[derive(Debug, thiserror::Error)]
pub enum SetError {
    #[error("{0}")]
    Invalid(String),
    #[error("{path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error(transparent)]
    Git(#[from] git::GitError),
    #[error(transparent)]
    Store(#[from] EvalStoreError),
}

pub(crate) fn io(path: &Path) -> impl FnOnce(std::io::Error) -> SetError + '_ {
    move |source| SetError::Io {
        path: path.to_owned(),
        source,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SetRef {
    pub name: String,
    pub version: Option<VersionRef>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VersionRef {
    Draft,
    V(u32),
}

impl SetRef {
    pub fn parse(raw: &str) -> Result<Self, String> {
        let (name, version) = match raw.split_once('@') {
            None => (raw, None),
            Some((name, "draft")) => (name, Some(VersionRef::Draft)),
            Some((name, v)) => {
                let n = v
                    .strip_prefix('v')
                    .and_then(|n| n.parse::<u32>().ok())
                    .filter(|n| *n > 0)
                    .ok_or_else(|| format!("set {raw:?}: version is vN or draft"))?;
                (name, Some(VersionRef::V(n)))
            }
        };
        validate_name(name)?;
        Ok(Self {
            name: name.to_owned(),
            version,
        })
    }
}

impl fmt::Display for SetRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.version {
            None => write!(f, "{}", self.name),
            Some(VersionRef::Draft) => write!(f, "{}@draft", self.name),
            Some(VersionRef::V(n)) => write!(f, "{}@v{n}", self.name),
        }
    }
}

pub fn validate_name(name: &str) -> Result<(), String> {
    let ok = !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"._-".contains(&b))
        && !name.contains("..");
    if ok {
        Ok(())
    } else {
        Err(format!(
            "name {name:?}: lowercase letters, digits, '.', '_', '-'; at most 64"
        ))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetDir {
    root: PathBuf,
}

impl SetDir {
    pub fn at(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn draft(evals: &Path, name: &str) -> Self {
        Self::at(evals.join("sets").join(name).join("draft"))
    }

    pub fn frozen(evals: &Path, name: &str, version: u32) -> Self {
        Self::at(evals.join("sets").join(name).join(format!("v{version}")))
    }

    pub fn root(&self) -> &Path {
        &self.root
    }
    pub fn manifest(&self) -> PathBuf {
        self.root.join("set.json")
    }
    pub fn task_file(&self, id: &str) -> PathBuf {
        self.root.join("tasks").join(format!("{id}.json"))
    }
    pub fn oracle_dir(&self, id: &str) -> PathBuf {
        self.root.join("oracles").join(id)
    }
    pub fn registration(&self, id: &str) -> PathBuf {
        self.oracle_dir(id).join("registration.json")
    }
    pub fn spec_dir(&self, id: &str) -> PathBuf {
        self.root.join("specs").join(id)
    }
    pub fn proof_file(&self, id: &str) -> PathBuf {
        self.root.join("proofs").join(format!("{id}.json"))
    }

    pub fn load(&self) -> Result<SetManifest, SetError> {
        let path = self.manifest();
        let text = std::fs::read_to_string(&path).map_err(io(&path))?;
        serde_json::from_str(&text)
            .map_err(|e| SetError::Invalid(format!("{}: {e}", path.display())))
    }

    pub fn save(&self, manifest: &SetManifest) -> Result<(), SetError> {
        write_json(&self.manifest(), manifest)
    }

    pub fn proof(&self, id: &str) -> Result<Option<Proof>, SetError> {
        let path = self.proof_file(id);
        match std::fs::read_to_string(&path) {
            Ok(text) => serde_json::from_str(&text)
                .map(Some)
                .map_err(|e| SetError::Invalid(format!("{}: {e}", path.display()))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(io(&path)(e)),
        }
    }

    pub fn save_proof(&self, proof: &Proof) -> Result<(), SetError> {
        write_json(&self.proof_file(&proof.task_id), proof)
    }
}

pub fn write_json(path: &Path, value: &impl Serialize) -> Result<(), SetError> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(io(parent))?;
    }
    let text = serde_json::to_string_pretty(value)
        .map_err(|e| SetError::Invalid(format!("{}: {e}", path.display())))?;
    std::fs::write(path, format!("{text}\n")).map_err(io(path))
}

pub fn file_sha256(path: &Path) -> Result<String, SetError> {
    let bytes = std::fs::read(path).map_err(io(path))?;
    Ok(hex::encode(Sha256::digest(&bytes)))
}

pub fn files_under(dir: &Path) -> Result<Vec<PathBuf>, SetError> {
    let mut out = Vec::new();
    if !dir.exists() {
        return Ok(out);
    }
    let mut stack = vec![dir.to_owned()];
    while let Some(at) = stack.pop() {
        for entry in std::fs::read_dir(&at).map_err(io(&at))? {
            let entry = entry.map_err(io(&at))?;
            let path = entry.path();
            let kind = entry.file_type().map_err(io(&path))?;
            if kind.is_dir() {
                stack.push(path);
            } else if kind.is_file() {
                out.push(path.strip_prefix(dir).expect("walked under dir").to_owned());
            }
        }
    }
    out.sort();
    Ok(out)
}

pub fn files_digest(dir: &SetDir, id: &str) -> Result<String, SetError> {
    let mut hasher = Sha256::new();
    let task = dir.task_file(id);
    hasher.update(format!("tasks/{id}.json\0{}\n", file_sha256(&task)?));
    for (prefix, root) in [("oracles", dir.oracle_dir(id)), ("specs", dir.spec_dir(id))] {
        for rel in files_under(&root)? {
            let digest = file_sha256(&root.join(&rel))?;
            hasher.update(format!("{prefix}/{id}/{}\0{digest}\n", rel.display()));
        }
    }
    Ok(hex::encode(hasher.finalize()))
}

pub fn set_hash(manifest: &SetManifest) -> String {
    let mut tasks: Vec<&SetTask> = manifest.tasks.iter().collect();
    tasks.sort_by(|a, b| a.id.cmp(&b.id));
    let value = serde_json::json!({
        "name": manifest.name,
        "project_id": manifest.project_id,
        "tasks": tasks,
    });
    let canonical = flywheel_core::loaders::canonical_json(&value);
    hex::encode(Sha256::digest(canonical.as_bytes()))
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SplitRatios {
    pub dev: f64,
    pub val: f64,
    pub test: f64,
}

impl Default for SplitRatios {
    fn default() -> Self {
        Self {
            dev: 1.0,
            val: 0.0,
            test: 0.0,
        }
    }
}

impl SplitRatios {
    pub fn parse(raw: &str) -> Result<Self, String> {
        let mut r = Self {
            dev: 0.0,
            val: 0.0,
            test: 0.0,
        };
        for part in raw.split(',').map(str::trim).filter(|p| !p.is_empty()) {
            let (k, v) = part
                .split_once('=')
                .ok_or_else(|| format!("split {part:?}: NAME=FRACTION"))?;
            let v: f64 = v
                .trim()
                .parse()
                .map_err(|_| format!("split {part:?}: not a number"))?;
            if !(0.0..=1.0).contains(&v) {
                return Err(format!("split {part:?}: a fraction in [0, 1]"));
            }
            match Split::parse(k.trim())? {
                Split::Dev => r.dev = v,
                Split::Val => r.val = v,
                Split::Test => r.test = v,
            }
        }
        if ((r.dev + r.val + r.test) - 1.0).abs() > 1e-6 {
            return Err(format!("split {raw:?}: fractions must sum to 1"));
        }
        Ok(r)
    }
}

pub fn assign_splits(tasks: &mut [SetTask], ratios: SplitRatios, seed: u64) {
    let mut order: Vec<(String, usize)> = tasks
        .iter()
        .enumerate()
        .map(|(i, t)| {
            let key = hex::encode(Sha256::digest(format!("{seed}:{}", t.id).as_bytes()));
            (key, i)
        })
        .collect();
    order.sort();
    let n = tasks.len() as f64;
    let dev = (n * ratios.dev).round() as usize;
    let val = (n * ratios.val).round() as usize;
    for (rank, (_, i)) in order.into_iter().enumerate() {
        tasks[i].split = if rank < dev {
            Split::Dev
        } else if rank < dev + val {
            Split::Val
        } else {
            Split::Test
        };
    }
}

pub fn frozen_versions(evals: &Path, name: &str) -> Result<Vec<u32>, SetError> {
    let dir = evals.join("sets").join(name);
    let mut out = Vec::new();
    if !dir.exists() {
        return Ok(out);
    }
    for entry in std::fs::read_dir(&dir).map_err(io(&dir))? {
        let entry = entry.map_err(io(&dir))?;
        if let Some(n) = entry
            .file_name()
            .to_str()
            .and_then(|f| f.strip_prefix('v'))
            .and_then(|n| n.parse::<u32>().ok())
        {
            out.push(n);
        }
    }
    out.sort_unstable();
    Ok(out)
}

pub fn resolve(evals: &Path, set: &SetRef) -> Result<SetDir, SetError> {
    match set.version {
        Some(VersionRef::Draft) => Ok(SetDir::draft(evals, &set.name)),
        Some(VersionRef::V(n)) => Ok(SetDir::frozen(evals, &set.name, n)),
        None => frozen_versions(evals, &set.name)?
            .last()
            .map(|n| SetDir::frozen(evals, &set.name, *n))
            .ok_or_else(|| SetError::Invalid(format!("set {} has no frozen version", set.name))),
    }
}

pub fn pin_ref(name: &str, version: u32, task: &str, which: &str) -> String {
    format!("refs/flywheel/eval/{name}/v{version}/{task}/{which}")
}

fn copy_tree(from: &Path, to: &Path) -> Result<(), SetError> {
    for rel in files_under(from)? {
        let dest = to.join(&rel);
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent).map_err(io(parent))?;
        }
        std::fs::copy(from.join(&rel), &dest).map_err(io(&dest))?;
    }
    Ok(())
}

fn make_read_only(dir: &Path) -> Result<(), SetError> {
    for rel in files_under(dir)? {
        let path = dir.join(rel);
        let mut perms = std::fs::metadata(&path).map_err(io(&path))?.permissions();
        perms.set_readonly(true);
        std::fs::set_permissions(&path, perms).map_err(io(&path))?;
    }
    Ok(())
}

pub fn drop_tasks(evals: &Path, name: &str, ids: &[String], why: &str) -> Result<(), SetError> {
    let draft = SetDir::draft(evals, name);
    let mut manifest = draft.load()?;
    for id in ids {
        if !manifest.tasks.iter().any(|t| &t.id == id) {
            return Err(SetError::Invalid(format!("{name}@draft has no task {id}")));
        }
    }
    for id in ids {
        let to = evals.join("sets").join(name).join("dropped").join(id);
        if to.exists() {
            std::fs::remove_dir_all(&to).map_err(io(&to))?;
        }
        std::fs::create_dir_all(&to).map_err(io(&to))?;
        for (from, file) in [
            (draft.task_file(id), "task.json"),
            (draft.oracle_dir(id), "oracle"),
            (draft.spec_dir(id), "spec"),
            (draft.proof_file(id), "proof.json"),
        ] {
            if from.exists() {
                std::fs::rename(&from, to.join(file)).map_err(io(&from))?;
            }
        }
        std::fs::write(to.join("why.txt"), format!("{why}\n")).map_err(io(&to))?;
        manifest.tasks.retain(|t| &t.id != id);
    }
    draft.save(&manifest)
}

pub fn freeze(
    evals: &Path,
    name: &str,
    store: &EvalStore,
    ratios: SplitRatios,
    seed: u64,
    now: DateTime<Utc>,
) -> Result<SetManifest, SetError> {
    let draft = SetDir::draft(evals, name);
    let mut manifest = draft.load()?;
    if manifest.tasks.is_empty() {
        return Err(SetError::Invalid(format!("set {name}@draft has no tasks")));
    }
    let mut unproven = Vec::new();
    for task in &mut manifest.tasks {
        let digest = files_digest(&draft, &task.id)?;
        match draft.proof(&task.id)? {
            Some(proof)
                if proof.passed
                    && proof.files_digest == digest
                    && proof.base == task.base
                    && proof.reference == task.reference =>
            {
                task.files_digest = digest;
                task.parallel_safe = Some(proof.parallel_safe);
                task.oracle_secs = Some(proof.oracle_secs);
            }
            Some(proof) if proof.passed => {
                unproven.push(format!("{} (changed since it was validated)", task.id));
            }
            Some(_) => unproven.push(format!("{} (failed validation)", task.id)),
            None => unproven.push(format!("{} (not validated)", task.id)),
        }
    }
    if !unproven.is_empty() {
        return Err(SetError::Invalid(format!(
            "set {name}@draft cannot freeze; run `fw eval set validate {name}@draft` for: {}",
            unproven.join(", ")
        )));
    }
    assign_splits(&mut manifest.tasks, ratios, seed);
    let on_disk = frozen_versions(evals, name)?.last().copied().unwrap_or(0);
    let indexed = store
        .sets()?
        .iter()
        .filter(|s| s.name == name)
        .map(|s| s.version)
        .max()
        .unwrap_or(0);
    let version = on_disk.max(indexed) + 1;
    manifest.version = Some(version);
    manifest.created_at = now;
    let hash = set_hash(&manifest);
    manifest.hash = Some(hash.clone());

    let frozen = SetDir::frozen(evals, name, version);
    if frozen.root().exists() {
        return Err(SetError::Invalid(format!(
            "{} already exists",
            frozen.root().display()
        )));
    }
    copy_tree(draft.root(), frozen.root())?;
    frozen.save(&manifest)?;
    for task in &manifest.tasks {
        git::update_ref(
            &manifest.repo,
            &pin_ref(name, version, &task.id, "base"),
            &task.base,
        )?;
        git::update_ref(
            &manifest.repo,
            &pin_ref(name, version, &task.id, "ref"),
            &task.reference,
        )?;
    }
    make_read_only(frozen.root())?;
    store.put_set(&SetRow {
        name: name.to_owned(),
        version,
        hash,
        created_at: now,
        task_count: u32::try_from(manifest.tasks.len()).unwrap_or(u32::MAX),
        path: frozen.root().display().to_string(),
    })?;
    Ok(manifest)
}

pub fn diff(a: &SetManifest, b: &SetManifest) -> Vec<String> {
    let index = |m: &SetManifest| -> BTreeMap<String, SetTask> {
        m.tasks.iter().map(|t| (t.id.clone(), t.clone())).collect()
    };
    let (ia, ib) = (index(a), index(b));
    let mut out = Vec::new();
    for (id, ta) in &ia {
        match ib.get(id) {
            None => out.push(format!("- {id}")),
            Some(tb) => {
                let mut what = Vec::new();
                if ta.base != tb.base {
                    what.push("base");
                }
                if ta.reference != tb.reference {
                    what.push("reference");
                }
                if ta.files_digest != tb.files_digest {
                    what.push("files");
                }
                if ta.tier != tb.tier {
                    what.push("tier");
                }
                if ta.split != tb.split {
                    what.push("split");
                }
                if !what.is_empty() {
                    out.push(format!("~ {id} ({})", what.join(", ")));
                }
            }
        }
    }
    for id in ib.keys().filter(|id| !ia.contains_key(*id)) {
        out.push(format!("+ {id}"));
    }
    out
}

#[cfg(test)]
mod tests;

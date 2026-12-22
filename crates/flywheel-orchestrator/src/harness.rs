use chrono::{DateTime, Utc};
use flywheel_core::harness::DEFAULT_AGENT_ID;
use flywheel_core::lifecycle::Outcome;
use flywheel_core::store::{AttemptStore, LifecycleFilter, LifecycleStore};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub const FILE: &str = "harness.json";
pub const SCHEMA: u32 = 1;
pub const MAX_RULES_BYTES: usize = 8 * 1024;
pub const CONTEXT_KEY: &str = "harness";
pub const GUARD_MIN_ATTEMPTS: usize = 6;
pub const GUARD_DROP: f64 = 0.25;
pub const GUARD_WINDOW: usize = 30;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Setup {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rules: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
}

impl Setup {
    pub fn validate(&self) -> Result<(), String> {
        if let Some(model) = &self.model
            && (model.trim().is_empty() || model.len() > 200)
        {
            return Err("a harness model is 1-200 bytes".into());
        }
        if let Some(rules) = &self.rules
            && (rules.trim().is_empty() || rules.len() > MAX_RULES_BYTES || rules.contains('\0'))
        {
            return Err(format!(
                "harness rules are 1-{MAX_RULES_BYTES} bytes of text"
            ));
        }
        for key in self.env.keys() {
            if key.is_empty() || !key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                return Err(format!("harness env name {key:?} is not NAME_LIKE_THIS"));
            }
        }
        Ok(())
    }

    pub fn hash(&self) -> String {
        let canonical = serde_json::to_vec(self).unwrap_or_default();
        hex::encode(Sha256::digest(canonical))
    }

    pub fn is_empty(&self) -> bool {
        self.model.is_none() && self.rules.is_none() && self.env.is_empty()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Version {
    pub n: u32,
    pub setup: Setup,
    pub hash: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub variant: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub variant_hash: Option<String>,
    pub promoted_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replaced: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence: Option<serde_json::Value>,
}

impl Version {
    pub fn label(&self) -> String {
        format!("v{}:{}", self.n, &self.hash[..12.min(self.hash.len())])
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventKind {
    Promoted,
    Rejected,
    RolledBack,
    FellBack,
}

impl EventKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Promoted => "promoted",
            Self::Rejected => "rejected",
            Self::RolledBack => "rolled back",
            Self::FellBack => "fell back",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Event {
    pub at: DateTime<Utc>,
    pub kind: EventKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub n: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub variant: Option<String>,
    pub why: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence: Option<serde_json::Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Manifest {
    pub schema: u32,
    #[serde(default)]
    pub current: Option<u32>,
    #[serde(default)]
    pub versions: Vec<Version>,
    #[serde(default)]
    pub events: Vec<Event>,
}

impl Default for Manifest {
    fn default() -> Self {
        Self {
            schema: SCHEMA,
            current: None,
            versions: Vec::new(),
            events: Vec::new(),
        }
    }
}

pub fn path_in(project_dir: &Path) -> PathBuf {
    project_dir.join(FILE)
}

pub fn path_for(project_dir: &Path, agent_id: &str) -> PathBuf {
    if agent_id == DEFAULT_AGENT_ID {
        path_in(project_dir)
    } else {
        project_dir.join(format!("harness-{agent_id}.json"))
    }
}

fn prev_path(path: &Path) -> PathBuf {
    path.with_extension("json.prev")
}

fn write_atomically(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let tmp = path.with_extension(format!("tmp-{}", std::process::id()));
    std::fs::write(&tmp, bytes)
        .and_then(|()| std::fs::rename(&tmp, path))
        .map_err(|e| {
            let _ = std::fs::remove_file(&tmp);
            format!("{}: {e}", path.display())
        })
}

impl Manifest {
    pub fn single(setup: Setup, variant: Option<String>, variant_hash: Option<String>) -> Self {
        let hash = setup.hash();
        Self {
            schema: SCHEMA,
            current: Some(1),
            versions: vec![Version {
                n: 1,
                setup,
                hash,
                variant,
                variant_hash,
                promoted_at: Utc::now(),
                replaced: None,
                evidence: None,
            }],
            events: Vec::new(),
        }
    }

    pub fn load(path: &Path) -> Result<Option<Self>, String> {
        let bytes = match std::fs::read(path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(format!("{}: {e}", path.display())),
        };
        let manifest: Self =
            serde_json::from_slice(&bytes).map_err(|e| format!("{}: {e}", path.display()))?;
        if manifest.schema != SCHEMA {
            return Err(format!(
                "{}: schema {} (this flywheel reads {SCHEMA})",
                path.display(),
                manifest.schema
            ));
        }
        if let Some(n) = manifest.current
            && manifest.version(n).is_none()
        {
            return Err(format!("{}: current v{n} is not listed", path.display()));
        }
        for v in &manifest.versions {
            v.setup
                .validate()
                .map_err(|e| format!("{}: v{}: {e}", path.display(), v.n))?;
            if v.hash != v.setup.hash() {
                return Err(format!(
                    "{}: v{}: its hash does not match its setup",
                    path.display(),
                    v.n
                ));
            }
        }
        Ok(Some(manifest))
    }

    pub fn load_or_last_good(path: &Path) -> Result<(Option<Self>, Option<String>), String> {
        match Self::load(path) {
            Ok(m) => Ok((m, None)),
            Err(e) => match Self::load(&prev_path(path)) {
                Ok(Some(prev)) => Ok((Some(prev), Some(format!("{e}: using the last good copy")))),
                _ => Err(e),
            },
        }
    }

    pub fn save(&self, path: &Path) -> Result<(), String> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        }
        let text = serde_json::to_vec_pretty(self).map_err(|e| e.to_string())?;
        write_atomically(path, &text)?;
        write_atomically(&prev_path(path), &text)
    }

    pub fn update<T>(
        path: &Path,
        f: impl FnOnce(&mut Option<Self>) -> Result<(T, bool), String>,
    ) -> Result<T, String> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        }
        let lock_path = path.with_extension("json.lock");
        let lock = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&lock_path)
            .map_err(|e| format!("{}: {e}", lock_path.display()))?;
        lock.lock()
            .map_err(|e| format!("{}: {e}", lock_path.display()))?;
        let (mut manifest, _) = Self::load_or_last_good(path)?;
        let (out, changed) = f(&mut manifest)?;
        if changed && let Some(m) = &manifest {
            m.save(path)?;
        }
        Ok(out)
    }

    pub fn version(&self, n: u32) -> Option<&Version> {
        self.versions.iter().find(|v| v.n == n)
    }

    pub fn active(&self) -> Option<&Version> {
        self.current.and_then(|n| self.version(n))
    }

    pub fn promote(
        &mut self,
        setup: Setup,
        variant: Option<String>,
        variant_hash: Option<String>,
        evidence: Option<serde_json::Value>,
        why: &str,
    ) -> Result<&Version, String> {
        setup.validate()?;
        let n = self.versions.iter().map(|v| v.n).max().unwrap_or(0) + 1;
        let hash = setup.hash();
        let now = Utc::now();
        self.versions.push(Version {
            n,
            setup,
            hash,
            variant: variant.clone(),
            variant_hash,
            promoted_at: now,
            replaced: self.current,
            evidence: evidence.clone(),
        });
        self.events.push(Event {
            at: now,
            kind: EventKind::Promoted,
            n: Some(n),
            variant,
            why: why.to_owned(),
            evidence,
        });
        self.current = Some(n);
        Ok(self.versions.last().expect("just pushed"))
    }

    pub fn reject(&mut self, variant: &str, why: &str, evidence: Option<serde_json::Value>) {
        self.events.push(Event {
            at: Utc::now(),
            kind: EventKind::Rejected,
            n: None,
            variant: Some(variant.to_owned()),
            why: why.to_owned(),
            evidence,
        });
    }

    pub fn roll_back(&mut self, kind: EventKind, why: &str) -> Result<Option<u32>, String> {
        let active = self
            .active()
            .ok_or("no harness version is current: nothing to roll back")?;
        let to = active.replaced;
        self.events.push(Event {
            at: Utc::now(),
            kind,
            n: to,
            variant: None,
            why: why.to_owned(),
            evidence: None,
        });
        self.current = to;
        Ok(to)
    }
}

pub fn load_active(project_dir: &Path, agent_id: &str) -> (Option<Version>, Option<String>) {
    match Manifest::load_or_last_good(&path_for(project_dir, agent_id)) {
        Ok((manifest, why)) => (manifest.and_then(|m| m.active().cloned()), why),
        Err(e) => (None, Some(format!("{e}: running no harness"))),
    }
}

const GUARD_RUNS: usize = 300;

fn first_attempts<S: LifecycleStore + AttemptStore + ?Sized>(
    store: &S,
    agent_id: &str,
) -> Result<BTreeMap<String, Vec<bool>>, String> {
    let mut by: BTreeMap<String, Vec<(DateTime<Utc>, bool)>> = BTreeMap::new();
    let filter = LifecycleFilter {
        limit: Some(GUARD_RUNS),
        ..Default::default()
    };
    let lifecycles = store.list_lifecycles(&filter).map_err(|e| e.to_string())?;
    for lifecycle in lifecycles {
        let attempts = store
            .list_attempts(&lifecycle.run_id)
            .map_err(|e| e.to_string())?;
        let Some(first) = attempts.iter().find(|a| a.number == 1) else {
            continue;
        };
        let Some(outcome) = first.outcome else {
            continue;
        };
        if matches!(outcome, Outcome::Cancelled | Outcome::InternalError) {
            continue;
        }
        let ran = first.agent_context.get("agent_id").map(String::as_str);
        if ran.unwrap_or(DEFAULT_AGENT_ID) != agent_id {
            continue;
        }
        let label = first
            .agent_context
            .get(CONTEXT_KEY)
            .cloned()
            .unwrap_or_default();
        by.entry(label)
            .or_default()
            .push((first.started_at, outcome == Outcome::Succeeded));
    }
    Ok(by
        .into_iter()
        .map(|(label, mut rows)| {
            rows.sort_by(|a, b| b.0.cmp(&a.0));
            (label, rows.into_iter().map(|(_, ok)| ok).collect())
        })
        .collect())
}

fn rate(rows: &[bool]) -> f64 {
    rows.iter().filter(|ok| **ok).count() as f64 / rows.len() as f64
}

pub fn guard<S: LifecycleStore + AttemptStore + ?Sized>(
    store: &S,
    manifest: &Manifest,
    agent_id: &str,
) -> Result<Option<String>, String> {
    let Some(active) = manifest.active() else {
        return Ok(None);
    };
    let before = match active.replaced.and_then(|n| manifest.version(n)) {
        Some(v) => v.label(),
        None => String::new(),
    };
    let rows = first_attempts(store, agent_id)?;
    let now: &[bool] = rows.get(&active.label()).map_or(&[], Vec::as_slice);
    let was: &[bool] = rows.get(&before).map_or(&[], Vec::as_slice);
    let was = &was[..was.len().min(GUARD_WINDOW)];
    if now.len() < GUARD_MIN_ATTEMPTS || was.len() < GUARD_MIN_ATTEMPTS {
        return Ok(None);
    }
    let (now_rate, was_rate) = (rate(now), rate(was));
    if now_rate + GUARD_DROP < was_rate {
        return Ok(Some(format!(
            "{}'s first attempts passed {:.0}% ({} of {}), {} passed {:.0}% ({} of {})",
            active.label(),
            now_rate * 100.0,
            now.iter().filter(|ok| **ok).count(),
            now.len(),
            if before.is_empty() {
                "the repo's own setup".to_owned()
            } else {
                before
            },
            was_rate * 100.0,
            was.iter().filter(|ok| **ok).count(),
            was.len()
        )));
    }
    Ok(None)
}

pub fn guard_and_fall_back<S: LifecycleStore + AttemptStore + ?Sized>(
    store: &S,
    project_dir: &Path,
    agent_id: &str,
) -> Result<Option<String>, String> {
    let path = path_for(project_dir, agent_id);
    if !path.exists() {
        return Ok(None);
    }
    Manifest::update(&path, |manifest| {
        let Some(manifest) = manifest else {
            return Ok((None, false));
        };
        let Some(why) = guard(store, manifest, agent_id)? else {
            return Ok((None, false));
        };
        manifest.roll_back(EventKind::FellBack, &why)?;
        Ok((Some(why), true))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use flywheel_core::lifecycle::{Attempt, Lifecycle};
    use flywheel_core::store_memory::InMemoryStore;

    fn setup(rules: &str) -> Setup {
        Setup {
            model: None,
            rules: Some(rules.into()),
            env: BTreeMap::new(),
        }
    }

    #[test]
    fn promote_and_roll_back_walk_the_chain_and_log_every_decision() {
        let mut m = Manifest::default();
        let v1 = m
            .promote(setup("a"), Some("a".into()), None, None, "first")
            .unwrap()
            .n;
        let v2 = m
            .promote(setup("b"), Some("b".into()), None, None, "second")
            .unwrap()
            .n;
        assert_eq!((v1, v2, m.current), (1, 2, Some(2)));
        m.reject("c", "tie on cost", None);
        assert_eq!(m.roll_back(EventKind::RolledBack, "op").unwrap(), Some(1));
        assert_eq!(m.roll_back(EventKind::RolledBack, "op").unwrap(), None);
        assert!(m.roll_back(EventKind::RolledBack, "op").is_err());
        let kinds: Vec<EventKind> = m.events.iter().map(|e| e.kind).collect();
        assert_eq!(
            kinds,
            [
                EventKind::Promoted,
                EventKind::Promoted,
                EventKind::Rejected,
                EventKind::RolledBack,
                EventKind::RolledBack
            ]
        );
        assert!(m.promote(setup(""), None, None, None, "x").is_err());
    }

    #[test]
    fn an_unreadable_manifest_falls_back_to_the_last_good_copy_then_none() {
        let dir = tempfile::tempdir().unwrap();
        let mut m = Manifest::default();
        m.promote(setup("a"), None, None, None, "first").unwrap();
        m.save(&path_in(dir.path())).unwrap();
        m.promote(setup("b"), None, None, None, "second").unwrap();
        m.save(&path_in(dir.path())).unwrap();
        assert_eq!(load_active(dir.path(), DEFAULT_AGENT_ID).0.unwrap().n, 2);
        let to = Manifest::update(&path_in(dir.path()), |m| {
            let m = m.as_mut().unwrap();
            Ok((m.roll_back(EventKind::FellBack, "worse")?, true))
        })
        .unwrap();
        assert_eq!(to, Some(1));
        std::fs::write(path_in(dir.path()), "{not json").unwrap();
        let (active, why) = load_active(dir.path(), DEFAULT_AGENT_ID);
        assert_eq!(
            active.unwrap().n,
            1,
            "the last write, not the one before it"
        );
        assert!(why.unwrap().contains("last good copy"));
        let text = std::fs::read_to_string(prev_path(&path_in(dir.path()))).unwrap();
        std::fs::write(path_in(dir.path()), text.replacen("\"a\"", "\"edited\"", 1)).unwrap();
        assert!(
            Manifest::load(&path_in(dir.path()))
                .unwrap_err()
                .contains("hash")
        );
        std::fs::remove_file(prev_path(&path_in(dir.path()))).unwrap();
        let (active, why) = load_active(dir.path(), DEFAULT_AGENT_ID);
        assert!(active.is_none() && why.unwrap().contains("no harness"));
        assert_eq!(
            load_active(&dir.path().join("none"), DEFAULT_AGENT_ID),
            (None, None)
        );
    }

    fn run(store: &InMemoryStore, i: usize, label: &str, ok: bool) {
        let lifecycle = Lifecycle::new(format!("t{i}")).with_run_id(format!("r-{label}-{i}"));
        let mut attempt = Attempt::new(1, Utc::now(), lifecycle.run_id.clone());
        attempt.outcome = Some(if ok {
            Outcome::Succeeded
        } else {
            Outcome::ValidationFailed
        });
        if !label.is_empty() {
            attempt
                .agent_context
                .insert(CONTEXT_KEY.into(), label.into());
        }
        store.create_lifecycle(&lifecycle).unwrap();
        store
            .save_attempt(&lifecycle.run_id, &attempt, None)
            .unwrap();
    }

    #[test]
    fn the_guard_rolls_back_a_version_whose_first_attempts_pass_clearly_less() {
        let dir = tempfile::tempdir().unwrap();
        let store = InMemoryStore::default();
        let mut m = Manifest::default();
        let label = m
            .promote(setup("a"), None, None, None, "x")
            .unwrap()
            .label();
        m.save(&path_in(dir.path())).unwrap();
        for i in 0..8 {
            run(&store, i, "", true);
        }
        for i in 0..5 {
            run(&store, 100 + i, &label, false);
        }
        assert_eq!(
            guard_and_fall_back(&store, dir.path(), DEFAULT_AGENT_ID).unwrap(),
            None,
            "too few yet"
        );
        run(&store, 200, &label, true);
        let why = guard_and_fall_back(&store, dir.path(), DEFAULT_AGENT_ID)
            .unwrap()
            .unwrap();
        assert!(
            why.contains("17% (1 of 6)") && why.contains("repo's own setup"),
            "{why}"
        );
        let after = Manifest::load(&path_in(dir.path())).unwrap().unwrap();
        assert_eq!(after.current, None);
        assert_eq!(after.events.last().unwrap().kind, EventKind::FellBack);
        assert_eq!(
            guard_and_fall_back(&store, dir.path(), DEFAULT_AGENT_ID).unwrap(),
            None
        );
    }
}

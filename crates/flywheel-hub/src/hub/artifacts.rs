use super::{Hub, HubError, HubEvent};
use crate::artifacts::{self, DirInfo, Entry, Held, Size};
use crate::state::StateError;
use serde::Serialize;
use std::path::PathBuf;
use std::sync::Arc;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct ArtifactsBrief {
    pub bytes: u64,
    pub scratch_bytes: u64,
    pub warn: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct ArtifactsView {
    pub dir: PathBuf,
    pub warn_bytes: u64,
    pub measured_at: Option<i64>,
    pub bytes: u64,
    pub dirs: Vec<DirInfo>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ArtifactsRemoved {
    pub id: String,
    pub name: Option<String>,
    pub scratch_only: bool,
    pub path: Option<String>,
    pub freed_bytes: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct ArtifactsDirView {
    #[serde(flatten)]
    pub info: DirInfo,
    pub dir: PathBuf,
    pub entries: Vec<Entry>,
}

impl Hub {
    pub fn spawn_artifact_sizer(self: &Arc<Self>) {
        let weak = Arc::downgrade(self);
        let _ = std::thread::Builder::new()
            .name("hub-artifacts".into())
            .spawn(move || {
                let mut first = true;
                loop {
                    let Some(hub) = weak.upgrade() else {
                        break;
                    };
                    let state_dir = hub.state_dir().to_path_buf();
                    let every = hub.options.artifacts_measure_every;
                    drop(hub);
                    if first {
                        artifacts::finish_wipes(&state_dir);
                    }
                    let sizes = artifacts::measure_all(&state_dir);
                    let Some(hub) = weak.upgrade() else {
                        break;
                    };
                    hub.take_measures(sizes, first);
                    first = false;
                    drop(hub);
                    std::thread::sleep(every);
                }
            });
    }

    fn take_measures(&self, sizes: std::collections::HashMap<String, Size>, first: bool) {
        let warn = self.options.artifacts_warn_bytes;
        let old = self
            .artifact_sizes
            .replace(sizes.clone(), artifacts::now_millis());
        if !first {
            for id in artifacts::crossed(&old, &sizes, warn) {
                let bytes = sizes.get(&id).map_or(0, |s| s.bytes);
                self.log_hub_event(
                    "artifacts.large",
                    Some(&id),
                    serde_json::json!({ "bytes": bytes, "warn_bytes": warn }),
                );
            }
        }
        let shown = |m: &std::collections::HashMap<String, Size>| {
            let mut v: Vec<(String, u64, u64)> = m
                .iter()
                .map(|(id, s)| (id.clone(), s.bytes, s.scratch_bytes))
                .collect();
            v.sort();
            v
        };
        if shown(&old) != shown(&sizes) {
            self.emit(HubEvent::Sessions);
        }
    }

    pub(super) fn artifacts_brief(&self, id: &str) -> Option<ArtifactsBrief> {
        let size = self.artifact_sizes.get(id)?;
        Some(ArtifactsBrief {
            bytes: size.bytes,
            scratch_bytes: size.scratch_bytes,
            warn: size.bytes > self.options.artifacts_warn_bytes,
        })
    }

    pub fn artifact_dirs(&self) -> ArtifactsView {
        let state_dir = self.state_dir();
        let warn = self.options.artifacts_warn_bytes;
        let (sizes, measured_at) = self.artifact_sizes.snapshot();
        let mut measured_new = false;
        let names: std::collections::HashMap<String, String> = self
            .store()
            .sessions()
            .iter()
            .map(|s| (s.id.clone(), s.name.clone()))
            .collect();
        let mut dirs: Vec<DirInfo> = artifacts::session_dirs(state_dir)
            .into_iter()
            .map(|id| {
                let dir = crate::reports::artifacts_dir(state_dir, &id);
                let size = sizes.get(&id).copied().unwrap_or_else(|| {
                    let size = artifacts::measure(&dir);
                    self.artifact_sizes.set(&id, Some(size));
                    measured_new = true;
                    size
                });
                let (name, held) = match names.get(&id) {
                    Some(name) => (Some(name.clone()), Held::Live),
                    None => match artifacts::removed_name(&dir) {
                        Some(name) => (Some(name), Held::Removed),
                        None if dir.join(artifacts::REMOVED_STAMP).exists() => {
                            (None, Held::Removed)
                        }
                        None => (None, Held::Orphan),
                    },
                };
                DirInfo {
                    warn: size.bytes > warn,
                    id,
                    name,
                    held,
                    size,
                }
            })
            .collect();
        dirs.sort_by(|a, b| b.size.bytes.cmp(&a.size.bytes).then(a.id.cmp(&b.id)));
        if measured_new {
            self.emit(HubEvent::Sessions);
        }
        ArtifactsView {
            dir: state_dir.join(crate::reports::ARTIFACTS_DIR),
            warn_bytes: warn,
            measured_at,
            bytes: dirs.iter().map(|d| d.size.bytes).sum(),
            dirs,
        }
    }

    fn find_artifacts_dir(&self, query: &str) -> Result<DirInfo, HubError> {
        let view = self.artifact_dirs();
        Ok(crate::script::find_by(
            &view.dirs,
            |d| (d.id.as_str(), d.name.as_deref().unwrap_or("")),
            query,
            "artifacts dir",
        )
        .map_err(StateError::Invalid)?
        .cloned()
        .ok_or_else(|| StateError::NotFound(format!("artifacts dir {query:?}")))?)
    }

    pub fn artifacts_dir_view(&self, query: &str) -> Result<ArtifactsDirView, HubError> {
        let info = self.find_artifacts_dir(query)?;
        let dir = crate::reports::artifacts_dir(self.state_dir(), &info.id);
        let entries = artifacts::entries(&dir)
            .map_err(|e| StateError::Conflict(format!("artifacts dir {}: {e}", info.id)))?;
        Ok(ArtifactsDirView { info, dir, entries })
    }

    pub fn remove_artifact_path(
        &self,
        query: &str,
        rel: &str,
    ) -> Result<ArtifactsRemoved, HubError> {
        let found = self.find_artifacts_dir(query)?;
        let label = found.name.clone().unwrap_or_else(|| found.id.clone());
        if found.held == Held::Live {
            return Err(StateError::Conflict(format!(
                "session {label} is still on the hub and may read its artifacts: close it \
                 first, or remove only its scratch"
            ))
            .into());
        }
        let dir = crate::reports::artifacts_dir(self.state_dir(), &found.id);
        let target = artifacts::confined(&dir, rel)
            .map_err(|e| StateError::Invalid(format!("artifacts of {label}: {e}")))?;
        let freed = artifacts::delete_path(&target)
            .map_err(|e| StateError::Conflict(format!("artifacts of {label}: {rel}: {e}")))?;
        self.artifact_sizes
            .set(&found.id, Some(artifacts::measure(&dir)));
        let path = target
            .strip_prefix(&dir)
            .map_or_else(|_| rel.to_owned(), |p| p.to_string_lossy().into_owned());
        self.log_hub_event(
            "artifacts.removed",
            None,
            serde_json::json!({
                "id": found.id,
                "name": found.name,
                "path": path,
                "freed_bytes": freed,
            }),
        );
        self.emit(HubEvent::Sessions);
        Ok(ArtifactsRemoved {
            id: found.id,
            name: found.name,
            scratch_only: false,
            path: Some(path),
            freed_bytes: freed,
        })
    }

    pub fn remove_artifacts(
        &self,
        query: &str,
        scratch_only: bool,
    ) -> Result<ArtifactsRemoved, HubError> {
        let found = self.find_artifacts_dir(query)?;
        let label = found.name.clone().unwrap_or_else(|| found.id.clone());
        if found.held == Held::Live && !scratch_only {
            return Err(StateError::Conflict(format!(
                "session {label} is still on the hub and may read its artifacts: close it \
                 first, or remove only its scratch"
            ))
            .into());
        }
        let dir = crate::reports::artifacts_dir(self.state_dir(), &found.id);
        let freed = if scratch_only {
            artifacts::wipe_scratch(&dir)
        } else {
            std::fs::remove_dir_all(&dir).map(|()| found.size.bytes)
        }
        .map_err(|e| StateError::Conflict(format!("artifacts of {label}: {e}")))?;
        if scratch_only {
            self.drop_scratch_size(&found.id);
            if found.held == Held::Live
                && let Err(e) = artifacts::ensure_scratch(&dir)
            {
                eprintln!("fw hub: scratch of {label}: not made again: {e}");
            }
        } else {
            self.artifact_sizes.set(&found.id, None);
        }
        self.log_hub_event(
            "artifacts.removed",
            (found.held == Held::Live).then_some(found.id.as_str()),
            serde_json::json!({
                "id": found.id,
                "name": found.name,
                "scratch_only": scratch_only,
                "freed_bytes": freed,
            }),
        );
        self.emit(HubEvent::Sessions);
        Ok(ArtifactsRemoved {
            id: found.id,
            name: found.name,
            scratch_only,
            path: None,
            freed_bytes: freed,
        })
    }

    fn drop_scratch_size(&self, id: &str) {
        if let Some(mut size) = self.artifact_sizes.get(id) {
            size.bytes = size.bytes.saturating_sub(size.scratch_bytes);
            size.scratch_bytes = 0;
            self.artifact_sizes.set(id, Some(size));
        }
    }

    pub(super) fn wipe_scratch_of(&self, id: &str) {
        let dir = crate::reports::artifacts_dir(self.state_dir(), id);
        let parked = match artifacts::detach_scratch(&dir) {
            Ok(Some(parked)) => parked,
            Ok(None) => return,
            Err(e) => {
                eprintln!("fw hub: scratch of {id}: not wiped: {e}");
                return;
            }
        };
        self.drop_scratch_size(id);
        let id = id.to_owned();
        let _ = std::thread::Builder::new()
            .name("hub-scratch".into())
            .spawn(move || {
                if let Err(e) = artifacts::delete_detached(&parked) {
                    eprintln!("fw hub: scratch of {id}: not wiped: {e}");
                }
            });
    }
}

//! The build seams of an approved spec on the hub (the rules and text are
//! [`crate::specs::build`]): the checks-writer session, `spec_check` and
//! its proof on the base, builder sessions under bwrap, the `spec:<id>`
//! hold when bwrap is missing, and what a builder may not call.
//!
//! What a builder must never read: the project's `held-out` and
//! `verification` dirs, the hub's state dir (every session's artifacts,
//! the telemetry log, the spec store), and each checks writer's folder and
//! transcripts. Its agent process runs with those replaced by empty dirs,
//! and the hub refuses its tool calls that would reach them another way
//! (a watch check the hub runs, a start on another machine, a watch on or
//! a message to a writer).

use super::specs::spec_err;
use super::{CreateSession, Hub, HubError};
use crate::agent::SessionKind;
use crate::holds::{Hold, HoldKind};
use crate::specs::build::{self, ProofEnd};
use crate::specs::{SpecRecord, SpecState, StoredDraft};
use crate::state::{SessionRecord, StateError};
use crate::telemetry::{mcp, now_ms};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

/// The hub's memory of builds in flight.
#[derive(Debug, Default)]
pub(crate) struct BuildRuntime {
    /// Specs whose builder could not start for want of bwrap, and since
    /// when (ms): each a `spec:<id>` hold.
    no_sandbox: Mutex<HashMap<String, i64>>,
    /// Checks being proven: (spec, milestone, name).
    proving: Mutex<HashSet<(String, String, String)>>,
    /// Proofs running now, at most [`build::MAX_PROOFS`].
    running: Mutex<usize>,
    freed: Condvar,
    /// One writer of the held-out registry at a time.
    registry: Mutex<()>,
}

/// A check whose proof runs after `spec_check` returned.
struct Proof {
    writer: String,
    spec_id: String,
    slug: String,
    folder: PathBuf,
    milestone: String,
    task: String,
    project: PathBuf,
    path: PathBuf,
    sha: String,
    /// The milestone's recorded base commit: proven on it.
    base: String,
    markdown: String,
    submission: build::CheckSubmission,
}

fn invalid(why: impl Into<String>) -> HubError {
    StateError::Invalid(why.into()).into()
}

/// Create `dir` (and its parents) owner-only where new.
fn private_dir(dir: &Path) -> Result<PathBuf, HubError> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .map_err(|e| HubError::Internal(format!("{}: {e}", dir.display())))?;
    Ok(dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf()))
}

impl Hub {
    /// bwrap, found and able to mask a dir on this host; else why not.
    pub(crate) fn sandbox_program(&self) -> Result<PathBuf, String> {
        let path = self
            .options
            .sandbox_path
            .clone()
            .or_else(|| std::env::var_os("PATH"));
        let program = crate::agent::resolve_program(build::BWRAP, path.as_deref())
            .ok_or_else(|| format!("{} is not on the hub's PATH", build::BWRAP))?;
        let probe = std::process::Command::new(&program)
            .args(["--dev-bind", "/", "/", "true"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map_err(|e| format!("{} cannot run: {e}", program.display()))?;
        if !probe.success() {
            return Err(format!(
                "`{} --dev-bind / / true` failed ({probe}): no unprivileged sandbox here",
                program.display()
            ));
        }
        Ok(program)
    }

    /// The flywheel project dir of `folder`:
    /// `<flywheel home>/projects/<flywheel.projectid>`.
    fn spec_project_dir(&self, folder: &Path) -> Result<PathBuf, HubError> {
        let home = self
            .options
            .flywheel_home
            .clone()
            .or_else(|| {
                crate::paths::default_state_dir().and_then(|d| d.parent().map(Path::to_path_buf))
            })
            .ok_or_else(|| invalid("no flywheel home: set FLYWHEEL_HOME or HOME"))?;
        let id =
            match crate::git::guarded_answer(folder, &["config", "--get", "flywheel.projectid"]) {
                Ok((true, id)) => id.trim().to_owned(),
                _ => String::new(),
            };
        if id.is_empty() || id.len() > 64 || !id.chars().all(|c| c.is_ascii_hexdigit() || c == '-')
        {
            return Err(invalid(format!(
                "{} is no flywheel project (no flywheel.projectid in its git config): run fw \
                 there once first",
                folder.display()
            )));
        }
        Ok(home.join("projects").join(id))
    }

    /// The agent kind a spec's sessions run: its spec session's.
    fn spec_kind(&self, record: &SpecRecord) -> SessionKind {
        record
            .spec
            .session_id
            .as_deref()
            .and_then(|s| self.store().session(s).ok().map(|r| r.kind))
            .filter(|k| k.is_agent())
            .unwrap_or(SessionKind::Claude)
    }

    /// `id`, approved, with its draft and the markdown it was approved as.
    fn approved_spec(&self, id: &str) -> Result<(SpecRecord, StoredDraft, String), HubError> {
        let record = self.specs.get(id).map_err(spec_err)?;
        if record.spec.state != SpecState::Approved {
            return Err(invalid(format!(
                "spec {} is not approved: approve it first",
                record.spec.name
            )));
        }
        let draft = record
            .draft
            .clone()
            .ok_or_else(|| invalid(format!("spec {} has no draft", record.spec.name)))?;
        let markdown = record
            .spec
            .export_path
            .as_deref()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .unwrap_or_else(|| {
                crate::specs::render_markdown(
                    &record.spec,
                    &draft,
                    record.spec.approved_at.unwrap_or_default(),
                )
            });
        Ok((record, draft, markdown))
    }

    fn known_milestone(
        record: &SpecRecord,
        draft: &StoredDraft,
        milestone: &str,
    ) -> Result<String, HubError> {
        let milestone = milestone.trim();
        if milestone.is_empty() {
            return Err(invalid("milestone is missing"));
        }
        if !build::milestone_known(&draft.body, milestone) {
            return Err(invalid(format!(
                "spec {} has no milestone {milestone}",
                record.spec.name
            )));
        }
        Ok(milestone.to_owned())
    }

    /// Start the checks writer of `id`'s `milestone`: the spec session's
    /// agent kind, in the spec's folder, not sandboxed (it writes into the
    /// held-out dir through the hub).
    pub fn spec_writer(self: &Arc<Self>, id: &str, milestone: &str) -> Result<Value, HubError> {
        let (record, draft, markdown) = self.approved_spec(id)?;
        let milestone = Self::known_milestone(&record, &draft, milestone)?;
        self.milestone_base(id, &milestone, &record.spec.folder)?;
        let slug = record.spec.name.clone();
        let task = build::task_id(&slug, &milestone);
        let criteria = build::milestone_criteria(&draft.body, &milestone);
        let prompt = build::writer_prompt(&slug, &markdown, &milestone, &task, &criteria);
        let kind = self.spec_kind(&record);
        let name = self.unique_session_name(&format!("{task}-checks"));
        let session = self.spec_session(&record.spec.folder, kind, name, prompt)?;
        self.specs
            .add_writer(id, &milestone, &session, now_ms())
            .map_err(spec_err)?;
        self.spec_changed(
            id,
            "spec.writer_started",
            Some(&session),
            json!({ "spec": id, "milestone": milestone, "session": session }),
        );
        self.emit(super::HubEvent::Sessions);
        Ok(json!({ "session": session }))
    }

    /// Start a builder of `id`'s `milestone` part `part`: the spec
    /// session's agent kind, in a new worktree of the spec's folder on
    /// branch `spec-<slug>-<milestone>-<part>` off its HEAD, under bwrap.
    /// Its first prompt is `prompt` and the details the milestone's checks
    /// rely on. Without a working bwrap nothing starts and the spec holds.
    pub fn spec_builder_start(
        self: &Arc<Self>,
        id: &str,
        milestone: &str,
        part: &str,
        prompt: &str,
    ) -> Result<Value, HubError> {
        let (record, draft, _) = self.approved_spec(id)?;
        let milestone = Self::known_milestone(&record, &draft, milestone)?;
        if build::kebab(part).is_empty() {
            return Err(invalid("part is missing"));
        }
        if prompt.trim().is_empty() {
            return Err(invalid(
                "prompt is empty: give the builder's whole first prompt",
            ));
        }
        if let Err(why) = self.sandbox_program() {
            let first = {
                let mut held = self
                    .spec_build
                    .no_sandbox
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                held.insert(id.to_owned(), now_ms()).is_none()
            };
            if first {
                self.spec_changed(
                    id,
                    "spec.no_sandbox",
                    None,
                    json!({ "spec": id, "milestone": milestone, "why": why }),
                );
            }
            return Err(StateError::Conflict(format!(
                "bwrap is unavailable ({why}): the held-out checks can't be hidden from a \
                 builder on this host, so no builder started"
            ))
            .into());
        }
        let project = self.spec_project_dir(&record.spec.folder)?;
        private_dir(&project.join("held-out"))?;
        private_dir(&project.join("verification"))?;
        let slug = record.spec.name.clone();
        let branch = build::branch(&slug, &milestone, part);
        let details = self.specs.details(id, &milestone).map_err(spec_err)?;
        let first = build::builder_prompt(prompt, &details);
        let kind = self.spec_kind(&record);
        let (workspace_id, folder) = self.spec_workspace(&record.spec.folder)?;
        let base = self.milestone_base(id, &milestone, &folder)?;
        let mut plan = crate::git::plan(&folder, &branch, "", None).map_err(StateError::Invalid)?;
        plan.start = Some(base);
        // A repo of its own, not a worktree: it shares no git dir (config,
        // hooks, refs) with the spec's folder, which stays wholly masked.
        let worktree = crate::git::clone_guarded(&folder, &plan).map_err(HubError::Internal)?;
        // Whatever the hub runs there from now on runs in its sandbox.
        crate::confine::set(&worktree.path, self.builder_git_sandbox(id));
        let started = self.create_session(CreateSession {
            workspace_id,
            repo: Some(folder),
            name: Some(self.unique_session_name(&branch)),
            kind,
            prompt: Some(first),
            shared_worktree: Some(worktree.clone()),
            spec_builder: Some(id.to_owned()),
            ..CreateSession::default()
        });
        let view = match started {
            Ok(view) => view,
            Err(e) => {
                // Nothing runs in it: undo the cut.
                let _ = crate::git::remove(&worktree, true);
                return Err(e);
            }
        };
        let session = view.record.id.clone();
        self.specs
            .add_builder(&build::Builder {
                spec_id: id.to_owned(),
                milestone: milestone.clone(),
                part: build::kebab(part),
                session_id: session.clone(),
                branch: branch.clone(),
                started_at: now_ms(),
            })
            .map_err(spec_err)?;
        self.spec_build
            .no_sandbox
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(id);
        self.spec_changed(
            id,
            "spec.builder_started",
            Some(&session),
            json!({ "spec": id, "milestone": milestone, "part": part, "branch": branch }),
        );
        self.emit(super::HubEvent::Sessions);
        Ok(json!({ "session": session, "branch": branch, "folder": worktree.path }))
    }

    /// The base commit of `id`'s `milestone` (see
    /// [`crate::specs::SpecStore::milestone_base`]): recorded from `folder`'s
    /// HEAD by the milestone's first writer or builder start.
    fn milestone_base(&self, id: &str, milestone: &str, folder: &Path) -> Result<String, HubError> {
        if let Some(base) = self.specs.recorded_base(id, milestone).map_err(spec_err)? {
            return Ok(base);
        }
        let head =
            match crate::git::guarded_answer(folder, &["rev-parse", "--verify", "HEAD^{commit}"]) {
                Ok((true, head)) if !head.trim().is_empty() => head.trim().to_owned(),
                _ => {
                    return Err(invalid(format!(
                        "{} has no commit to build on",
                        folder.display()
                    )));
                }
            };
        self.specs
            .milestone_base(id, milestone, &head, now_ms())
            .map_err(spec_err)
    }

    /// The sandbox every command the hub runs in a folder of spec
    /// `spec_id`'s builders runs in (see [`crate::confine`]): the
    /// builder's own masks, nothing bound back. `Err` (nothing runs there)
    /// without a working bwrap or the masks.
    pub(super) fn builder_git_sandbox(&self, spec_id: &str) -> crate::confine::Sandbox {
        let program = self.sandbox_program()?;
        let (_, plan) = self.builder_masks(spec_id).map_err(|e| e.to_string())?;
        Ok(build::sandbox_args(&program, &plan))
    }

    /// Confine the folders of builder-lineage session `record` (its cwd
    /// and its worktree) to its spec's sandbox; nothing for another
    /// session.
    pub(super) fn confine_builder(&self, record: &SessionRecord) {
        let Some(spec) = &record.spec_builder else {
            return;
        };
        let sandbox = self.builder_git_sandbox(spec);
        crate::confine::set(&record.cwd, sandbox.clone());
        if let Some(worktree) = &record.worktree {
            crate::confine::set(&worktree.path, sandbox);
        }
    }

    /// Fetch builder `session`'s branch from its own repo into its spec's
    /// folder, as the same branch name there (moved to the builder's
    /// head): `{branch, sha}`. Landing (`fw land BRANCH`) runs in the
    /// spec's folder and needs it there.
    ///
    /// The fetch runs in the spec's folder, guarded; it reads the
    /// builder's repo only through `git upload-pack`, which runs in the
    /// builder's sandbox, since it is the one side that reads that repo's
    /// config. The fetching side runs nothing of the builder's: it takes
    /// objects (checked as they arrive) and moves exactly one ref.
    pub fn spec_builder_fetch(&self, session: &str) -> Result<Value, HubError> {
        let builder = self
            .specs
            .builder_of(session)
            .map_err(spec_err)?
            .ok_or_else(|| invalid(format!("{session} builds no part of a spec")))?;
        let record = self.store().session(session)?.clone();
        let worktree = record
            .worktree
            .clone()
            .filter(crate::git::WorktreeRef::is_clone)
            .ok_or_else(|| invalid(format!("{} has no repo of its own", record.name)))?;
        let spec = self.specs.get(&builder.spec_id).map_err(spec_err)?.spec;
        let sandbox = self.builder_git_sandbox(&builder.spec_id).map_err(|why| {
            invalid(format!(
                "{} cannot be read outside its sandbox: {why}",
                record.name
            ))
        })?;
        let sha = crate::git::fetch_branch(&spec.folder, &worktree.path, &builder.branch, &sandbox)
            .map_err(HubError::Internal)?;
        self.spec_changed(
            &builder.spec_id,
            "spec.builder_fetched",
            Some(session),
            json!({ "spec": builder.spec_id, "milestone": builder.milestone,
                    "branch": builder.branch, "sha": sha }),
        );
        Ok(json!({ "branch": builder.branch, "sha": sha }))
    }

    /// The spec's folder, and what a builder of spec `spec_id` has
    /// hidden: masked dirs and hidden files.
    fn builder_masks(&self, spec_id: &str) -> Result<(PathBuf, build::SandboxPlan), HubError> {
        let spec = self.specs.get(spec_id).map_err(spec_err)?.spec;
        let project = self.spec_project_dir(&spec.folder)?;
        let canonical = |p: &Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
        let mut plan = build::SandboxPlan {
            masks: vec![
                private_dir(&project.join("held-out"))?,
                private_dir(&project.join("verification"))?,
                canonical(&self.options.state_dir),
                // Checks writers run in the spec's folder.
                canonical(&spec.folder),
            ],
            ..build::SandboxPlan::default()
        };
        let env = |name: &str| std::env::var_os(name);
        let claude = self.options.claude_config_dir.clone().or_else(|| {
            crate::agent::claude_config_dir(
                env("CLAUDE_CONFIG_DIR").as_deref(),
                env("HOME").as_deref(),
            )
        });
        if let Some(dir) = claude {
            // Claude Code's name for the folder's transcripts dir, and the
            // `/` and `.` -> `-` form of it where the two differ.
            let folder = spec.folder.to_string_lossy();
            let names = [
                crate::agent::claude_project_dir_name(&spec.folder),
                folder.replace(['/', '.'], "-"),
            ];
            for name in names {
                plan.masks
                    .push(private_dir(&dir.join("projects").join(name))?);
            }
            // Every edited file's versions, and every typed prompt.
            plan.masks.push(private_dir(&dir.join("file-history"))?);
            plan.hidden_files
                .push(existing_file(&dir.join("history.jsonl"))?);
        }
        let codex = self.options.codex_home.clone().or_else(|| {
            crate::agent::codex_home(env("CODEX_HOME").as_deref(), env("HOME").as_deref())
        });
        if let Some(home) = codex.filter(|h| h.is_dir()) {
            // Codex files every conversation under one tree by date.
            plan.masks.push(private_dir(&home.join("sessions"))?);
            plan.hidden_files
                .push(existing_file(&home.join("history.jsonl"))?);
        }
        Ok((spec.folder, plan))
    }

    /// bwrap's argv prefix for a spawn of builder `record` of spec
    /// `spec_id`; refused (no spawn) without a working bwrap, or when its
    /// folder is a masked path, holds one, or lies in one. Its folder is a
    /// repo of its own (or a worktree of one), so no git dir of the spec's
    /// folder is bound back: that folder stays wholly masked.
    pub(super) fn builder_sandbox(
        &self,
        record: &SessionRecord,
        spec_id: &str,
    ) -> Result<Vec<String>, HubError> {
        let program = self.sandbox_program().map_err(|why| {
            invalid(format!(
                "{} builds a spec and runs only sandboxed: {why}",
                record.name
            ))
        })?;
        let (_, mut plan) = self.builder_masks(spec_id)?;
        let canonical = |p: &Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
        let cwd = canonical(&record.cwd);
        let artifacts = canonical(&crate::reports::artifacts_dir(
            &self.options.state_dir,
            &record.id,
        ));
        let socket = self.report_socket();
        let mut keeps = vec![cwd];
        // Its git dir, where its folder is a worktree (a builder's child
        // cut from the builder's repo): checked like the folder.
        if let Some(common) = git_common_dir(&record.cwd) {
            keeps.push(common);
        }
        let inside_ok = [artifacts.clone(), socket.clone()];
        for keep in &keeps {
            if let Some(why) = build::keep_refusal(keep, &plan.masks, &inside_ok) {
                return Err(invalid(format!(
                    "{} cannot start: {why}. A session of a spec's build runs outside the \
                     spec's folder, the hub's state dir, and the held-out and verification dirs",
                    record.name
                )));
            }
        }
        keeps.extend([artifacts, socket]);
        keeps.retain(|k| k.exists());
        plan.keeps = keeps;
        Ok(build::sandbox_args(&program, &plan))
    }

    /// `spec_check` from agent session `session`.
    pub(crate) fn agent_spec_check(
        self: &Arc<Self>,
        session: &str,
        args: &Value,
    ) -> Result<String, HubError> {
        let writes = self.specs.writer_of(session).map_err(spec_err)?;
        if writes.is_empty() {
            return Err(invalid(
                "spec_check is for a spec's checks writer, and this session writes no checks",
            ));
        }
        let submission = build::parse_check(args).map_err(StateError::Invalid)?;
        let spec_id = writes
            .iter()
            .find(|(_, m)| *m == submission.milestone)
            .map(|(s, _)| s.clone())
            .ok_or_else(|| {
                invalid(format!(
                    "you write checks for {}, not {}",
                    writes
                        .iter()
                        .map(|(_, m)| m.as_str())
                        .collect::<Vec<_>>()
                        .join(", "),
                    submission.milestone
                ))
            })?;
        let (record, draft, markdown) = self.approved_spec(&spec_id)?;
        build::held_out_criterion(&draft.body, &submission.milestone, &submission.criterion)
            .map_err(StateError::Invalid)?;
        let base = self
            .specs
            .recorded_base(&spec_id, &submission.milestone)
            .map_err(spec_err)?
            .ok_or_else(|| {
                invalid(format!(
                    "{} has no recorded base: start its writer again",
                    submission.milestone
                ))
            })?;
        let accepted = self
            .specs
            .checks(&spec_id, &submission.milestone)
            .map_err(spec_err)?;
        if accepted.iter().any(|c| c.name == submission.name) {
            return Err(invalid(format!(
                "check {} is already accepted for {}: give a new check another name",
                submission.name, submission.milestone
            )));
        }
        let key = (
            spec_id.clone(),
            submission.milestone.clone(),
            submission.name.clone(),
        );
        if !self
            .spec_build
            .proving
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(key.clone())
        {
            return Err(invalid(format!(
                "check {} is being proven already: wait for its verdict",
                submission.name
            )));
        }
        let written = self.write_check(&record, &submission);
        let (project, path) = match written {
            Ok(found) => found,
            Err(e) => {
                self.spec_build
                    .proving
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .remove(&key);
                return Err(e);
            }
        };
        let sha: String = Sha256::digest(submission.source.as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let name = submission.name.clone();
        let criterion = submission.criterion.clone();
        let proof = Proof {
            writer: session.to_owned(),
            spec_id: spec_id.clone(),
            slug: record.spec.name.clone(),
            folder: record.spec.folder.clone(),
            milestone: submission.milestone.clone(),
            task: build::task_id(&record.spec.name, &submission.milestone),
            project,
            path,
            sha,
            base,
            markdown,
            submission,
        };
        let hub = Arc::clone(self);
        let spawned = std::thread::Builder::new()
            .name("spec-proof".into())
            .spawn(move || hub.prove(proof));
        if let Err(e) = spawned {
            self.spec_build
                .proving
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&key);
            return Err(HubError::Internal(format!("starting the proof: {e}")));
        }
        self.log_hub_event(
            "spec.check_submitted",
            Some(session),
            json!({ "spec": spec_id, "milestone": key.1, "criterion": criterion, "name": name }),
        );
        Ok(format!(
            "Check {name} ({criterion}) is submitted; the hub is proving it on the base. Its \
             verdict arrives as your next prompt: end your turn now."
        ))
    }

    /// Write `submission`'s source to
    /// `<project>/verification/<task>/<name>` (0755): the project dir and
    /// the file.
    fn write_check(
        &self,
        record: &SpecRecord,
        submission: &build::CheckSubmission,
    ) -> Result<(PathBuf, PathBuf), HubError> {
        use std::os::unix::fs::OpenOptionsExt;
        let project = self.spec_project_dir(&record.spec.folder)?;
        let dir = private_dir(
            &project
                .join("verification")
                .join(build::task_id(&record.spec.name, &submission.milestone)),
        )?;
        let path = dir.join(&submission.name);
        let fail = |e: std::io::Error| HubError::Internal(format!("{}: {e}", path.display()));
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o755)
            .open(&path)
            .map_err(fail)?;
        file.write_all(submission.source.as_bytes()).map_err(fail)?;
        file.sync_all().map_err(fail)?;
        drop(file);
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).map_err(fail)?;
        Ok((project, path))
    }

    /// Run `proof` on the base (waiting for a free slot), register it or
    /// remove it, and tell its writer.
    fn prove(self: Arc<Self>, proof: Proof) {
        {
            let mut running = self
                .spec_build
                .running
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            while *running >= build::MAX_PROOFS {
                running = self
                    .spec_build
                    .freed
                    .wait(running)
                    .unwrap_or_else(PoisonError::into_inner);
            }
            *running += 1;
        }
        // In its own pid namespace where bwrap runs: nothing it starts
        // outlives it, not even what left its process group.
        let jail = self
            .sandbox_program()
            .ok()
            .filter(|bwrap| jail_works(bwrap));
        let (end, output) = run_proof(
            jail.as_deref(),
            &self.options.state_dir,
            &proof.folder,
            &proof.base,
            &proof.path,
            self.options.spec_proof_timeout,
        );
        {
            let mut running = self
                .spec_build
                .running
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            *running -= 1;
            self.spec_build.freed.notify_one();
        }
        let sub = &proof.submission;
        let verdict = if end.accepted() {
            self.register(&proof).map(|()| end.clone())
        } else {
            Ok(end.clone())
        };
        let (end, output) = match verdict {
            Ok(end) => (end, output),
            Err(why) => (
                ProofEnd::Unrun(format!("registering it failed: {why}")),
                output,
            ),
        };
        if !end.accepted() {
            let _ = std::fs::remove_file(&proof.path);
        }
        self.spec_build
            .proving
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&(
                proof.spec_id.clone(),
                proof.milestone.clone(),
                sub.name.clone(),
            ));
        let prompt = build::proof_prompt(&sub.name, &sub.criterion, &proof.task, &end, &output);
        if let Err(e) = self.send_or_queue(&proof.writer, &prompt) {
            eprintln!(
                "fw hub: spec {}: telling its writer about check {}: {e}",
                proof.slug, sub.name
            );
        }
        self.spec_changed(
            &proof.spec_id,
            if end.accepted() {
                "spec.check_accepted"
            } else {
                "spec.check_refused"
            },
            Some(&proof.writer),
            json!({ "spec": proof.spec_id, "milestone": proof.milestone,
                    "criterion": sub.criterion, "name": sub.name, "end": end.words() }),
        );
    }

    /// Append `proof`'s grader to its task's held-out registration and
    /// keep the check; the registration is put back if keeping fails.
    fn register(&self, proof: &Proof) -> Result<(), String> {
        let _one = self
            .spec_build
            .registry
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let dir = proof.project.join("held-out");
        let file = dir.join(format!("{}.json", proof.task));
        let before = std::fs::read(&file).ok();
        let body = build::registry_with(before.as_deref(), &proof.path, &proof.submission.name)?;
        write_atomic(&file, &body)?;
        let sub = &proof.submission;
        let check = build::AcceptedCheck {
            spec_id: proof.spec_id.clone(),
            milestone: proof.milestone.clone(),
            criterion: sub.criterion.clone(),
            name: sub.name.clone(),
            path: proof.path.clone(),
            sha: proof.sha.clone(),
            bindings: sub.bindings.clone(),
            fixtures: sub.fixtures.clone(),
            accepted_at: now_ms(),
        };
        let details = build::details_of(&proof.markdown, &sub.bindings, &sub.fixtures);
        if let Err(e) = self.specs.accept_check(&check, &details) {
            let _ = match &before {
                Some(bytes) => write_atomic(&file, bytes),
                None => std::fs::remove_file(&file).map_err(|e| e.to_string()),
            };
            return Err(e.to_string());
        }
        Ok(())
    }

    /// The accepted checks of `id`'s `milestone` (never their source).
    pub fn spec_checks(
        &self,
        id: &str,
        milestone: &str,
    ) -> Result<Vec<build::AcceptedCheck>, HubError> {
        self.specs.checks(id, milestone).map_err(spec_err)
    }

    /// The `spec:<id>` holds of specs waiting on bwrap.
    pub(super) fn sandbox_holds(&self) -> Vec<Hold> {
        let held: Vec<(String, i64)> = self
            .spec_build
            .no_sandbox
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .map(|(id, since)| (id.clone(), *since))
            .collect();
        held.into_iter()
            .filter_map(|(id, since)| {
                let spec = self.specs.get(&id).ok()?.spec;
                Some(Hold {
                    id: format!("spec:{id}"),
                    kind: HoldKind::Spec,
                    cause: spec.name.clone(),
                    session: None,
                    session_name: None,
                    folder: Some(spec.folder.clone()),
                    question: "bwrap is unavailable: the checks can't be hidden on this host, so \
                               no builder starts. Install bubblewrap, then start the build again."
                        .to_owned(),
                    recommendation: None,
                    answers: Vec::new(),
                    since,
                })
            })
            .collect()
    }

    /// Why builder-lineage session `caller` may not call `tool` with
    /// `args`: what would reach check source outside its sandbox.
    pub(super) fn builder_fenced(&self, caller: &str, tool: &str, args: &Value) -> Option<String> {
        let spec = self.store().session(caller).ok()?.spec_builder.clone()?;
        let given = |key: &str| {
            args.get(key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|v| !v.is_empty())
        };
        match tool {
            t if t == mcp::SPEC_CHECK_TOOL => {
                Some("a builder submits no checks: only the spec's checks writer does".into())
            }
            t if t == mcp::WATCH_TOOL && given("check").is_some() => Some(
                "a builder's watch runs no check: the hub would run it outside your sandbox".into(),
            ),
            t if t == mcp::WATCH_TOOL
                && given("filter")
                    .is_some_and(|f| f.split_whitespace().next() != Some("children")) =>
            {
                Some("a builder watches only its children (filter \"children ...\")".into())
            }
            t if t == mcp::START_TOOL && given("machine").is_some() => {
                Some("a builder starts sessions on this machine only, inside its sandbox".into())
            }
            t if t == mcp::START_TOOL && given("folder").is_some() => {
                // Its child runs in that folder: bound back into the
                // sandbox, it would undo a mask.
                let folder = Path::new(given("folder")?);
                let folder = folder
                    .canonicalize()
                    .unwrap_or_else(|_| folder.to_path_buf());
                match self.builder_masks(&spec) {
                    Ok((_, plan)) => build::keep_refusal(&folder, &plan.masks, &[])
                        .map(|why| format!("a builder's session cannot start there: {why}")),
                    Err(e) => Some(format!("a builder's session cannot start now: {e}")),
                }
            }
            t if t == mcp::MESSAGE_TOOL || t == mcp::STATUS_TOOL => {
                let to = given("to")?;
                let target = {
                    let store = self.store();
                    crate::script::find_by(
                        store.sessions(),
                        |s| (s.id.as_str(), s.name.as_str()),
                        to,
                        "session",
                    )
                    .ok()
                    .flatten()?
                    .id
                    .clone()
                };
                let writer = self.specs.writer_of(&target).is_ok_and(|w| !w.is_empty());
                writer.then(|| {
                    "a builder does not reach a checks writer: the checks stay hidden from you"
                        .into()
                })
            }
            _ => None,
        }
    }
}

/// `file`, created empty (owner-only) where missing so a bind finds it.
fn existing_file(file: &Path) -> Result<PathBuf, HubError> {
    use std::os::unix::fs::OpenOptionsExt;
    if let Some(dir) = file.parent() {
        private_dir(dir)?;
    }
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(file)
        .map_err(|e| HubError::Internal(format!("{}: {e}", file.display())))?;
    Ok(file.canonicalize().unwrap_or_else(|_| file.to_path_buf()))
}

/// The canonical common git dir of the repo `dir` is in, asked with
/// hooks and planted config off.
fn git_common_dir(dir: &Path) -> Option<PathBuf> {
    match crate::git::guarded_answer(
        dir,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    ) {
        Ok((true, common)) if !common.trim().is_empty() => {
            let common = PathBuf::from(common.trim());
            Some(common.canonicalize().unwrap_or(common))
        }
        _ => None,
    }
}

/// Write `bytes` to `file` through a temporary file and a rename.
fn write_atomic(file: &Path, bytes: &[u8]) -> Result<(), String> {
    let dir = file
        .parent()
        .ok_or_else(|| format!("{} has no parent", file.display()))?;
    std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let tmp = dir.join(format!(
        ".{}.{}.tmp",
        file.file_name().and_then(|n| n.to_str()).unwrap_or("file"),
        crate::state::new_id()
    ));
    std::fs::write(&tmp, bytes).map_err(|e| format!("{}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, file).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("{}: {e}", file.display())
    })
}

/// Run `script` with a throwaway detached worktree of `folder` at `base` as
/// its working directory, for at most `timeout`: how it ended and the
/// last [`build::OUTPUT_TAIL`] bytes of its output. The worktree lives
/// under the hub's state dir and is removed after. With `jail` (bwrap)
/// the script runs in a pid namespace of its own, so all it started dies
/// with it.
fn run_proof(
    jail: Option<&Path>,
    state_dir: &Path,
    folder: &Path,
    base: &str,
    script: &Path,
    timeout: Duration,
) -> (ProofEnd, String) {
    let id = crate::state::new_id();
    let root = state_dir.join("spec-proofs");
    if let Err(e) = std::fs::create_dir_all(&root) {
        return (
            ProofEnd::Unrun(format!("{}: {e}", root.display())),
            String::new(),
        );
    }
    let tree = root.join(&id);
    let tree_arg = tree.to_string_lossy().into_owned();
    match crate::git::guarded_answer(folder, &["worktree", "add", "--detach", &tree_arg, base]) {
        Ok((true, _)) => {}
        Ok((false, out)) | Err(out) => {
            return (
                ProofEnd::Unrun(format!("no worktree of the base: {out}")),
                String::new(),
            );
        }
    }
    let out_path = root.join(format!("{id}.out"));
    let end = run_bounded(jail, script, &tree, &out_path, timeout);
    let _ = std::fs::remove_file(started_file(&out_path));
    let output = std::fs::read(&out_path)
        .map(|bytes| build::tail(&bytes, build::OUTPUT_TAIL))
        .unwrap_or_default();
    let _ = std::fs::remove_file(&out_path);
    let removed = crate::git::guarded_answer(folder, &["worktree", "remove", "--force", &tree_arg]);
    if !matches!(removed, Ok((true, _))) {
        let _ = std::fs::remove_dir_all(&tree);
        let _ = crate::git::guarded_answer(folder, &["worktree", "prune"]);
    }
    (end, output)
}

/// Config every git the proof runs takes from its environment.
const PROOF_GIT_ENV: [(&str, &str); 5] = [
    ("GIT_CONFIG_COUNT", "2"),
    ("GIT_CONFIG_KEY_0", "core.hooksPath"),
    ("GIT_CONFIG_VALUE_0", "/dev/null"),
    ("GIT_CONFIG_KEY_1", "core.fsmonitor"),
    ("GIT_CONFIG_VALUE_1", "false"),
];

/// bwrap's arguments jailing a proof in its own pid namespace.
const JAIL_ARGS: [&str; 8] = [
    "--dev-bind",
    "/",
    "/",
    "--die-with-parent",
    "--unshare-pid",
    "--proc",
    "/proc",
    "--new-session",
];

/// Whether `bwrap` can jail a proof here.
fn jail_works(bwrap: &Path) -> bool {
    std::process::Command::new(bwrap)
        .args(JAIL_ARGS)
        .args(["--", "true"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// The file a jailed proof's shell creates once it runs: beside `out`.
fn started_file(out: &Path) -> PathBuf {
    out.with_extension("started")
}

/// Run `script` in `cwd`, its output to `out`, killing its process group
/// past `timeout`. With `jail` (bwrap) it runs as the only program of a
/// fresh pid namespace that dies with bwrap: its exit, or the kill past
/// `timeout`, takes down every descendant, `setsid` or not.
fn run_bounded(
    jail: Option<&Path>,
    script: &Path,
    cwd: &Path,
    out: &Path,
    timeout: Duration,
) -> ProofEnd {
    use std::os::unix::process::CommandExt;
    let file = match std::fs::File::create(out) {
        Ok(file) => file,
        Err(e) => return ProofEnd::Unrun(format!("{}: {e}", out.display())),
    };
    let err = match file.try_clone() {
        Ok(err) => err,
        Err(e) => return ProofEnd::Unrun(e.to_string()),
    };
    let started = started_file(out);
    let _ = std::fs::remove_file(&started);
    let mut command = match jail {
        Some(bwrap) => {
            // bwrap failing exits 1 like an accepted check: the script
            // ran only if the shell inside marked it started. An exec
            // failure there is 126 or 127, never 1.
            let mut command = std::process::Command::new(bwrap);
            command
                .args(JAIL_ARGS)
                .arg("--chdir")
                .arg(cwd)
                .args(["--", "/bin/sh", "-c", ": > \"$1\" && exec \"$0\""])
                .arg(script)
                .arg(&started);
            command
        }
        None => std::process::Command::new(script),
    };
    // Git the check runs runs no hook or fsmonitor either.
    for (name, value) in PROOF_GIT_ENV {
        command.env(name, value);
    }
    let child = command
        .current_dir(cwd)
        .stdin(std::process::Stdio::null())
        .stdout(file)
        .stderr(err)
        .process_group(0)
        .spawn();
    let mut child = match child {
        Ok(child) => child,
        Err(e) => return ProofEnd::Unrun(e.to_string()),
    };
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(_)) if jail.is_some() && !started.exists() => {
                return ProofEnd::Unrun(
                    "the pid-namespace sandbox did not start it (see the output)".into(),
                );
            }
            Ok(Some(status)) => return ProofEnd::Exited(status.code()),
            Ok(None) if Instant::now() >= deadline => {
                if let Ok(pid) = i32::try_from(child.id()) {
                    // SAFETY: kill(2) on the process group this child leads.
                    unsafe {
                        libc::kill(-pid, libc::SIGKILL);
                    }
                }
                let _ = child.kill();
                let _ = child.wait();
                return ProofEnd::TimedOut(timeout);
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
            Err(e) => return ProofEnd::Unrun(e.to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git(dir: &Path, args: &[&str]) {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(["-c", "commit.gpgsign=false"])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
    }

    fn script(path: &Path, body: &str) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(path, body).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// The jail where this host has one.
    fn jail() -> Option<PathBuf> {
        let bwrap =
            crate::agent::resolve_program(build::BWRAP, std::env::var_os("PATH").as_deref())?;
        jail_works(&bwrap).then_some(bwrap)
    }

    /// Pids whose argv holds `mark`.
    fn running(mark: &str) -> Vec<i32> {
        let Ok(dir) = std::fs::read_dir("/proc") else {
            return Vec::new();
        };
        dir.filter_map(|e| {
            let entry = e.ok()?;
            let pid: i32 = entry.file_name().to_str()?.parse().ok()?;
            let argv = std::fs::read(entry.path().join("cmdline")).ok()?;
            String::from_utf8_lossy(&argv).contains(mark).then_some(pid)
        })
        .collect()
    }

    /// Wait up to 5 s for no process to hold `mark`; kill what is left.
    fn gone(mark: &str) -> bool {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if running(mark).is_empty() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        for pid in running(mark) {
            // SAFETY: kill(2) on a test's own leftover.
            unsafe {
                libc::kill(pid, libc::SIGKILL);
            }
        }
        false
    }

    #[test]
    fn a_proof_runs_no_hook_fsmonitor_or_config_a_builder_planted() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        git(&repo, &["commit", "-q", "--allow-empty", "-m", "base"]);
        let base = crate::git::commit_id(&repo, "HEAD").unwrap();
        // The branch moves on; the proof stays on the base.
        git(&repo, &["commit", "-q", "--allow-empty", "-m", "later"]);
        let ran = tmp.path().join("ran");
        let planted = format!("#!/bin/sh\necho \"$0\" >> '{}'\n", ran.display());
        // What a builder could write into the git dir it shares: a hook,
        // another hooks dir, an fsmonitor command.
        script(&repo.join(".git/hooks/post-checkout"), &planted);
        let other = tmp.path().join("other-hooks");
        std::fs::create_dir(&other).unwrap();
        script(&other.join("post-checkout"), &planted);
        let monitor = tmp.path().join("monitor");
        script(&monitor, &planted);
        git(
            &repo,
            &["config", "core.hooksPath", other.to_str().unwrap()],
        );
        git(
            &repo,
            &["config", "core.fsmonitor", monitor.to_str().unwrap()],
        );
        let check = tmp.path().join("check.sh");
        script(
            &check,
            &format!(
                "#!/bin/sh\ngit status --short >/dev/null\n\
                 test \"$(git rev-parse HEAD)\" = {base} || exit 3\nexit 1\n"
            ),
        );
        let state = tmp.path().join("state");
        let (end, output) = run_proof(None, &state, &repo, &base, &check, Duration::from_secs(60));
        assert_eq!(end, ProofEnd::Exited(Some(1)), "{output}");
        assert!(
            !ran.exists(),
            "planted code ran: {}",
            std::fs::read_to_string(&ran).unwrap_or_default()
        );
        // The throwaway tree is gone.
        assert_eq!(
            std::fs::read_dir(state.join("spec-proofs"))
                .unwrap()
                .count(),
            0
        );
    }

    #[test]
    fn a_jailed_proof_takes_setsid_descendants_down() {
        let Some(bwrap) = jail() else {
            eprintln!("skipped: bwrap cannot jail here");
            return;
        };
        let tmp = tempfile::tempdir().unwrap();
        let out = tmp.path().join("out");
        for (name, tail, timeout) in [
            ("hangs", "sleep 600\n", Duration::from_secs(1)),
            ("exits", "exit 1\n", Duration::from_secs(60)),
        ] {
            let mark = format!("fw-proof-escapee-{name}-{}", crate::state::new_id());
            let check = tmp.path().join(format!("{name}.sh"));
            script(
                &check,
                &format!(
                    "#!/bin/sh\nsetsid sh -c 'while :; do sleep 1; done' {mark} &\n\
                     sleep 0.3\n{tail}"
                ),
            );
            let end = run_bounded(Some(&bwrap), &check, tmp.path(), &out, timeout);
            if name == "hangs" {
                assert!(matches!(end, ProofEnd::TimedOut(_)), "{end:?}");
            } else {
                assert_eq!(end, ProofEnd::Exited(Some(1)));
            }
            assert!(
                gone(&mark),
                "{name}: a setsid descendant outlived the proof"
            );
        }
        // bwrap's own failure is no accepted exit 1.
        let end = run_bounded(
            Some(&bwrap),
            &tmp.path().join("missing.sh"),
            tmp.path(),
            &out,
            Duration::from_secs(60),
        );
        assert!(!end.accepted(), "{end:?}");
    }
}

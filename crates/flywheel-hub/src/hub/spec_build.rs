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
        let id = match crate::git::git_answer(folder, &["config", "--get", "flywheel.projectid"]) {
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
        let head =
            match crate::git::git_answer(&folder, &["rev-parse", "--verify", "HEAD^{commit}"]) {
                Ok((true, head)) if !head.is_empty() => head,
                _ => {
                    return Err(invalid(format!(
                        "{} has no commit to build on",
                        folder.display()
                    )));
                }
            };
        let mut plan = crate::git::plan(&folder, &branch, "", None).map_err(StateError::Invalid)?;
        plan.start = Some(head);
        let worktree = crate::git::create(&folder, &plan).map_err(HubError::Internal)?;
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

    /// bwrap's argv prefix for a spawn of builder `record` of spec
    /// `spec_id`; refused (no spawn) without a working bwrap.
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
        let spec = self.specs.get(spec_id).map_err(spec_err)?.spec;
        let project = self.spec_project_dir(&spec.folder)?;
        let canonical = |p: &Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
        let mut masks = vec![
            private_dir(&project.join("held-out"))?,
            private_dir(&project.join("verification"))?,
            canonical(&self.options.state_dir),
            // Checks writers run in the spec's folder.
            canonical(&spec.folder),
        ];
        if let Some(dir) = self.options.claude_config_dir.as_deref() {
            // Claude Code's name for the folder's transcripts dir, and the
            // `/` and `.` -> `-` form of it where the two differ.
            let folder = spec.folder.to_string_lossy();
            let names = [
                crate::agent::claude_project_dir_name(&spec.folder),
                folder.replace(['/', '.'], "-"),
            ];
            for name in names {
                masks.push(private_dir(&dir.join("projects").join(name))?);
            }
        }
        if let Some(home) = self.options.codex_home.as_deref().filter(|h| h.is_dir()) {
            // Codex files every conversation under one tree by date.
            masks.push(private_dir(&home.join("sessions"))?);
        }
        let mut keeps = vec![
            canonical(&record.cwd),
            canonical(&crate::reports::artifacts_dir(
                &self.options.state_dir,
                &record.id,
            )),
            self.report_socket(),
        ];
        if let Ok((true, common)) = crate::git::git_answer(
            &record.cwd,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        ) {
            keeps.push(canonical(Path::new(common.trim())));
        }
        keeps.retain(|k| k.exists());
        Ok(build::sandbox_args(&program, &masks, &keeps))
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
        let (end, output) = run_proof(
            &self.options.state_dir,
            &proof.folder,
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
        self.store().session(caller).ok()?.spec_builder.as_ref()?;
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

/// Run `script` with a throwaway detached worktree of `folder`'s HEAD as
/// its working directory, for at most `timeout`: how it ended and the
/// last [`build::OUTPUT_TAIL`] bytes of its output. The worktree lives
/// under the hub's state dir and is removed after.
fn run_proof(
    state_dir: &Path,
    folder: &Path,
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
    match crate::git::git_answer(folder, &["worktree", "add", "--detach", &tree_arg, "HEAD"]) {
        Ok((true, _)) => {}
        Ok((false, out)) | Err(out) => {
            return (
                ProofEnd::Unrun(format!("no worktree of the base: {out}")),
                String::new(),
            );
        }
    }
    let out_path = root.join(format!("{id}.out"));
    let end = run_bounded(script, &tree, &out_path, timeout);
    let output = std::fs::read(&out_path)
        .map(|bytes| build::tail(&bytes, build::OUTPUT_TAIL))
        .unwrap_or_default();
    let _ = std::fs::remove_file(&out_path);
    let removed = crate::git::git_answer(folder, &["worktree", "remove", "--force", &tree_arg]);
    if !matches!(removed, Ok((true, _))) {
        let _ = std::fs::remove_dir_all(&tree);
        let _ = crate::git::git_answer(folder, &["worktree", "prune"]);
    }
    (end, output)
}

/// Run `script` in `cwd`, its output to `out`, killing its process group
/// past `timeout`.
fn run_bounded(script: &Path, cwd: &Path, out: &Path, timeout: Duration) -> ProofEnd {
    use std::os::unix::process::CommandExt;
    let file = match std::fs::File::create(out) {
        Ok(file) => file,
        Err(e) => return ProofEnd::Unrun(format!("{}: {e}", out.display())),
    };
    let err = match file.try_clone() {
        Ok(err) => err,
        Err(e) => return ProofEnd::Unrun(e.to_string()),
    };
    let child = std::process::Command::new(script)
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

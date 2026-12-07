use super::{CreateFanout, Fanout, GraderInput, GraderSpec};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

pub const MAX_GOAL_CHARS: usize = 600;
pub const PROMOTED_TAG: &str = "hub-fanout";

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeedContext {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub relevant: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub references: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub constraints: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub non_goals: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub edge_cases: Vec<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub notes: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskOrigin {
    pub folder: PathBuf,
    pub task_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase: Option<String>,
    pub goal: String,
    pub digest: String,
    #[serde(default)]
    pub held_out: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub not_run: Vec<String>,
    #[serde(default)]
    pub context: SeedContext,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    #[serde(default)]
    pub prompt_seeded: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub repo_protect: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Promotion {
    pub task_id: String,
    pub phase: String,
    pub path: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reference: Option<String>,
    pub at: DateTime<Utc>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PromotedState {
    Active,
    Archived,
    Gone,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PromotedView {
    #[serde(flatten)]
    pub promotion: Promotion,
    pub state: PromotedState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current: Option<PathBuf>,
}

impl Promotion {
    pub fn view(&self) -> PromotedView {
        let (state, current) = if self.path.is_file() {
            (PromotedState::Active, Some(self.path.clone()))
        } else {
            match self.archived() {
                Some(path) => (PromotedState::Archived, Some(path)),
                None => (PromotedState::Gone, None),
            }
        };
        PromotedView {
            promotion: self.clone(),
            state,
            current,
        }
    }

    fn archived(&self) -> Option<PathBuf> {
        let file = self.path.file_name()?;
        let phase_dir = self.path.parent()?;
        let active = phase_dir.parent()?;
        if active.file_name()? != "active" {
            return None;
        }
        let archive = active.parent()?.join("archive");
        let mut found: Option<(u64, PathBuf)> = None;
        for entry in std::fs::read_dir(&archive).ok()?.filter_map(Result::ok) {
            let name = entry.file_name().to_string_lossy().into_owned();
            let rank = if name == self.phase {
                1
            } else {
                match name
                    .strip_prefix(&self.phase)
                    .and_then(|rest| rest.strip_prefix('-'))
                    .and_then(|n| n.parse::<u64>().ok())
                {
                    Some(n) => n,
                    None => continue,
                }
            };
            let path = entry.path().join(file);
            if path.is_file() && found.as_ref().is_none_or(|(best, _)| rank > *best) {
                found = Some((rank, path));
            }
        }
        found.map(|(_, path)| path)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskDraft {
    pub task_id: String,
    pub phase: Option<String>,
    pub goal: String,
    pub notes: String,
    #[serde(default)]
    pub relevant: Vec<String>,
    pub constraints: Vec<String>,
    pub references: Vec<String>,
    #[serde(default)]
    pub non_goals: Vec<String>,
    #[serde(default)]
    pub edge_cases: Vec<String>,
    pub tags: Vec<String>,
    pub graders: Vec<GraderSpec>,
    #[serde(default)]
    pub protect: Vec<String>,
    #[serde(default)]
    pub prerequisites: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskFilePlan {
    pub folder: PathBuf,
    pub path: PathBuf,
    pub relative: String,
    pub task_id: String,
    pub phase: String,
    pub new_phase: bool,
    pub phases: Vec<String>,
    pub contents: String,
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskWritten {
    pub path: PathBuf,
    pub relative: String,
    pub task_id: String,
    pub phase: String,
    pub listed: bool,
    #[serde(default)]
    pub queue: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskSeed {
    pub folder: PathBuf,
    pub task_id: String,
    pub phase: Option<String>,
    pub goal: String,
    pub prompt: String,
    pub digest: String,
    pub graders: Vec<GraderSpec>,
    pub held_out: Vec<GraderSpec>,
    pub not_run: Vec<String>,
    pub context: SeedContext,
    pub tags: Vec<String>,
    pub protect: Vec<String>,
    pub repo_protect: Vec<String>,
    pub protect_skipped: Vec<String>,
}

pub fn constraint_line(path: &str) -> String {
    format!(
        "Leave `{path}` unchanged: the fan-out this task came from failed any candidate that \
         changed it."
    )
}

pub fn protected_in_constraint(line: &str) -> Option<&str> {
    let rest = line.strip_prefix("Leave `")?;
    let (path, tail) = rest.split_once('`')?;
    (tail.starts_with(" unchanged") && !path.trim().is_empty()).then_some(path)
}

impl TaskSeed {
    pub fn redacted(&self) -> serde_json::Value {
        serde_json::json!({
            "folder": self.folder,
            "task_id": self.task_id,
            "phase": self.phase,
            "goal": self.goal,
            "prompt": self.prompt,
            "digest": self.digest,
            "graders": self.graders,
            "held_out": self
                .held_out
                .iter()
                .enumerate()
                .map(|(i, g)| g.name.clone().unwrap_or_else(|| format!("held-out {}", i + 1)))
                .collect::<Vec<_>>(),
            "not_run": self.not_run,
            "protect": self.protect,
            "protect_skipped": self.protect_skipped,
        })
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct PromoteRequest {
    #[serde(default)]
    pub task_id: Option<String>,
    #[serde(default)]
    pub phase: Option<String>,
    #[serde(default)]
    pub goal: Option<String>,
    #[serde(default)]
    pub reference: Option<String>,
    #[serde(default)]
    pub dry_run: bool,
    #[serde(default)]
    pub confirm: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Drafted {
    pub draft: TaskDraft,
    pub reference: Option<String>,
    pub warnings: Vec<String>,
}

pub fn slug(text: &str, max: usize) -> String {
    let mut slug = String::new();
    for c in text.chars() {
        if c.is_ascii_alphanumeric() {
            slug.push(c.to_ascii_lowercase());
        } else if !slug.is_empty() && !slug.ends_with('-') {
            slug.push('-');
        }
        if slug.len() >= max {
            break;
        }
    }
    slug.trim_matches('-').to_owned()
}

pub fn default_goal(prompt: &str) -> String {
    let line = prompt
        .lines()
        .map(|l| l.trim().trim_start_matches('#').trim())
        .find(|l| !l.is_empty())
        .unwrap_or_default();
    cut_words(&line.split_whitespace().collect::<Vec<_>>().join(" "))
}

fn cut_words(text: &str) -> String {
    if text.chars().count() <= MAX_GOAL_CHARS {
        return text.to_owned();
    }
    let head: String = text.chars().take(MAX_GOAL_CHARS - 3).collect();
    let cut = head.rfind(' ').map_or(head.as_str(), |at| &head[..at]);
    format!("{}...", cut.trim_end())
}

fn reference_of(
    fanout: &Fanout,
    request: &PromoteRequest,
    leader: Option<&str>,
) -> Result<Option<(String, String)>, String> {
    let named = request.reference.as_deref().map(str::trim);
    let label = match named {
        Some("" | "none") => return Ok(None),
        Some(label) => label.to_owned(),
        None => match (&fanout.winner, leader) {
            (Some(winner), _) => {
                return Ok(Some((winner.label.clone(), winner.head.clone())));
            }
            (None, Some(leader)) => leader.to_owned(),
            (None, None) => return Ok(None),
        },
    };
    if let Some(winner) = fanout.winner.as_ref().filter(|w| w.label == label) {
        return Ok(Some((label, winner.head.clone())));
    }
    let candidate = fanout.candidate(&label).ok_or_else(|| {
        format!(
            "fan-out {:?} has no candidate {label:?}; its candidates: {}",
            fanout.name,
            fanout
                .candidates
                .iter()
                .map(|c| c.label.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        )
    })?;
    match candidate.grade.as_ref() {
        Some(grade) if grade.passed && !grade.no_change() => match &grade.head {
            Some(head) => Ok(Some((label, head.clone()))),
            None => Err(format!("{label}'s passing grading recorded no commit")),
        },
        _ => Err(format!(
            "{label} has no passing grading with a commit: only a passing candidate's work is a \
             reference"
        )),
    }
}

pub fn draft(
    fanout: &Fanout,
    request: &PromoteRequest,
    leader: Option<&str>,
) -> Result<Drafted, String> {
    let origin = fanout.origin.as_ref();
    let named_id = request
        .task_id
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty());
    if let (Some(origin), None) = (origin, named_id) {
        return Err(format!(
            "fan-out {:?} came from flywheel task {}, which stays the durable task: to verify \
             it through the loop, run `fw worker` in {} (the Flywheel panel's Start worker); to \
             write a separate task anyway, name its id (--task-id)",
            fanout.name,
            origin.task_id,
            origin.folder.display()
        ));
    }
    let goal = request
        .goal
        .as_deref()
        .map(str::trim)
        .filter(|g| !g.is_empty())
        .map(cut_words)
        .or_else(|| origin.map(|o| o.goal.clone()))
        .unwrap_or_else(|| default_goal(&fanout.prompt));
    if goal.trim().is_empty() {
        return Err("the task needs a goal: name one (the prompt has no text line)".into());
    }
    let tag = &fanout.id[..fanout.id.len().min(4)];
    let task_id = match named_id {
        Some(id) => id.to_owned(),
        None => {
            let base = slug(&fanout.name, 40);
            let base = if base.is_empty() {
                "fanout".to_owned()
            } else {
                base
            };
            format!("{base}-{tag}")
        }
    };
    let phase = request
        .phase
        .as_deref()
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(str::to_owned);
    let graders: Vec<GraderSpec> = fanout
        .graders
        .iter()
        .filter(|g| !g.held_out)
        .map(|g| GraderSpec {
            run: g.run.clone(),
            name: g.name.clone(),
            held_out: false,
        })
        .collect();
    if graders.is_empty() {
        return Err(
            "every grader of this fan-out is held out: a task needs a command grader its \
             worker runs (held-out graders stay in the held-out registry)"
                .into(),
        );
    }
    let mut warnings = Vec::new();
    let held = fanout.graders.len() - graders.len();
    if held > 0 {
        let (s, v) = if held == 1 { ("", "s") } else { ("s", "") };
        warnings.push(match origin.map(|o| o.task_id.as_str()) {
            Some(origin) if origin != task_id => format!(
                "{held} held-out grader{s} stay{v} out of the task file: registered for task \
                 {origin}, so they gate {origin}, not {task_id} (register them for {task_id} \
                 with /fw-verify to gate it too)"
            ),
            _ => format!(
                "{held} held-out grader{s} stay{v} out of the task file: the held-out gate runs \
                 only what is registered for {task_id} in the project's held-out dir (/fw-verify)"
            ),
        });
    }
    if let Some(origin) = origin
        && !origin.not_run.is_empty()
    {
        warnings.push(format!(
            "task {}'s other graders ({}) are not copied: the hub never ran them",
            origin.task_id,
            origin.not_run.join(", ")
        ));
    }
    let reference = reference_of(fanout, request, leader)?;
    if fanout.winner.is_none()
        && request.reference.is_none()
        && let Some((label, _)) = &reference
    {
        warnings.push(format!(
            "no winner picked: the reference is the leader, {label} (name another with \
             --reference, or --reference none)"
        ));
    }
    if reference.is_none() && request.reference.is_none() {
        let passing: Vec<&str> = fanout
            .candidates
            .iter()
            .filter(|c| {
                c.grade
                    .as_ref()
                    .is_some_and(|g| g.passed && !g.no_change() && g.head.is_some())
            })
            .map(|c| c.label.as_str())
            .collect();
        if let Some(first) = passing.first() {
            warnings.push(format!(
                "no winner picked, so no reference commit: {} passed every grader (name one \
                 with --reference {first}, or the Reference commit choice)",
                passing.join(", ")
            ));
        }
    }
    let carried = origin.filter(|o| o.prompt_seeded).map(|o| &o.context);
    let mut context = carried.cloned().unwrap_or_default();
    if carried.is_none() {
        if let Some(o) = origin {
            context.relevant.clone_from(&o.context.relevant);
        }
        context.notes = format!(
            "Promoted from the hub's verified fan-out \"{name}\" ({id}, base {base} at \
             {base_sha}). The prompt its agents got:\n\n{prompt}",
            name = fanout.name,
            id = &fanout.id[..fanout.id.len().min(8)],
            base = fanout.base,
            base_sha = &fanout.base_sha[..fanout.base_sha.len().min(12)],
            prompt = fanout.prompt.trim_end(),
        );
    }
    if let Some((label, head)) = &reference {
        let candidate = fanout.candidate(label);
        let branch = candidate.map_or("", |c| c.worktree.branch.as_str());
        let agent = candidate.map_or_else(String::new, |c| match &c.launch.model {
            Some(model) => format!(", {}:{model}", c.kind.as_str()),
            None => format!(", {}", c.kind.as_str()),
        });
        let seeded = origin.map_or_else(String::new, |o| {
            format!(" (seeded from flywheel task {})", o.task_id)
        });
        context.references.push(format!(
            "Commit {head} (branch {branch}, fan-out candidate {label}{agent}) passed every \
             grader of the hub fan-out \"{name}\"{seeded} from {base} at {base_sha}. It is \
             prior work to consult (`git show {short}`), not the solution to copy: this task \
             must pass its graders on its own.",
            name = fanout.name,
            base = fanout.base,
            base_sha = &fanout.base_sha[..fanout.base_sha.len().min(12)],
            short = &head[..head.len().min(12)],
        ));
    }
    let repo_protect = origin.map_or(&[][..], |o| o.repo_protect.as_slice());
    for path in &fanout.protect {
        let line = constraint_line(path);
        let stated = context
            .constraints
            .iter()
            .any(|c| protected_in_constraint(c) == Some(path.as_str()));
        if !repo_protect.contains(path) && !stated {
            context.constraints.push(line);
        }
    }
    let mut tags = origin.map(|o| o.tags.clone()).unwrap_or_default();
    if !tags.iter().any(|t| t == PROMOTED_TAG) {
        tags.push(PROMOTED_TAG.to_owned());
    }
    Ok(Drafted {
        draft: TaskDraft {
            task_id,
            phase,
            goal,
            notes: context.notes,
            relevant: context.relevant,
            constraints: context.constraints,
            references: context.references,
            non_goals: context.non_goals,
            edge_cases: context.edge_cases,
            tags,
            graders,
            protect: fanout.protect.clone(),
            prerequisites: Vec::new(),
        },
        reference: reference.map(|(_, head)| head),
        warnings,
    })
}

pub fn fingerprint(plan: &TaskFilePlan) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(plan.path.to_string_lossy().as_bytes());
    hasher.update([0]);
    hasher.update(plan.contents.as_bytes());
    hasher
        .finalize()
        .iter()
        .take(8)
        .map(|b| format!("{b:02x}"))
        .collect()
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateTaskRequest {
    pub folder: PathBuf,
    #[serde(default)]
    pub task_id: String,
    #[serde(default)]
    pub goal: String,
    #[serde(default)]
    pub phase: Option<String>,
    #[serde(default)]
    pub prerequisites: Vec<String>,
    #[serde(default)]
    pub checks: Vec<GraderSpec>,
    #[serde(default)]
    pub dry_run: bool,
    #[serde(default)]
    pub confirm: Option<String>,
}

pub fn kebab_case(name: &str) -> bool {
    !name.is_empty()
        && name.split('-').all(|word| {
            !word.is_empty()
                && word
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        })
}

pub fn create_draft(request: &CreateTaskRequest) -> Result<TaskDraft, String> {
    let task_id = request.task_id.trim();
    if task_id.is_empty() {
        return Err("task_id is required".into());
    }
    let goal = request.goal.trim();
    if goal.is_empty() {
        return Err("goal is required: one sentence saying what the change does".into());
    }
    if goal.chars().count() > MAX_GOAL_CHARS {
        return Err(format!(
            "goal is limited to {MAX_GOAL_CHARS} characters (one or two sentences)"
        ));
    }
    let phase = match request.phase.as_deref().map(str::trim) {
        None | Some("") => None,
        Some(phase) => Some(phase.to_owned()),
    };
    if request.checks.is_empty() {
        return Err("name at least one command check: the loop verifies a task by them".into());
    }
    let mut graders = Vec::new();
    for (i, check) in request.checks.iter().enumerate() {
        if check.held_out {
            return Err(format!(
                "check {} is held-out: held-out checks are registered apart from the task                  (its agent reads the task's checks), never written by this route",
                i + 1
            ));
        }
        if check.run.trim().is_empty() {
            return Err(format!("check {} has no command to run", i + 1));
        }
        let name = check
            .name
            .as_deref()
            .map(str::trim)
            .filter(|n| !n.is_empty())
            .map(str::to_owned);
        graders.push(GraderSpec {
            run: check.run.clone(),
            name,
            held_out: false,
        });
    }
    let mut prerequisites: Vec<String> = Vec::new();
    for prerequisite in request.prerequisites.iter().map(|p| p.trim()) {
        if prerequisite.is_empty() {
            return Err("a prerequisite is empty: name a task id".into());
        }
        if prerequisite == task_id {
            return Err(format!("task {task_id} cannot be its own prerequisite"));
        }
        if !prerequisites.iter().any(|p| p == prerequisite) {
            prerequisites.push(prerequisite.to_owned());
        }
    }
    Ok(TaskDraft {
        task_id: task_id.to_owned(),
        phase,
        goal: goal.to_owned(),
        notes: String::new(),
        relevant: Vec::new(),
        constraints: Vec::new(),
        references: Vec::new(),
        non_goals: Vec::new(),
        edge_cases: Vec::new(),
        tags: Vec::new(),
        graders,
        protect: Vec::new(),
        prerequisites,
    })
}

pub(crate) fn secret_words(run: &str) -> Vec<&str> {
    let mut words = vec![run.trim()];
    for word in run
        .split_whitespace()
        .map(|w| w.trim_matches(|c| c == '\'' || c == '"' || c == ';' || c == '('))
        .filter(|w| w.starts_with('/') && w.len() > 1)
    {
        words.push(word);
        if let Some(name) = word.rsplit('/').next().filter(|n| n.len() >= 3) {
            words.push(name);
        }
    }
    words.retain(|w| !w.is_empty());
    words
}

pub fn seeded(mut request: CreateFanout, seed: &TaskSeed) -> Result<CreateFanout, String> {
    let prompt_seeded =
        request.prompt.trim().is_empty() || request.prompt.trim() == seed.prompt.trim();
    if request.prompt.trim().is_empty() {
        request.prompt.clone_from(&seed.prompt);
    }
    for held in &seed.held_out {
        if let Some(word) = secret_words(&held.run).into_iter().find(|w| {
            request.prompt.contains(w)
                && !(!w.contains('/') && *w != held.run.trim() && seed.prompt.contains(w))
        }) {
            return Err(format!(
                "the prompt names a held-out grader of task {} ({word:?}): held-out graders \
                 run, but are never shown to the agents",
                seed.task_id
            ));
        }
    }
    if request.graders.is_empty() {
        request.graders = seed
            .graders
            .iter()
            .cloned()
            .map(GraderInput::Spec)
            .collect();
    }
    let held_runs: Vec<&str> = seed.held_out.iter().map(|g| g.run.trim()).collect();
    request.graders.retain(|input| {
        let run = match input {
            GraderInput::Run(run) => run.trim(),
            GraderInput::Spec(spec) => spec.run.trim(),
        };
        !held_runs.contains(&run)
    });
    for input in &mut request.graders {
        if let GraderInput::Spec(spec) = input {
            spec.held_out = false;
        }
    }
    request.graders.extend(seed.held_out.iter().map(|g| {
        GraderInput::Spec(GraderSpec {
            run: g.run.clone(),
            name: g.name.clone(),
            held_out: true,
        })
    }));
    if request.graders.is_empty() {
        return Err(if seed.not_run.is_empty() {
            format!(
                "task {} has no command grader for the hub to run: add one (--grader)",
                seed.task_id
            )
        } else {
            format!(
                "task {}'s graders ({}) are not ones the hub runs (it runs command graders; \
                 the worker applies the others): add a command grader (--grader)",
                seed.task_id,
                seed.not_run.join(", ")
            )
        });
    }
    for path in &seed.protect {
        if !request.protect.iter().any(|p| p.trim() == path) {
            request.protect.push(path.clone());
        }
    }
    if request.name.as_deref().is_none_or(|n| n.trim().is_empty()) {
        request.name = Some(seed.task_id.clone());
    }
    request.folder = Some(seed.folder.clone());
    request.from_task = Some(seed.task_id.clone());
    request.origin = Some(TaskOrigin {
        folder: seed.folder.clone(),
        task_id: seed.task_id.clone(),
        phase: seed.phase.clone(),
        goal: seed.goal.clone(),
        digest: seed.digest.clone(),
        held_out: seed.held_out.len(),
        not_run: seed.not_run.clone(),
        context: seed.context.clone(),
        tags: seed.tags.clone(),
        prompt_seeded,
        repo_protect: seed.repo_protect.clone(),
    });
    Ok(request)
}

#[cfg(test)]
mod tests;

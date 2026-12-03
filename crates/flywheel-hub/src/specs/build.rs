//! The build seams of an approved spec, as rules and text (the hub side,
//! `crate::hub::spec_build`, starts sessions and runs proofs):
//!
//! - A checks writer submits each held-out check with `spec_check`: its
//!   source, what it binds to, and the fixtures it needs. The hub proves
//!   it on the base (exit 1 only) before registering it under the spec's
//!   task id `spec-<slug>-<milestone>` in the project's held-out registry.
//! - A builder builds one part of a milestone in its own worktree, on
//!   branch `spec-<slug>-<milestone>-<part>`, under bwrap with every path
//!   that holds check source replaced by an empty dir ([`sandbox_args`]).
//!   Its first prompt carries the details checks rely on (bindings the
//!   spec does not state, fixtures), never check source.

use super::{Criterion, Draft};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// How long a base proof may run before it is refused.
pub const PROOF_TIMEOUT: Duration = Duration::from_secs(10 * 60);
/// Base proofs running at once, hub-wide.
pub const MAX_PROOFS: usize = 2;
/// The longest check source (bytes).
pub const MAX_CHECK_BYTES: usize = 64 * 1024;
/// The longest check file name.
pub const MAX_CHECK_NAME: usize = 64;
/// Bindings, and fixtures, one check may declare.
pub const MAX_DECLARED: usize = 20;
/// The longest binding or fixture (characters).
pub const MAX_DECLARED_CHARS: usize = 1000;
/// How much of a refused proof's output the writer is shown (bytes).
pub const OUTPUT_TAIL: usize = 4096;
/// The heading of a builder prompt's details section.
pub const DETAILS_HEADING: &str = "Details the hidden checks rely on:";
/// The sandbox program, looked up on `PATH`.
pub const BWRAP: &str = "bwrap";

/// A builder session of a spec's part.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Builder {
    pub spec_id: String,
    pub milestone: String,
    pub part: String,
    pub session_id: String,
    pub branch: String,
    pub started_at: i64,
}

/// A check proven on the base and registered: where its file is and what
/// it binds to (its source stays in the file).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AcceptedCheck {
    pub spec_id: String,
    pub milestone: String,
    pub criterion: String,
    pub name: String,
    pub path: PathBuf,
    pub sha: String,
    pub bindings: Vec<String>,
    pub fixtures: Vec<String>,
    pub accepted_at: i64,
}

/// What a detail told to builders is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DetailKind {
    /// Something a check binds to that the spec does not state verbatim.
    Binding,
    /// Something a check needs in place; the builder's first step.
    Fixture,
}

impl DetailKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Binding => "binding",
            Self::Fixture => "fixture",
        }
    }
}

/// One detail builders are told.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Detail {
    pub kind: DetailKind,
    pub text: String,
}

/// `raw` as a lowercase kebab: runs of anything but ASCII letters and
/// digits become one `-`, none at either end.
pub fn kebab(raw: &str) -> String {
    let mut out = String::new();
    for c in raw.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if !out.is_empty() && !out.ends_with('-') {
            out.push('-');
        }
    }
    out.trim_end_matches('-').to_owned()
}

/// The task id a spec milestone's held-out checks register under:
/// `spec-<slug>-<milestone>`.
pub fn task_id(slug: &str, milestone: &str) -> String {
    format!("spec-{slug}-{}", kebab(milestone))
}

/// A builder's branch: `spec-<slug>-<milestone>-<part>`.
pub fn branch(slug: &str, milestone: &str, part: &str) -> String {
    format!("{}-{}", task_id(slug, milestone), kebab(part))
}

/// Whether `name` may name a check file: `[a-z0-9._-]`, not starting
/// with a dot, at most [`MAX_CHECK_NAME`] characters.
pub fn valid_check_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_CHECK_NAME
        && !name.starts_with('.')
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '_' | '-'))
}

/// A `spec_check` call, parsed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckSubmission {
    pub milestone: String,
    pub criterion: String,
    pub name: String,
    pub source: String,
    pub bindings: Vec<String>,
    pub fixtures: Vec<String>,
}

fn declared(args: &Value, key: &str) -> Result<Vec<String>, String> {
    let items = match args.get(key) {
        None | Some(Value::Null) => return Ok(Vec::new()),
        Some(Value::Array(items)) => items,
        Some(_) => return Err(format!("{key} must be a list of strings")),
    };
    if items.len() > MAX_DECLARED {
        return Err(format!("{key}: at most {MAX_DECLARED}"));
    }
    let mut out = Vec::new();
    for item in items {
        let text = item
            .as_str()
            .ok_or_else(|| format!("{key} must be a list of strings"))?
            .trim();
        if text.is_empty() {
            return Err(format!("{key}: an entry is empty"));
        }
        if text.chars().count() > MAX_DECLARED_CHARS {
            return Err(format!(
                "{key}: an entry is longer than {MAX_DECLARED_CHARS} characters"
            ));
        }
        if !out.iter().any(|o: &String| o == text) {
            out.push(text.to_owned());
        }
    }
    Ok(out)
}

/// `spec_check`'s arguments, checked for shape (not against the spec).
pub fn parse_check(args: &Value) -> Result<CheckSubmission, String> {
    let text = |key: &str| -> Result<String, String> {
        let value = args.get(key).and_then(Value::as_str).unwrap_or("").trim();
        if value.is_empty() {
            return Err(format!("{key} is missing"));
        }
        Ok(value.to_owned())
    };
    let milestone = text("milestone")?;
    let criterion = text("criterion")?;
    let name = text("name")?;
    if !valid_check_name(&name) {
        return Err(format!(
            "name {name:?}: a file name of [a-z0-9._-], not starting with a dot, at most \
             {MAX_CHECK_NAME} characters"
        ));
    }
    let source = args
        .get("source")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    if !source.starts_with("#!") {
        return Err("source must start with a #! line (the hub runs the file itself)".into());
    }
    if source.len() > MAX_CHECK_BYTES {
        return Err(format!("source is larger than {MAX_CHECK_BYTES} bytes"));
    }
    if source.contains('\0') {
        return Err("source holds a NUL byte".into());
    }
    Ok(CheckSubmission {
        milestone,
        criterion,
        name,
        source,
        bindings: declared(args, "bindings")?,
        fixtures: declared(args, "fixtures")?,
    })
}

/// The criteria of `draft`'s `milestone`: those naming it, and (a draft
/// with one milestone, named `milestone`) those naming none.
pub fn milestone_criteria<'a>(draft: &'a Draft, milestone: &str) -> Vec<&'a Criterion> {
    let only = draft.milestones.len() == 1 && draft.milestones[0].name == milestone;
    draft
        .criteria
        .iter()
        .filter(|c| match c.milestone.as_deref() {
            Some(m) => m == milestone,
            None => only,
        })
        .collect()
}

/// Whether `milestone` is one of `draft`'s: a milestone by that name, or
/// the milestone some criterion names.
pub fn milestone_known(draft: &Draft, milestone: &str) -> bool {
    draft.milestones.iter().any(|m| m.name == milestone)
        || draft
            .criteria
            .iter()
            .any(|c| c.milestone.as_deref() == Some(milestone))
}

/// Refused unless `criterion` is a held-out criterion of `milestone`.
pub fn held_out_criterion(draft: &Draft, milestone: &str, criterion: &str) -> Result<(), String> {
    let found = milestone_criteria(draft, milestone)
        .into_iter()
        .find(|c| c.id == criterion)
        .ok_or_else(|| format!("{criterion} is not a criterion of milestone {milestone}"))?;
    if found.visibility != "held-out" {
        return Err(format!(
            "{criterion} is {}, not held-out: only held-out criteria get hidden checks",
            found.visibility
        ));
    }
    Ok(())
}

/// The details a new check adds for builders: every fixture, and each
/// binding the approved spec's `markdown` does not state verbatim.
pub fn details_of(markdown: &str, bindings: &[String], fixtures: &[String]) -> Vec<Detail> {
    let fixtures = fixtures.iter().map(|f| Detail {
        kind: DetailKind::Fixture,
        text: f.clone(),
    });
    let bindings = bindings
        .iter()
        .filter(|b| !markdown.contains(b.as_str()))
        .map(|b| Detail {
            kind: DetailKind::Binding,
            text: b.clone(),
        });
    fixtures.chain(bindings).collect()
}

/// The section a builder's first prompt ends with: fixtures first (each
/// a first step), then bindings. Empty with no details.
pub fn details_section(details: &[Detail]) -> String {
    if details.is_empty() {
        return String::new();
    }
    let mut out = format!("{DETAILS_HEADING}\n");
    for d in details.iter().filter(|d| d.kind == DetailKind::Fixture) {
        out.push_str(&format!("- First step: {}\n", d.text));
    }
    for d in details.iter().filter(|d| d.kind == DetailKind::Binding) {
        out.push_str(&format!("- {}\n", d.text));
    }
    out
}

/// A builder's first prompt: the caller's, then the details section.
pub fn builder_prompt(prompt: &str, details: &[Detail]) -> String {
    let section = details_section(details);
    if section.is_empty() {
        prompt.to_owned()
    } else {
        format!("{prompt}\n\n{}", section.trim_end())
    }
}

/// The checks writer's first prompt for `milestone` of the approved spec
/// `markdown` (task id `task`), naming its held-out `criteria`.
pub fn writer_prompt(
    spec_name: &str,
    markdown: &str,
    milestone: &str,
    task: &str,
    criteria: &[&Criterion],
) -> String {
    let mut held_out = String::new();
    for c in criteria.iter().filter(|c| c.visibility == "held-out") {
        let how = c.check.as_ref().map_or("", |k| k.how.as_str());
        held_out.push_str(&format!("- {}: {}\n  check: {}\n", c.id, c.text, how));
    }
    if held_out.is_empty() {
        held_out.push_str("- (none: this milestone has no held-out criteria)\n");
    }
    format!(
        "You are the checks writer for milestone {milestone} of the approved spec \
         {spec_name}. Builders implement it in other sessions; they never see what you write. \
         Write one held-out check per criterion below, each a script the hub runs with the \
         built tree as its working directory: exit 0 passes, anything else fails.\n\n\
         Held-out criteria of {milestone}:\n{held_out}\n\
         Submit each check with the mcp__flywheel__spec_check tool: {{milestone: \
         \"{milestone}\", criterion, name (a file name of [a-z0-9._-]), source (the whole \
         script, starting with a #! line), bindings, fixtures}}. The call returns at once; the \
         hub then runs the check on the base (the code before any builder's change) in a \
         throwaway worktree, and its verdict arrives as your next prompt, so end your turn \
         after submitting.\n\n\
         Rules:\n\
         - On the base, a check must fail by assertion: exit 1, and only 1. Exit 0 (it \
         checks nothing yet), any other code (it crashed), or a run past 10 minutes is \
         refused, and nothing is registered.\n\
         - bindings: every concrete thing the check binds to (strings, selectors, routes, \
         file names, flags). Bind only to what the spec states; a binding the spec does not \
         state verbatim is told to the builders as a detail.\n\
         - fixtures: anything the check needs in place before it can run (a file, a test \
         harness, seed data). Each is told to the builders as their first step.\n\
         - Never paste a check's source anywhere else: not in a file in a repo, not in a \
         message to another session. Draft in your artifacts dir.\n\
         - Accepted checks register under task id {task}; they run once, on the exact tree \
         that lands.\n\n\
         The approved spec:\n\n{markdown}"
    )
}

/// How a base proof ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProofEnd {
    /// It exited with this code (`None`: killed by a signal).
    Exited(Option<i32>),
    /// It ran past the timeout and was killed.
    TimedOut(Duration),
    /// It could not be run at all.
    Unrun(String),
}

impl ProofEnd {
    /// Accepted: it failed by assertion on the base.
    pub fn accepted(&self) -> bool {
        matches!(self, Self::Exited(Some(1)))
    }

    /// The end, in words.
    pub fn words(&self) -> String {
        match self {
            Self::Exited(Some(0)) => {
                "exit 0: it passes on the base, so it checks nothing yet".to_owned()
            }
            Self::Exited(Some(1)) => "exit 1: it fails on the base by assertion".to_owned(),
            Self::Exited(Some(code)) => {
                format!("exit {code}: a crash or a setup failure, not an assertion")
            }
            Self::Exited(None) => "killed by a signal".to_owned(),
            Self::TimedOut(after) => format!(
                "it ran past the {}-second timeout and was killed",
                after.as_secs()
            ),
            Self::Unrun(why) => format!("it could not be run: {why}"),
        }
    }
}

/// What the writer is told about check `name` once its proof ends.
pub fn proof_prompt(
    name: &str,
    criterion: &str,
    task: &str,
    end: &ProofEnd,
    output: &str,
) -> String {
    if end.accepted() {
        return format!(
            "From the flywheel hub: check {name} ({criterion}) is accepted: {}. It is \
             registered under task {task}.",
            end.words()
        );
    }
    let output = if output.trim().is_empty() {
        "(no output)".to_owned()
    } else {
        output.trim_end().to_owned()
    };
    format!(
        "From the flywheel hub: check {name} ({criterion}) is refused: {}. Only exit 1 on the \
         base is accepted; nothing was registered and its file was removed. Fix it and submit \
         it again with spec_check.\n\nThe last of its output:\n{output}",
        end.words()
    )
}

/// The last `max` bytes of `bytes` as text (cut at a character boundary).
pub fn tail(bytes: &[u8], max: usize) -> String {
    let text = String::from_utf8_lossy(bytes);
    if text.len() <= max {
        return text.into_owned();
    }
    let mut start = text.len() - max;
    while !text.is_char_boundary(start) {
        start += 1;
    }
    text[start..].to_owned()
}

/// The held-out registration `existing` (none, a list of graders, or an
/// object with `graders`) with the command grader running `run` (named
/// `held-out-oracle:<name>`) appended, replacing one by that name.
pub fn registry_with(existing: Option<&[u8]>, run: &Path, name: &str) -> Result<Vec<u8>, String> {
    let mut graders: Vec<Value> = match existing {
        None => Vec::new(),
        Some(bytes) => match serde_json::from_slice::<Value>(bytes) {
            Ok(Value::Array(list)) => list,
            Ok(Value::Object(mut map)) => match map.remove("graders") {
                Some(Value::Array(list)) => list,
                _ => return Err("the registration has no graders list".into()),
            },
            Ok(_) => return Err("the registration is not a list or an object".into()),
            Err(e) => return Err(format!("the registration is not JSON: {e}")),
        },
    };
    if !run.is_absolute() {
        return Err(format!("{} is not an absolute path", run.display()));
    }
    let label = format!("held-out-oracle:{name}");
    graders.retain(|g| g.get("name").and_then(Value::as_str) != Some(label.as_str()));
    graders.push(json!({
        "type": "command",
        "run": run.to_string_lossy(),
        "name": label,
    }));
    serde_json::to_vec_pretty(&json!({ "graders": graders })).map_err(|e| e.to_string())
}

/// What a builder's sandbox hides and lets through.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SandboxPlan {
    /// Dirs replaced by empty ones.
    pub masks: Vec<PathBuf>,
    /// Paths bound back in read-write where they lie under a mask.
    pub keeps: Vec<PathBuf>,
    /// Files replaced by `/dev/null` (read empty, writes dropped).
    pub hidden_files: Vec<PathBuf>,
    /// Paths bound read-only over whatever the above made of them.
    pub read_only: Vec<PathBuf>,
}

/// Why `keep` may not be bound back into a sandbox hiding `masks`: it is
/// a mask or holds one (binding it would undo the mask), or it lies in a
/// mask and is none of `inside_ok`.
pub fn keep_refusal(keep: &Path, masks: &[PathBuf], inside_ok: &[PathBuf]) -> Option<String> {
    if let Some(mask) = masks.iter().find(|m| m.starts_with(keep)) {
        return Some(format!(
            "{} is or holds {}, which a builder may not read",
            keep.display(),
            mask.display()
        ));
    }
    let inside = masks.iter().find(|m| keep.starts_with(m))?;
    (!inside_ok.iter().any(|ok| ok == keep)).then(|| {
        format!(
            "{} lies in {}, which a builder may not read",
            keep.display(),
            inside.display()
        )
    })
}

/// bwrap's argv prefix (ending `--`) running a command with the whole
/// filesystem as it is, but each of `plan`'s masks replaced by an empty
/// dir, each keep that lies under a mask bound back in, each hidden file
/// replaced by `/dev/null`, and each read-only path bound read-only last.
pub fn sandbox_args(program: &Path, plan: &SandboxPlan) -> Vec<String> {
    let mut masks: Vec<&PathBuf> = plan.masks.iter().collect();
    masks.sort();
    masks.dedup();
    // A mask under another is already hidden by it.
    let outer: Vec<&PathBuf> = masks
        .iter()
        .filter(|m| !masks.iter().any(|o| o != *m && m.starts_with(o)))
        .copied()
        .collect();
    let mut args = vec![
        program.to_string_lossy().into_owned(),
        "--dev-bind".into(),
        "/".into(),
        "/".into(),
        "--die-with-parent".into(),
        // A fresh /proc: no `/proc/<outside pid>/root` path around a mask.
        "--unshare-pid".into(),
    ];
    for mask in &outer {
        args.extend(["--tmpfs".into(), mask.to_string_lossy().into_owned()]);
    }
    let mut keeps: Vec<&PathBuf> = plan
        .keeps
        .iter()
        .filter(|k| outer.iter().any(|m| k.starts_with(m)))
        .collect();
    // Parents before children, so a child's bind is not covered.
    keeps.sort();
    keeps.dedup();
    for keep in keeps {
        let k = keep.to_string_lossy().into_owned();
        args.extend(["--bind".into(), k.clone(), k]);
    }
    let mut hidden: Vec<&PathBuf> = plan.hidden_files.iter().collect();
    hidden.sort();
    hidden.dedup();
    for file in hidden {
        args.extend([
            "--dev-bind".into(),
            "/dev/null".into(),
            file.to_string_lossy().into_owned(),
        ]);
    }
    let mut read_only: Vec<&PathBuf> = plan.read_only.iter().collect();
    read_only.sort();
    read_only.dedup();
    for path in read_only {
        let p = path.to_string_lossy().into_owned();
        args.extend(["--ro-bind".into(), p.clone(), p]);
    }
    args.extend(["--proc".into(), "/proc".into(), "--".into()]);
    args
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_lowercase_kebab() {
        assert_eq!(kebab("M2 Seams"), "m2-seams");
        assert_eq!(kebab("--Part_A!"), "part-a");
        assert_eq!(task_id("dark-mode", "M2"), "spec-dark-mode-m2");
        assert_eq!(
            branch("dark-mode", "M2", "Part B"),
            "spec-dark-mode-m2-part-b"
        );
        assert!(valid_check_name("check_1.sh"));
        for bad in ["", ".hidden", "Up.sh", "a/b", "a b"] {
            assert!(!valid_check_name(bad), "{bad}");
        }
    }

    #[test]
    fn a_check_needs_a_shebang_and_a_file_name() {
        let ok = json!({"milestone": "M1", "criterion": "C1", "name": "c1.sh",
                        "source": "#!/bin/sh\nexit 1\n", "bindings": ["a", "a", "b"],
                        "fixtures": ["seed"]});
        let parsed = parse_check(&ok).unwrap();
        assert_eq!(parsed.bindings, ["a", "b"]);
        assert_eq!(parsed.fixtures, ["seed"]);
        let mut no_bang = ok.clone();
        no_bang["source"] = json!("exit 1\n");
        assert!(parse_check(&no_bang).unwrap_err().contains("#!"));
        let mut bad_name = ok.clone();
        bad_name["name"] = json!("../x");
        assert!(parse_check(&bad_name).unwrap_err().contains("name"));
    }

    #[test]
    fn details_hold_fixtures_first_and_unstated_bindings() {
        let details = details_of(
            "the route /api/x is stated",
            &["/api/x".into(), "data-row".into()],
            &["seed the db".into()],
        );
        assert_eq!(details.len(), 2);
        let prompt = builder_prompt("Build part A.", &details);
        let first = prompt.find("First step: seed the db").unwrap();
        let binding = prompt.find("- data-row").unwrap();
        assert!(
            prompt.contains(DETAILS_HEADING) && first < binding,
            "{prompt}"
        );
        assert!(!prompt.contains("/api/x"), "{prompt}");
        assert_eq!(builder_prompt("Build.", &[]), "Build.");
        assert!(builder_prompt("Build.\n", &details).starts_with("Build.\n\n"));
    }

    #[test]
    fn the_registry_appends_one_grader_per_name() {
        let run = Path::new("/p/verification/spec-x-m1/c1.sh");
        let first = registry_with(None, run, "c1.sh").unwrap();
        let again = registry_with(Some(&first), run, "c1.sh").unwrap();
        let other = registry_with(
            Some(&again),
            Path::new("/p/verification/spec-x-m1/c2.sh"),
            "c2.sh",
        )
        .unwrap();
        let v: Value = serde_json::from_slice(&other).unwrap();
        let graders = v["graders"].as_array().unwrap();
        assert_eq!(graders.len(), 2);
        assert_eq!(graders[0]["type"], "command");
        assert_eq!(graders[0]["run"], "/p/verification/spec-x-m1/c1.sh");
        assert_eq!(graders[1]["name"], "held-out-oracle:c2.sh");
        let list = br#"[{"type":"command","run":"/a","name":"held-out-oracle:a"}]"#;
        let merged = registry_with(Some(list), run, "c1.sh").unwrap();
        let v: Value = serde_json::from_slice(&merged).unwrap();
        assert_eq!(v["graders"].as_array().unwrap().len(), 2);
        assert!(registry_with(None, Path::new("rel.sh"), "rel.sh").is_err());
    }

    #[test]
    fn the_sandbox_masks_outermost_dirs_and_binds_keeps_back() {
        let p = PathBuf::from;
        let args = sandbox_args(
            Path::new("/usr/bin/bwrap"),
            &SandboxPlan {
                masks: vec![p("/state"), p("/state/x"), p("/home/held-out")],
                keeps: vec![p("/state/artifacts/s1"), p("/elsewhere")],
                hidden_files: vec![p("/home/.claude/history.jsonl")],
                read_only: vec![p("/repo/.git/hooks")],
            },
        );
        let joined = args.join(" ");
        assert!(
            joined.starts_with("/usr/bin/bwrap --dev-bind / / --die-with-parent --unshare-pid")
        );
        assert!(
            joined.contains("--tmpfs /home/held-out --tmpfs /state "),
            "{joined}"
        );
        assert!(!joined.contains("/state/x"), "{joined}");
        assert!(
            joined.ends_with(
                "--bind /state/artifacts/s1 /state/artifacts/s1 \
                 --dev-bind /dev/null /home/.claude/history.jsonl \
                 --ro-bind /repo/.git/hooks /repo/.git/hooks --proc /proc --"
            ),
            "{joined}"
        );
        assert!(!joined.contains("/elsewhere"), "{joined}");
    }

    #[test]
    fn no_keep_is_a_mask_holds_one_or_lies_in_one_unless_allowed() {
        let p = PathBuf::from;
        let masks = [p("/repo"), p("/state"), p("/home/u/.claude/projects/-repo")];
        let ok = [p("/state/artifacts/s1"), p("/repo/.git")];
        for keep in ["/repo", "/", "/home/u", "/state"] {
            let why = keep_refusal(Path::new(keep), &masks, &ok).unwrap();
            assert!(why.contains("is or holds"), "{keep}: {why}");
        }
        for keep in ["/repo/sub", "/state/artifacts/s2", "/state/telemetry.db"] {
            let why = keep_refusal(Path::new(keep), &masks, &ok).unwrap();
            assert!(why.contains("lies in"), "{keep}: {why}");
        }
        for keep in [
            "/state/artifacts/s1",
            "/repo/.git",
            "/repo.worktrees/b",
            "/elsewhere",
        ] {
            assert_eq!(keep_refusal(Path::new(keep), &masks, &ok), None, "{keep}");
        }
    }

    #[test]
    fn only_exit_one_is_accepted() {
        assert!(ProofEnd::Exited(Some(1)).accepted());
        for end in [
            ProofEnd::Exited(Some(0)),
            ProofEnd::Exited(Some(2)),
            ProofEnd::Exited(None),
            ProofEnd::TimedOut(Duration::from_secs(1)),
            ProofEnd::Unrun("x".into()),
        ] {
            assert!(!end.accepted());
            assert!(proof_prompt("c.sh", "C1", "t", &end, "boom").contains("refused"));
        }
        assert_eq!(tail("abcdef".as_bytes(), 3), "def");
    }
}

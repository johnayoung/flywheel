use crate::loaders::py_str_repr;
use crate::task::{Grader, Task};
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::process::{Command, Stdio};

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TaskDefect {
    pub task_id: String,
    pub detail: String,
}

pub fn validate_task(task: &Task, repo_root: &Path) -> Vec<TaskDefect> {
    let _ = repo_root;
    let mut defects = Vec::new();
    for grader in &task.graders {
        let Grader::Command(grader) = grader else {
            continue;
        };
        let run = grader.run.as_str();
        if run.trim().is_empty() {
            defects.push(TaskDefect {
                task_id: task.id.clone(),
                detail: "command grader 'run' is empty".to_owned(),
            });
            continue;
        }
        match parses_as_shell(run) {
            Ok(true) => {}
            Ok(false) => defects.push(TaskDefect {
                task_id: task.id.clone(),
                detail: format!(
                    "command grader 'run' does not parse as a shell command: {}",
                    py_str_repr(run)
                ),
            }),
            Err(err) => defects.push(TaskDefect {
                task_id: task.id.clone(),
                detail: format!(
                    "command grader 'run' could not be checked: failed to spawn `bash -n`: {err}"
                ),
            }),
        }
    }
    defects
}

fn parses_as_shell(run: &str) -> std::io::Result<bool> {
    let status = Command::new("bash")
        .args(["-n", "-c", run])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()?;
    Ok(status.success())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::task::CommandGrader;

    fn task(run: &str, id: &str) -> Task {
        Task {
            id: id.to_owned(),
            goal: "g.".to_owned(),
            graders: vec![Grader::Command(CommandGrader {
                run: run.to_owned(),
                name: None,
            })],
            tags: Vec::new(),
            context: Default::default(),
            budgets: Default::default(),
        }
    }

    #[test]
    fn whitespace_only_run_is_a_defect() {
        let defects = validate_task(&task("   \t  ", "t"), Path::new("."));
        assert_eq!(defects.len(), 1);
        assert_eq!(defects[0].task_id, "t");
        assert!(defects[0].detail.contains("empty"));
    }

    #[test]
    fn unparseable_run_is_a_defect() {
        let defects = validate_task(&task("echo 'unterminated", "t"), Path::new("."));
        assert_eq!(defects.len(), 1);
        assert!(
            defects[0].detail.contains("does not parse"),
            "{}",
            defects[0].detail
        );
        assert!(defects[0].detail.contains("echo 'unterminated"));
    }

    #[test]
    fn valid_run_has_no_defects() {
        assert!(
            validate_task(
                &task("uv run pytest && cargo test --workspace", "t"),
                Path::new(".")
            )
            .is_empty()
        );
    }

    #[test]
    fn multiple_graders_report_per_grader() {
        let mut t = task("cargo test", "multi");
        t.graders.push(Grader::Command(CommandGrader {
            run: "   ".to_owned(),
            name: None,
        }));
        t.graders
            .push(Grader::Transcript(crate::task::TranscriptGrader {
                max_turns: Some(1),
                ..Default::default()
            }));
        let defects = validate_task(&t, Path::new("."));
        assert_eq!(defects.len(), 1);
        assert_eq!(defects[0].task_id, "multi");
        assert!(defects[0].detail.contains("empty"));
    }

    #[test]
    fn missing_input_path_no_longer_flags() {
        assert!(
            validate_task(
                &task("uv run pytest pkg/missing/ -q", "t"),
                Path::new("/nonexistent")
            )
            .is_empty()
        );
    }

    #[test]
    fn creation_task_postcondition_grader_is_allowed() {
        let run = "test -f .github/workflows/ci.yml && \
                   python3 -c \"import yaml; yaml.safe_load(open('.github/workflows/ci.yml'))\"";
        assert!(validate_task(&task(run, "t"), Path::new(".")).is_empty());
    }

    #[test]
    fn never_executes_the_grader() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("executed");
        let run = format!("touch {}", marker.display());
        assert!(validate_task(&task(&run, "t"), dir.path()).is_empty());
        assert!(!marker.exists(), "validate_task must parse, never run");
    }
}

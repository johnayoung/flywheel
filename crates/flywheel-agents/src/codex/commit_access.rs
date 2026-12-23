use super::AGENT_ID;
use crate::errors::AgentError;
use serde_json::{Map, Value, json};
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};

pub const PROFILE: &str = "flywheel-worker";

const WORKTREE_READ_ONLY: [&str; 4] = ["commondir", "gitdir", "config.worktree", "modules"];

fn refuse(why: &str) -> AgentError {
    crate::options::refuse(
        AGENT_ID,
        "the supervised permission policy",
        &format!("its sandbox cannot be opened for commits here: {why}"),
    )
}

fn at(path: &Path, err: &io::Error) -> AgentError {
    refuse(&format!("{}: {err}", path.display()))
}

fn canonical(path: &Path) -> Result<PathBuf, AgentError> {
    fs::canonicalize(path).map_err(|err| at(path, &err))
}

fn linked_git_dir(cwd: &Path) -> Result<Option<PathBuf>, AgentError> {
    let pointer = cwd.join(".git");
    if !pointer.is_file() {
        return Ok(None);
    }
    let text = fs::read_to_string(&pointer).map_err(|err| at(&pointer, &err))?;
    let dir = text
        .strip_prefix("gitdir:")
        .ok_or_else(|| refuse(&format!("{} names no git dir", pointer.display())))?;
    canonical(&cwd.join(dir.trim())).map(Some)
}

fn ref_folder(branch: &str) -> Result<&Path, AgentError> {
    let plain = |part: Component<'_>| matches!(part, Component::Normal(name) if !name.to_string_lossy().starts_with('.'));
    let path = Path::new(branch);
    path.parent()
        .filter(|folder| !folder.as_os_str().is_empty() && path.components().all(plain))
        .ok_or_else(|| {
            refuse(&format!(
                "branch {branch:?} has no folder of its own, so every branch would be writable"
            ))
        })
}

fn made_inside(root: &Path, folder: &Path) -> Result<PathBuf, AgentError> {
    let path = root.join(folder);
    fs::create_dir_all(&path).map_err(|err| at(&path, &err))?;
    let real = canonical(&path)?;
    if real == canonical(root)?.join(folder) {
        Ok(real)
    } else {
        Err(refuse(&format!("{} is a link", path.display())))
    }
}

pub fn profile(cwd: &Path, branch: &str, add_dirs: &[String]) -> Result<Option<Value>, AgentError> {
    let Some(own) = linked_git_dir(cwd)? else {
        return Ok(None);
    };
    let pointer = own.join("commondir");
    let common = fs::read_to_string(&pointer).map_err(|err| at(&pointer, &err))?;
    let common = canonical(&own.join(common.trim()))?;
    if own.parent() != Some(common.join("worktrees").as_path()) {
        return Err(refuse(&format!(
            "{} is not a worktree of {}",
            own.display(),
            common.display()
        )));
    }
    if common.join("reftable").exists() {
        return Err(refuse(
            "the repo keeps every branch in one reftable, so no single branch can be opened",
        ));
    }
    let folder = ref_folder(branch)?;
    let objects = common.join("objects");
    let heads = made_inside(&common.join("refs").join("heads"), folder)?;
    let logs = common.join("logs").join("refs").join("heads");
    fs::create_dir_all(&logs).map_err(|err| at(&logs, &err))?;
    let logs = made_inside(&logs, folder)?;

    let mut files = Map::new();
    let mut set = |path: &Path, access: &str| {
        files.insert(path.to_string_lossy().into_owned(), json!(access));
    };
    for dir in add_dirs {
        set(Path::new(dir), "write");
    }
    for path in [&own, &objects, &heads, &logs] {
        set(path, "write");
    }
    for name in WORKTREE_READ_ONLY {
        set(&own.join(name), "read");
    }
    set(&objects.join("info"), "read");
    Ok(Some(json!({"extends": ":workspace", "filesystem": files})))
}

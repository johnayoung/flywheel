use super::toml_string;
use crate::agent::AgentLaunch;
use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};

pub const PROFILE: &str = "flywheel-worker";

pub const BRANCH_FOLDER: &str = "codex";

const WORKSPACE_WRITE: &str = "workspace-write";

const FIRST_VERSION: (u32, u32, u32) = (0, 151, 0);

const WORKTREE_READ_ONLY: [&str; 4] = ["commondir", "gitdir", "config.worktree", "modules"];

pub type Access = BTreeMap<String, &'static str>;

pub fn supported(version: Option<(u32, u32, u32)>) -> bool {
    version.is_some_and(|version| version >= FIRST_VERSION)
}

fn at(path: &Path, err: &std::io::Error) -> String {
    format!("{}: {err}", path.display())
}

fn canonical(path: &Path) -> Result<PathBuf, String> {
    crate::util::canonical(path).map_err(|err| at(path, &err))
}

fn ref_folder(branch: &str) -> Result<&Path, String> {
    let plain = |part: Component<'_>| matches!(part, Component::Normal(name) if !name.to_string_lossy().starts_with('.'));
    let path = Path::new(branch);
    path.parent()
        .filter(|folder| !folder.as_os_str().is_empty() && path.components().all(plain))
        .ok_or_else(|| {
            format!("branch {branch:?} has no folder of its own, so every branch would be writable")
        })
}

fn made_inside(root: &Path, folder: &Path) -> Result<PathBuf, String> {
    let path = root.join(folder);
    std::fs::create_dir_all(&path).map_err(|err| at(&path, &err))?;
    let real = canonical(&path)?;
    if real == canonical(root)?.join(folder) {
        Ok(real)
    } else {
        Err(format!("{} is a link", path.display()))
    }
}

pub fn access(worktree: &Path, branch: &str) -> Result<Access, String> {
    let read = |path: &Path| std::fs::read_to_string(path).map_err(|err| at(path, &err));
    let pointer = worktree.join(".git");
    let text = read(&pointer)?;
    let own = text
        .strip_prefix("gitdir:")
        .ok_or_else(|| format!("{} names no git dir", pointer.display()))?;
    let own = canonical(&worktree.join(own.trim()))?;
    let common = canonical(&own.join(read(&own.join("commondir"))?.trim()))?;
    if own.parent() != Some(common.join("worktrees").as_path()) {
        return Err(format!(
            "{} is not a worktree of {}",
            own.display(),
            common.display()
        ));
    }
    if common.join("reftable").exists() {
        return Err(
            "the repo keeps every branch in one reftable, so no single branch can be opened".into(),
        );
    }
    let folder = ref_folder(branch)?;
    let objects = common.join("objects");
    let heads = made_inside(&common.join("refs").join("heads"), folder)?;
    let logs = common.join("logs").join("refs").join("heads");
    std::fs::create_dir_all(&logs).map_err(|err| at(&logs, &err))?;
    let logs = made_inside(&logs, folder)?;

    let name = |path: &Path| path.to_string_lossy().into_owned();
    let mut files = Access::new();
    for path in [&own, &objects, &heads, &logs] {
        files.insert(name(path), "write");
    }
    for file in WORKTREE_READ_ONLY {
        files.insert(name(&own.join(file)), "read");
    }
    files.insert(name(&objects.join("info")), "read");
    Ok(files)
}

fn table(path: &Path) -> toml::Table {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| text.parse().ok())
        .unwrap_or_default()
}

fn asks_workspace_write(doc: &toml::Table) -> bool {
    let mode = |doc: &toml::Table| {
        doc.get("sandbox_mode")
            .and_then(toml::Value::as_str)
            .map(str::to_owned)
    };
    let profile = doc
        .get("profile")
        .and_then(toml::Value::as_str)
        .and_then(|name| doc.get("profiles")?.get(name)?.as_table());
    !doc.contains_key("default_permissions")
        && profile
            .and_then(mode)
            .or_else(|| mode(doc))
            .is_none_or(|mode| mode == WORKSPACE_WRITE)
}

pub fn may_commit(launch: &AgentLaunch) -> bool {
    launch
        .sandbox
        .as_deref()
        .is_none_or(|sandbox| sandbox == WORKSPACE_WRITE)
}

pub fn writes_workspace(launch: &AgentLaunch, codex_home: Option<&Path>, worktree: &Path) -> bool {
    may_commit(launch)
        && (launch.sandbox.is_some()
            || codex_home
                .map(|home| home.join("config.toml"))
                .into_iter()
                .chain([worktree.join(".codex").join("config.toml")])
                .all(|path| asks_workspace_write(&table(&path))))
}

pub fn args(mut files: Access, codex_home: Option<&Path>, artifacts: Option<&Path>) -> Vec<String> {
    let config = codex_home
        .map(|home| table(&home.join("config.toml")))
        .unwrap_or_default();
    let theirs = config
        .get("sandbox_workspace_write")
        .and_then(toml::Value::as_table);
    let on = |key: &str| {
        theirs
            .and_then(|t| t.get(key))
            .and_then(toml::Value::as_bool)
            == Some(true)
    };
    let roots = theirs
        .and_then(|t| t.get("writable_roots"))
        .and_then(toml::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|root| root.as_str().map(str::to_owned));
    let artifacts = artifacts.map(|dir| dir.to_string_lossy().into_owned());
    for root in roots.chain(artifacts) {
        files.entry(root).or_insert("write");
    }
    for (key, place) in [
        ("exclude_slash_tmp", ":slash_tmp"),
        ("exclude_tmpdir_env_var", ":tmpdir"),
    ] {
        if on(key) {
            files.insert(place.to_owned(), "read");
        }
    }
    let files: Vec<String> = files
        .iter()
        .map(|(path, access)| format!("{}={}", toml_string(path), toml_string(access)))
        .collect();
    let network = if on("network_access") {
        ",network={enabled=true}"
    } else {
        ""
    };
    vec![
        "-c".to_owned(),
        format!(
            "permissions.{PROFILE}={{extends=\":workspace\",filesystem={{{}}}{network}}}",
            files.join(",")
        ),
        "-c".to_owned(),
        format!("default_permissions={}", toml_string(PROFILE)),
    ]
}

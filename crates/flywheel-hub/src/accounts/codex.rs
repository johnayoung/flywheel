use super::{Account, AccountError, Launch, validate_name};
use crate::agent::toml_string;
use crate::util::{FileMode, shell_path, write_atomic};
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

pub const DIR: &str = "codex-accounts";
pub const HOME_ENV: &str = "CODEX_HOME";
pub const OUTRANKING_ENV: &[&str] = &["OPENAI_API_KEY", "CODEX_API_KEY", "CODEX_ACCESS_TOKEN"];
pub const SHARED_DIRS: &[&str] = &["sessions", "archived_sessions", "skills", "rules"];
pub const SHARED_FILES: &[&str] = &["config.toml", "AGENTS.md", "hooks.json"];
pub const NOTE: &str = "A Codex login has its own sign-in, plugins, memories and MCP server \
     logins; settings, conversations, skills and rules are the ones in ~/.codex.";

pub const PROGRAM: &str = "codex";
const AUTH_FILE: &str = "auth.json";
const CONVERSATIONS: &str = "conversations.json";
const CLI_TIMEOUT: Duration = Duration::from_secs(10);

static LEDGER: Mutex<()> = Mutex::new(());

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignIn {
    In,
    Out,
    Unknown,
}

impl SignIn {
    pub fn known(self) -> Option<bool> {
        match self {
            Self::In => Some(true),
            Self::Out => Some(false),
            Self::Unknown => None,
        }
    }
}

fn dir(state_dir: &Path) -> PathBuf {
    state_dir.join(DIR)
}

pub fn home(state_dir: &Path, name: &str) -> PathBuf {
    dir(state_dir).join(name)
}

fn is_real_dir(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| m.is_dir())
}

fn io(path: &Path, e: &std::io::Error) -> AccountError {
    AccountError::Io(format!("{}: {e}", path.display()))
}

pub fn is_login_home(path: &Path) -> bool {
    path.parent()
        .and_then(Path::file_name)
        .is_some_and(|parent| parent == DIR)
}

pub fn shared_home(codex_home: Option<&OsStr>, user_home: Option<&OsStr>) -> Option<PathBuf> {
    let inherited = codex_home.filter(|dir| !is_login_home(Path::new(dir)));
    crate::agent::codex::home_dir(inherited, user_home)
}

pub fn shared_home_from_env() -> Option<PathBuf> {
    shared_home(
        std::env::var_os(HOME_ENV).as_deref(),
        std::env::var_os("HOME").as_deref(),
    )
}

pub fn exists(state_dir: &Path, name: &str) -> bool {
    validate_name(name).is_ok() && is_real_dir(&home(state_dir, name))
}

pub fn list(state_dir: &Path) -> Vec<Account> {
    let Ok(entries) = std::fs::read_dir(dir(state_dir)) else {
        return Vec::new();
    };
    let mut accounts: Vec<Account> = entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name().to_str()?.to_owned();
            validate_name(&name).ok()?;
            let path = entry.path();
            if !is_real_dir(&path) {
                return None;
            }
            let written = std::fs::symlink_metadata(path.join(AUTH_FILE))
                .or_else(|_| std::fs::symlink_metadata(&path));
            Some(Account {
                name,
                updated: written.ok()?.modified().ok()?.into(),
            })
        })
        .collect();
    accounts.sort_unstable_by(|a, b| a.name.cmp(&b.name));
    accounts
}

pub fn login_command(state_dir: &Path, name: &str) -> String {
    format!(
        "{HOME_ENV}={} {PROGRAM} login",
        shell_path(&home(state_dir, name))
    )
}

pub fn add(state_dir: &Path, name: &str, shared: Option<&Path>) -> Result<(), AccountError> {
    validate_name(name)?;
    let shared = shared.ok_or_else(no_shared_home)?;
    let home = home(state_dir, name);
    if std::fs::symlink_metadata(&home).is_ok() {
        return Err(AccountError::Exists(format!(
            "Codex login {name:?} exists: sign in again with `{}`",
            login_command(state_dir, name)
        )));
    }
    for private in [dir(state_dir), home.clone()] {
        crate::paths::ensure_private_dir(&private).map_err(|e| io(&private, &e))?;
    }
    link_shared(&home, shared)
}

fn no_shared_home() -> AccountError {
    AccountError::Invalid("no ~/.codex to share settings with: HOME is not set".into())
}

fn link_shared(home: &Path, shared: &Path) -> Result<(), AccountError> {
    for name in SHARED_DIRS {
        let target = shared.join(name);
        std::fs::create_dir_all(&target).map_err(|e| io(&target, &e))?;
        link(&target, &home.join(name))?;
    }
    for name in SHARED_FILES {
        link(&shared.join(name), &home.join(name))?;
    }
    Ok(())
}

fn link(target: &Path, at: &Path) -> Result<(), AccountError> {
    match std::fs::symlink_metadata(at) {
        Ok(meta) if meta.is_symlink() => {
            if std::fs::read_link(at).is_ok_and(|now| now == target) {
                return Ok(());
            }
            std::fs::remove_file(at).map_err(|e| io(at, &e))?;
        }
        Ok(_) => return Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(io(at, &e)),
    }
    symlink(target, at).map_err(|e| io(at, &e))
}

#[cfg(unix)]
fn symlink(target: &Path, at: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(target, at)
}

#[cfg(not(unix))]
fn symlink(_target: &Path, _at: &Path) -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "Codex logins need symbolic links",
    ))
}

fn run(program: &Path, home: &Path, args: &[&str]) -> Option<i32> {
    let mut command = Command::new(program);
    command
        .args(args)
        .env(HOME_ENV, home)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    for name in OUTRANKING_ENV {
        command.env_remove(name);
    }
    let mut child = command.spawn().ok()?;
    let deadline = Instant::now() + CLI_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.code(),
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(10));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

pub fn sign_in(state_dir: &Path, name: &str, program: &str) -> SignIn {
    let Some(program) = crate::agent::which_agent(program) else {
        return SignIn::Unknown;
    };
    match run(&program, &home(state_dir, name), &["login", "status"]) {
        Some(0) => SignIn::In,
        Some(1) => SignIn::Out,
        _ => SignIn::Unknown,
    }
}

pub fn refuse_signed_out(state_dir: &Path, name: &str, program: &str) -> Result<(), AccountError> {
    if sign_in(state_dir, name, program) == SignIn::Out {
        return Err(AccountError::Invalid(format!(
            "Codex login {name:?} is not signed in: run `{}` on the hub's machine",
            login_command(state_dir, name)
        )));
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn users_of(home: &Path) -> Vec<u32> {
    use std::os::unix::ffi::OsStrExt;
    let mut wanted = format!("{HOME_ENV}=").into_bytes();
    wanted.extend(home.as_os_str().as_bytes());
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    entries
        .filter_map(Result::ok)
        .filter_map(|e| e.file_name().to_str()?.parse::<u32>().ok())
        .filter(|pid| *pid != std::process::id())
        .filter(|pid| {
            std::fs::read(format!("/proc/{pid}/environ"))
                .is_ok_and(|raw| raw.split(|b| *b == 0).any(|var| var == wanted))
        })
        .collect()
}

#[cfg(not(target_os = "linux"))]
fn users_of(_home: &Path) -> Vec<u32> {
    Vec::new()
}

pub fn remove(state_dir: &Path, name: &str, program: &str) -> Result<(), AccountError> {
    validate_name(name)?;
    let home = home(state_dir, name);
    if !is_real_dir(&home) {
        return Err(AccountError::NotFound(format!("no Codex login {name:?}")));
    }
    let users = users_of(&home);
    if !users.is_empty() {
        let pids: Vec<String> = users.iter().map(u32::to_string).collect();
        return Err(AccountError::InUse(format!(
            "Codex login {name:?} is in use (pid {}): end its sessions first",
            pids.join(", ")
        )));
    }
    let auth = home.join(AUTH_FILE);
    match std::fs::symlink_metadata(&auth) {
        Ok(meta) if meta.is_symlink() => {
            std::fs::remove_file(&auth).map_err(|e| io(&auth, &e))?;
        }
        _ => sign_out(&home, name, program)?,
    }
    std::fs::remove_dir_all(&home).map_err(|e| io(&home, &e))
}

fn sign_out(home: &Path, name: &str, program: &str) -> Result<(), AccountError> {
    let Some(program) = crate::agent::which_agent(program) else {
        return Ok(());
    };
    if run(&program, home, &["login", "status"]) == Some(1) {
        return Ok(());
    }
    match run(&program, home, &["logout"]) {
        Some(0) => Ok(()),
        _ => Err(AccountError::Io(format!(
            "`codex logout` failed for Codex login {name:?}, so nothing was removed: run \
             `{HOME_ENV}={} {PROGRAM} logout` and try again",
            shell_path(home)
        ))),
    }
}

pub fn launch(state_dir: &Path, name: &str, shared: Option<&Path>) -> Result<Launch, AccountError> {
    validate_name(name)?;
    let home = home(state_dir, name);
    if !is_real_dir(&home) {
        return Err(AccountError::NotFound(format!(
            "no Codex login {name:?} (add it: `fw hub account add {name} --agent codex`)"
        )));
    }
    let shared = shared.ok_or_else(no_shared_home)?;
    link_shared(&home, shared)?;
    Ok(Launch {
        args: hook_trust_args(&trusted_hooks(shared, &home)),
        env: vec![(HOME_ENV.to_owned(), home.to_string_lossy().into_owned())],
        env_remove: OUTRANKING_ENV.to_vec(),
    })
}

pub fn trusted_hooks(shared: &Path, home: &Path) -> BTreeMap<String, (String, Option<bool>)> {
    let state = std::fs::read_to_string(shared.join("config.toml"))
        .ok()
        .and_then(|text| text.parse::<toml::Table>().ok())
        .and_then(|mut doc| match doc.remove("hooks")? {
            toml::Value::Table(mut hooks) => hooks.remove("state"),
            _ => None,
        });
    let Some(toml::Value::Table(state)) = state else {
        return BTreeMap::new();
    };
    let canonical = |dir: &Path| crate::util::canonical(dir).unwrap_or_else(|_| dir.to_owned());
    let to = canonical(home);
    let from = [shared.to_owned(), canonical(shared)];
    let rekeyed = |key: &str| {
        ["hooks.json", "config.toml"].iter().find_map(|file| {
            from.iter().find_map(|dir| {
                let place = key.strip_prefix(dir.join(file).to_str()?)?;
                place
                    .starts_with(':')
                    .then(|| format!("{}{place}", to.join(file).display()))
            })
        })
    };
    state
        .iter()
        .filter_map(|(key, entry)| {
            let hash = entry.get("trusted_hash")?.as_str()?.to_owned();
            let enabled = entry.get("enabled").and_then(toml::Value::as_bool);
            Some((rekeyed(key)?, (hash, enabled)))
        })
        .collect()
}

pub fn hook_trust_args(trusted: &BTreeMap<String, (String, Option<bool>)>) -> Vec<String> {
    if trusted.is_empty() {
        return Vec::new();
    }
    let entries: Vec<String> = trusted
        .iter()
        .map(|(key, (hash, enabled))| {
            let enabled = enabled.map_or_else(String::new, |on| format!(",enabled={on}"));
            format!(
                "{}={{trusted_hash={}{enabled}}}",
                toml_string(key),
                toml_string(hash)
            )
        })
        .collect();
    vec![
        "-c".to_owned(),
        format!("hooks.state={{{}}}", entries.join(",")),
    ]
}

fn ledger(state_dir: &Path) -> BTreeMap<String, String> {
    std::fs::read(dir(state_dir).join(CONVERSATIONS))
        .ok()
        .and_then(|raw| serde_json::from_slice(&raw).ok())
        .unwrap_or_default()
}

pub fn login_of_conversation(state_dir: &Path, conversation: &str) -> Option<String> {
    ledger(state_dir).remove(conversation)
}

pub fn logins_of_conversations(state_dir: &Path) -> BTreeMap<String, String> {
    ledger(state_dir)
}

pub fn note_conversation(
    state_dir: &Path,
    conversation: &str,
    name: &str,
) -> Result<(), AccountError> {
    let _one = LEDGER.lock().unwrap_or_else(PoisonError::into_inner);
    let mut known = ledger(state_dir);
    if known.get(conversation).is_some_and(|have| have == name) {
        return Ok(());
    }
    known.insert(conversation.to_owned(), name.to_owned());
    let path = dir(state_dir).join(CONVERSATIONS);
    let bytes = serde_json::to_vec(&known).map_err(|e| AccountError::Io(e.to_string()))?;
    write_atomic(&path, &bytes, FileMode::Private).map_err(|e| io(&path, &e))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    struct Rig {
        _tmp: tempfile::TempDir,
        state: PathBuf,
        shared: PathBuf,
    }

    fn rig() -> Rig {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let shared = root.join("codex");
        std::fs::create_dir_all(shared.join("skills/mine")).unwrap();
        std::fs::write(shared.join("skills/mine/SKILL.md"), "keep").unwrap();
        std::fs::write(shared.join("config.toml"), "model = \"m\"\n").unwrap();
        std::fs::write(shared.join("auth.json"), "never linked").unwrap();
        Rig {
            state: root.join("state"),
            shared,
            _tmp: tmp,
        }
    }

    #[test]
    fn a_login_is_a_private_home_sharing_settings_but_never_the_sign_in() {
        use std::os::unix::fs::PermissionsExt;
        let r = rig();
        add(&r.state, "work", Some(&r.shared)).unwrap();
        let home = home(&r.state, "work");
        for private in [&home, &dir(&r.state)] {
            let mode = std::fs::metadata(private).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o700, "{}", private.display());
        }
        for name in SHARED_DIRS.iter().chain(SHARED_FILES) {
            assert_eq!(
                std::fs::read_link(home.join(name)).unwrap(),
                r.shared.join(name)
            );
        }
        assert!(!home.join("auth.json").exists());
        assert!(exists(&r.state, "work") && !exists(&r.state, "../work"));
        assert!(matches!(
            add(&r.state, "work", Some(&r.shared)),
            Err(AccountError::Exists(_))
        ));
        note_conversation(&r.state, "t-1", "work").unwrap();
        let names: Vec<String> = list(&r.state).into_iter().map(|a| a.name).collect();
        assert_eq!(names, ["work"]);
        let launch = launch(&r.state, "work", Some(&r.shared)).unwrap();
        assert_eq!(
            launch.env,
            [("CODEX_HOME".to_owned(), home.display().to_string())]
        );
        assert_eq!(launch.env_remove, OUTRANKING_ENV);
        assert!(launch.args.is_empty());
    }

    #[test]
    fn removing_a_login_leaves_everything_it_links_to() {
        let r = rig();
        add(&r.state, "work", Some(&r.shared)).unwrap();
        let home = home(&r.state, "work");
        std::fs::write(home.join("history.jsonl"), "own").unwrap();
        symlink(&r.shared.join("auth.json"), &home.join("auth.json")).unwrap();
        remove(&r.state, "work", PROGRAM).unwrap();
        assert!(!home.exists());
        for kept in [
            "skills/mine/SKILL.md",
            "config.toml",
            "auth.json",
            "sessions",
        ] {
            assert!(r.shared.join(kept).exists(), "{kept}");
        }
        assert!(matches!(
            remove(&r.state, "work", PROGRAM),
            Err(AccountError::NotFound(_))
        ));
        let elsewhere = r.state.join("elsewhere");
        std::fs::create_dir_all(&elsewhere).unwrap();
        symlink(&elsewhere, &home).unwrap();
        assert!(matches!(
            remove(&r.state, "work", PROGRAM),
            Err(AccountError::NotFound(_))
        ));
        assert!(elsewhere.exists());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_login_in_use_is_not_removed() {
        let r = rig();
        add(&r.state, "work", Some(&r.shared)).unwrap();
        let home = home(&r.state, "work");
        let mut user = Command::new("sleep")
            .arg("60")
            .env(HOME_ENV, &home)
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while users_of(&home).is_empty() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        let refused = remove(&r.state, "work", PROGRAM).unwrap_err();
        user.kill().unwrap();
        user.wait().unwrap();
        assert!(matches!(refused, AccountError::InUse(_)), "{refused}");
        assert!(home.exists());
    }

    #[test]
    fn only_hooks_already_trusted_are_trusted_under_the_logins_path() {
        let r = rig();
        let shared = r.shared.display();
        std::fs::write(
            r.shared.join("config.toml"),
            format!(
                "[hooks.state.\"{shared}/hooks.json:stop:0:0\"]\ntrusted_hash = \"sha256:aa\"\n\
                 [hooks.state.\"{shared}/config.toml:stop:0:0\"]\ntrusted_hash = \"sha256:bb\"\n\
                 enabled = false\n\
                 [hooks.state.\"{shared}/hooks.json:stop:0:1\"]\nenabled = true\n\
                 [hooks.state.\"/repo/.codex/hooks.json:stop:0:0\"]\ntrusted_hash = \"sha256:cc\"\n"
            ),
        )
        .unwrap();
        add(&r.state, "work", Some(&r.shared)).unwrap();
        let home = home(&r.state, "work");
        let args = launch(&r.state, "work", Some(&r.shared)).unwrap().args;
        assert_eq!(args[0], "-c");
        let doc: toml::Table = args[1].parse().unwrap();
        let state = doc["hooks"]["state"].as_table().unwrap();
        assert_eq!(state.len(), 2, "{state:?}");
        let entry = |file: &str| &state[&format!("{}/{file}:stop:0:0", home.display())];
        assert_eq!(
            entry("hooks.json")["trusted_hash"].as_str(),
            Some("sha256:aa")
        );
        assert_eq!(entry("config.toml")["enabled"].as_bool(), Some(false));
    }

    #[test]
    fn a_logins_home_is_never_taken_for_the_shared_one() {
        let user = Some(OsStr::new("/home/u"));
        let shared = |at: Option<&str>| shared_home(at.map(OsStr::new), user).unwrap();
        assert_eq!(shared(None), Path::new("/home/u/.codex"));
        assert_eq!(shared(Some("/own")), Path::new("/own"));
        assert_eq!(
            shared(Some("/s/codex-accounts/work")),
            Path::new("/home/u/.codex")
        );
    }

    #[test]
    fn a_conversation_remembers_its_login() {
        let r = rig();
        add(&r.state, "work", Some(&r.shared)).unwrap();
        assert_eq!(login_of_conversation(&r.state, "t-1"), None);
        note_conversation(&r.state, "t-1", "work").unwrap();
        note_conversation(&r.state, "t-2", "home").unwrap();
        remove(&r.state, "work", PROGRAM).unwrap();
        assert_eq!(
            login_of_conversation(&r.state, "t-1").as_deref(),
            Some("work")
        );
        assert_eq!(logins_of_conversations(&r.state).len(), 2);
    }
}

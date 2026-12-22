use crate::home::Home;
use flywheel_core::agents_invoke::{AgentCredential, CredentialSource};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

pub const TOKEN_ENV: &str = "CLAUDE_CODE_OAUTH_TOKEN";
pub const OUTRANKING_ENV: &[&str] = &["ANTHROPIC_API_KEY", "ANTHROPIC_AUTH_TOKEN"];
pub const CODEX_HOME_ENV: &str = "CODEX_HOME";
pub const CODEX_OUTRANKING_ENV: &[&str] =
    &["OPENAI_API_KEY", "CODEX_API_KEY", "CODEX_ACCESS_TOKEN"];
pub const MAX_NAME_CHARS: usize = 40;

const CODEX_PROGRAM: &str = "codex";
const CODEX_STATUS_TIMEOUT: Duration = Duration::from_secs(10);

pub fn default_pause_key(agent_id: &str) -> String {
    if agent_id == crate::policy::CLAUDE_CODE_AGENT {
        crate::claims::DEFAULT_PAUSE_ACCOUNT.to_owned()
    } else {
        format!("{agent_id}:")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccountStore {
    ClaudeToken,
    CodexHome,
}

impl AccountStore {
    pub fn of_agent(agent_id: &str) -> Result<Self, String> {
        match agent_id {
            "claude-code" => Ok(Self::ClaudeToken),
            "codex" => Ok(Self::CodexHome),
            other => Err(format!(
                "--account needs an agent with accounts (claude-code or codex): {other} has no \
                 way to choose one"
            )),
        }
    }

    pub fn pause_key(self, name: &str) -> String {
        match self {
            Self::ClaudeToken => name.to_owned(),
            Self::CodexHome => format!("codex:{name}"),
        }
    }

    pub fn resolve(self, home: &Home, name: &str) -> Result<AgentCredential, String> {
        match self {
            Self::ClaudeToken => resolve_credential(home, name),
            Self::CodexHome => resolve_codex_login(home, name, Path::new(CODEX_PROGRAM)),
        }
    }
}

pub fn resolve_codex_login(
    home: &Home,
    name: &str,
    program: &Path,
) -> Result<AgentCredential, String> {
    let name = validate_name(name)?;
    let dir = home.codex_login_home(name);
    if !std::fs::symlink_metadata(&dir).is_ok_and(|m| m.is_dir()) {
        return Err(format!(
            "--account {name:?}: no Codex login {name:?} (no home at {}; add it: `fw hub \
             account add {name} --agent codex`)",
            dir.display()
        ));
    }
    if codex_signed_out(program, &dir) {
        return Err(format!(
            "--account {name:?}: Codex login {name:?} is not signed in (`fw hub account check \
             {name} --agent codex` prints the command)"
        ));
    }
    Ok(AgentCredential {
        env: CODEX_HOME_ENV.to_owned(),
        removed_env: CODEX_OUTRANKING_ENV
            .iter()
            .map(|v| (*v).to_owned())
            .collect(),
        cli_args: codex_hook_trust_args(&dir),
        source: CredentialSource::HomeDir(dir),
    })
}

fn codex_signed_out(program: &Path, dir: &Path) -> bool {
    let mut command = Command::new(program);
    command
        .args(["login", "status"])
        .env(CODEX_HOME_ENV, dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    for name in CODEX_OUTRANKING_ENV {
        command.env_remove(name);
    }
    let Ok(mut child) = command.spawn() else {
        return false;
    };
    let Some(mut stdout) = child.stdout.take() else {
        return false;
    };
    let (closed, wait_closed) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        closed.send(std::io::copy(&mut stdout, &mut std::io::sink()).is_ok())
    });
    if wait_closed.recv_timeout(CODEX_STATUS_TIMEOUT).is_err() {
        child.kill().and_then(|()| child.wait()).ok();
        return false;
    }
    child.wait().is_ok_and(|status| status.code() == Some(1))
}

fn codex_hook_trust_args(dir: &Path) -> Vec<String> {
    let Ok(config) = std::fs::read_link(dir.join("config.toml")) else {
        return Vec::new();
    };
    let Some(shared) = config.parent() else {
        return Vec::new();
    };
    let Some(state) = std::fs::read_to_string(&config)
        .ok()
        .and_then(|text| text.parse::<toml::Table>().ok())
        .and_then(|doc| doc.get("hooks")?.get("state")?.as_table().cloned())
    else {
        return Vec::new();
    };
    let canonical = |path: &Path| path.canonicalize().unwrap_or_else(|_| path.to_owned());
    let to = canonical(dir);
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
    let entries: Vec<String> = state
        .iter()
        .filter_map(|(key, entry)| {
            let hash = entry.get("trusted_hash")?.as_str()?;
            let enabled = entry
                .get("enabled")
                .and_then(toml::Value::as_bool)
                .map_or_else(String::new, |on| format!(",enabled={on}"));
            Some(format!(
                "{}={{trusted_hash={}{enabled}}}",
                toml::Value::from(rekeyed(key)?),
                toml::Value::from(hash)
            ))
        })
        .collect();
    if entries.is_empty() {
        return Vec::new();
    }
    vec![
        "-c".to_owned(),
        format!("hooks.state={{{}}}", entries.join(",")),
    ]
}

pub fn validate_name(name: &str) -> Result<&str, String> {
    let ok = !name.is_empty()
        && name.chars().count() <= MAX_NAME_CHARS
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
        && name.starts_with(|c: char| c.is_ascii_alphanumeric());
    if ok {
        Ok(name)
    } else {
        Err(format!(
            "--account {name:?} is not a valid account name: 1-{MAX_NAME_CHARS} lowercase \
             letters, digits, - and _, starting with a letter or digit"
        ))
    }
}

pub fn resolve_credential(home: &Home, name: &str) -> Result<AgentCredential, String> {
    let name = validate_name(name)?;
    let file = home.account_token_path(name);
    if !file.is_file() {
        return Err(format!(
            "--account {name:?}: no Claude account {name:?} (no token file at {}; add it: \
             `claude setup-token`, then `fw hub account add {name}`)",
            file.display()
        ));
    }
    let credential = AgentCredential {
        env: TOKEN_ENV.to_owned(),
        source: CredentialSource::TokenFile(file),
        removed_env: OUTRANKING_ENV.iter().map(|v| (*v).to_owned()).collect(),
        cli_args: Vec::new(),
    };
    credential
        .value()
        .map_err(|e| format!("--account {name:?}: {e}"))?;
    Ok(credential)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worker_account_names_follow_the_hub_rule_and_never_name_a_path() {
        for good in ["work", "a", "0x", "per_sonal-2", &"a".repeat(40)] {
            assert!(validate_name(good).is_ok(), "{good}");
        }
        for bad in [
            "",
            "../x",
            "x/y",
            "Work",
            "-x",
            "_x",
            "a b",
            &"a".repeat(41),
            "..",
        ] {
            assert!(validate_name(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn worker_account_resolves_the_home_token_file() {
        let dir = tempfile::tempdir().unwrap();
        let home = Home::at(dir.path());
        let missing = resolve_credential(&home, "work").unwrap_err();
        assert!(missing.contains("no Claude account"), "{missing}");
        let invalid = resolve_credential(&home, "../work").unwrap_err();
        assert!(invalid.contains("not a valid account name"), "{invalid}");

        let path = dir.path().join("hub/claude-accounts/work.token");
        assert_eq!(home.account_token_path("work"), path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "\n").unwrap();
        let empty = resolve_credential(&home, "work").unwrap_err();
        assert!(empty.contains("empty"), "{empty}");

        std::fs::write(&path, "sk-ant-oat01-secret\n").unwrap();
        let credential = resolve_credential(&home, "work").unwrap();
        assert_eq!(credential.env, TOKEN_ENV);
        assert_eq!(credential.source, CredentialSource::TokenFile(path));
        assert_eq!(credential.removed_env, OUTRANKING_ENV);
        assert_eq!(credential.value().unwrap(), "sk-ant-oat01-secret");
        assert!(!format!("{credential:?}").contains("secret"));
    }

    #[cfg(unix)]
    #[test]
    fn a_codex_login_is_its_own_home_and_must_be_signed_in() {
        use std::os::unix::fs::symlink;
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let home = Home::at(&root);
        let program = root.join("codex");
        let written = Command::new("/bin/sh")
            .args([
                "-c",
                "printf '%s' \"$2\" > \"$1\" && chmod 755 \"$1\"",
                "sh",
            ])
            .arg(&program)
            .arg("#!/bin/sh\n[ \"$1 $2\" = \"login status\" ] && [ -f \"$CODEX_HOME/signed\" ]\n")
            .status()
            .unwrap();
        assert!(written.success());
        let resolve = || resolve_codex_login(&home, "work", &program);
        assert!(resolve().unwrap_err().contains("no Codex login"));

        let dir = home.codex_login_home("work");
        assert_eq!(dir, root.join("hub/codex-accounts/work"));
        std::fs::create_dir_all(&dir).unwrap();
        assert!(resolve().unwrap_err().contains("not signed in"));

        std::fs::write(dir.join("signed"), "").unwrap();
        let shared = root.join("shared");
        std::fs::create_dir_all(&shared).unwrap();
        std::fs::write(
            shared.join("config.toml"),
            format!(
                "[hooks.state.\"{0}/hooks.json:stop:0:0\"]\ntrusted_hash = \"sha256:aa\"\n\
                 enabled = false\n[hooks.state.\"{0}/hooks.json:stop:0:1\"]\nenabled = true\n",
                shared.display()
            ),
        )
        .unwrap();
        symlink(shared.join("config.toml"), dir.join("config.toml")).unwrap();
        let login = resolve().unwrap();
        assert_eq!(login.env, "CODEX_HOME");
        assert_eq!(login.value().unwrap(), dir.display().to_string());
        assert_eq!(login.removed_env, CODEX_OUTRANKING_ENV);
        assert_eq!(login.cli_args[0], "-c");
        let doc: toml::Table = login.cli_args[1].parse().unwrap();
        let state = doc["hooks"]["state"].as_table().unwrap();
        assert_eq!(state.len(), 1);
        let entry = &state[&format!("{}/hooks.json:stop:0:0", dir.display())];
        assert_eq!(entry["trusted_hash"].as_str(), Some("sha256:aa"));
        assert_eq!(entry["enabled"].as_bool(), Some(false));
    }

    #[test]
    fn an_account_belongs_to_one_agent() {
        assert_eq!(AccountStore::ClaudeToken.pause_key("work"), "work");
        assert_eq!(AccountStore::CodexHome.pause_key("work"), "codex:work");
        let err = AccountStore::of_agent("gemini").unwrap_err();
        assert!(err.contains("gemini has no way to choose one"), "{err}");
    }
}

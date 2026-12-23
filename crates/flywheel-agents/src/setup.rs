use crate::adapter::AgentAdapter;
use crate::probe::{ProbeEnvironment, find_executable, read_version};
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;
use tokio::process::Command;

pub const SIGN_IN_CHECK_TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SetupGuide {
    pub install: &'static str,
    pub update: &'static str,
    pub sign_in: &'static str,
    pub sign_in_check: &'static [&'static str],
    pub sign_in_check_since: Option<&'static str>,
    pub reads_shared_skills: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SetupReport {
    pub installed: bool,
    pub version: Option<String>,
    pub outdated: bool,
    pub signed_in: Option<bool>,
}

pub async fn check_setup(adapter: &dyn AgentAdapter, env: &ProbeEnvironment) -> SetupReport {
    let descriptor = adapter.descriptor();
    let Some(executable) = descriptor
        .executable_names
        .iter()
        .find_map(|name| find_executable(name, env.path.as_deref()))
    else {
        return SetupReport::default();
    };
    let version = read_version(&executable).await;
    let outdated = match (&version, &descriptor.compatibility.minimum_version) {
        (Some(version), Some(minimum)) => older(version, minimum),
        _ => false,
    };
    let guide = adapter.setup_guide();
    let check = guide.sign_in_check;
    let too_old_to_ask = guide.sign_in_check_since.is_some_and(|since| {
        version
            .as_deref()
            .is_none_or(|version| numbers(version).is_none() || older(version, since))
    });
    let signed_in = if check.is_empty() || outdated || too_old_to_ask {
        None
    } else {
        signed_in(&executable, check, env).await
    };
    SetupReport {
        installed: true,
        version,
        outdated,
        signed_in,
    }
}

async fn signed_in(executable: &Path, args: &[&str], env: &ProbeEnvironment) -> Option<bool> {
    let mut child = Command::new(executable)
        .args(args)
        .env_clear()
        .envs(&env.vars)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .ok()?;
    let status = tokio::time::timeout(SIGN_IN_CHECK_TIMEOUT, child.wait())
        .await
        .ok()?
        .ok()?;
    match status.code()? {
        0 => Some(true),
        1 => Some(false),
        _ => None,
    }
}

fn older(version: &str, minimum: &str) -> bool {
    match (numbers(version), numbers(minimum)) {
        (Some(version), Some(minimum)) => version < minimum,
        _ => false,
    }
}

fn numbers(text: &str) -> Option<Vec<u64>> {
    let word = text
        .split_whitespace()
        .map(|word| word.trim_start_matches('v'))
        .find(|word| word.contains('.') && word.starts_with(|c: char| c.is_ascii_digit()))?;
    word.split(['-', '+'])
        .next()?
        .split('.')
        .map(|part| part.parse().ok())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_compare_by_number_and_an_unreadable_one_is_not_called_old() {
        assert!(older("codex-cli 0.99.0", "0.151.0"));
        assert!(!older("codex-cli 0.179.0", "0.151.0"));
        assert!(!older("codex-cli 0.151.0-alpha.2", "0.151.0"));
        assert!(older("1.5.9", "1.5.28"));
        assert!(!older("1.6.2", "1.5.28"));
        assert!(!older("unknown", "1.5.28"));
    }
}

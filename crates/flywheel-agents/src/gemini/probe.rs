use crate::models::{AgentProbeResult, AssuranceLevel, AuthenticationKind};
use crate::probe::{ProbeEnvironment, find_executable, read_version};

pub const EXECUTABLE: &str = "agy";
pub const GEMINI_API_KEY: &str = "GEMINI_API_KEY";
pub const AGY_ADC_AUTH: &str = "AGY_ADC_AUTH";

const CONFIG_DIR: &str = ".gemini/antigravity-cli";
const LOGIN_MARKER: &str = "antigravity-oauth-token-unified";

pub async fn probe_gemini() -> AgentProbeResult {
    probe_gemini_in(&ProbeEnvironment::from_process()).await
}

pub async fn probe_gemini_in(env: &ProbeEnvironment) -> AgentProbeResult {
    let config_dir = env.home.as_ref().map(|home| home.join(CONFIG_DIR));
    let mut evidence = Vec::new();
    let mut warnings = Vec::new();

    let login = config_dir.as_ref().map(|dir| dir.join(LOGIN_MARKER));
    let has_account = login.as_ref().is_some_and(|path| path.exists());
    if let Some(login) = login.filter(|_| has_account) {
        evidence.push(format!("{} exists", login.display()));
    }
    let mut has_api_key = false;
    for name in [GEMINI_API_KEY, AGY_ADC_AUTH] {
        if env.var(name).is_some() {
            has_api_key = true;
            evidence.push(format!("{name} is set"));
        }
    }

    let Some(executable) = find_executable(EXECUTABLE, env.path.as_deref()) else {
        return AgentProbeResult::not_installed("agy executable not found on PATH", evidence);
    };
    let version = read_version(&executable).await;
    if version.is_none() {
        warnings.push("agy --version failed; version unknown".to_string());
    }
    let kind = match (has_account, has_api_key) {
        (true, true) => AuthenticationKind::Mixed,
        (true, false) => AuthenticationKind::AccountSession,
        (false, true) => AuthenticationKind::ApiKey,
        (false, false) => {
            warnings.push(
                "no agy login file found; agy may keep its login in the system keyring".to_string(),
            );
            AuthenticationKind::InstallationOnly
        }
    };
    AgentProbeResult {
        installed: true,
        executable_path: Some(executable),
        version,
        authentication_kind: kind,
        authentication_assurance: if kind == AuthenticationKind::InstallationOnly {
            AssuranceLevel::BestEffort
        } else {
            AssuranceLevel::StrongIndication
        },
        authentication_evidence: evidence,
        config_paths: config_dir.into_iter().filter(|dir| dir.is_dir()).collect(),
        warnings,
    }
}

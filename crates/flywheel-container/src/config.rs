use crate::auth::{
    API_KEY_ENV, AuthError, CODEX_API_KEY_ENV, CODEX_LOGIN_DIR_ENV, ContainerAuth, GEMINI_ADC_ENV,
    GEMINI_API_KEY_ENV, GOOGLE_CREDENTIALS_ENV, OAUTH_TOKEN_ENV, OPENAI_API_KEY_ENV,
};
use crate::submit::{ContainerConfig, ContainerLog, ContainerSubmitStrategy, HostInvokeBuilder};
use flywheel_core::agents_invoke::{AgentCredential, CredentialSource};
use flywheel_core::deadline_config::DeadlineClass;
use flywheel_core::harness::DEFAULT_AGENT_ID;
use flywheel_orchestrator::policy::WorkPolicy;
use flywheel_orchestrator::strategy::SubmitStrategy;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ConfigError {
    #[error("container auth={mode:?} requires the {var} environment variable to be set")]
    MissingToken { mode: String, var: String },
    #[error(
        "the container backend found no Claude credential: export CLAUDE_CODE_OAUTH_TOKEN \
         (`claude setup-token`), run `claude login`, or set ANTHROPIC_API_KEY"
    )]
    NoCredential,
    #[error(
        "the container backend found no Codex credential: export {OPENAI_API_KEY_ENV}, or sign in \
         to a directory of its own (`CODEX_HOME=DIR codex login`) and export \
         {CODEX_LOGIN_DIR_ENV}=DIR. Your own Codex login is never mounted unasked"
    )]
    NoCodexCredential,
    #[error("{CODEX_LOGIN_DIR_ENV}={dir:?} {why}: sign in with `CODEX_HOME=DIR codex login`")]
    CodexLoginDir { dir: String, why: &'static str },
    #[error(
        "the Codex login at {dir:?} {why}, so --sandbox container cannot use it for --account: \
         `fw hub account check NAME --agent codex` prints how to sign it in"
    )]
    CodexAccount { dir: String, why: &'static str },
    #[error(
        "the container backend found no Gemini credential: export {GEMINI_API_KEY_ENV}, or \
         {GEMINI_ADC_ENV}=true with {GOOGLE_CREDENTIALS_ENV} naming a credentials file. agy's \
         Google sign-in cannot be used in a container"
    )]
    NoGeminiCredential,
    #[error("--sandbox container cannot run agent {0:?}")]
    UnsupportedAgent(String),
    #[error("unknown container auth mode {0:?}")]
    UnknownAuthMode(String),
    #[error(transparent)]
    Auth(#[from] AuthError),
    #[error(
        "--sandbox container needs an explicit model: set the `model` config key or pass \
         --model (the agent CLI is invoked with --model and has no implicit default here)."
    )]
    MissingModel,
}

fn default_token_env(mode: &str) -> Option<&'static str> {
    match mode {
        "oauth" => Some(OAUTH_TOKEN_ENV),
        "api_key" => Some(API_KEY_ENV),
        _ => None,
    }
}

pub const AUTO_AUTH: &str = "auto";

pub fn detect_auth_mode(env: &BTreeMap<String, String>) -> Result<&'static str, ConfigError> {
    let set = |name: &str| env.get(name).is_some_and(|v| !v.is_empty());
    if set(OAUTH_TOKEN_ENV) {
        return Ok("oauth");
    }
    let session = env
        .get("HOME")
        .filter(|home| !home.is_empty())
        .is_some_and(|home| {
            std::path::Path::new(home)
                .join(".claude")
                .join(".credentials.json")
                .is_file()
        });
    if session {
        return Ok("session");
    }
    if set(API_KEY_ENV) {
        return Ok("api_key");
    }
    Err(ConfigError::NoCredential)
}

pub fn resolve_auth(
    mode: &str,
    env: &BTreeMap<String, String>,
    token_env: Option<&str>,
) -> Result<Option<ContainerAuth>, ConfigError> {
    if mode == AUTO_AUTH {
        return resolve_auth(detect_auth_mode(env)?, env, None);
    }
    match mode {
        "none" => Ok(None),
        "session" => Ok(Some(ContainerAuth::session(None))),
        "oauth" | "api_key" => {
            let var = token_env
                .filter(|name| !name.is_empty())
                .or_else(|| default_token_env(mode))
                .unwrap_or_default();
            let token = env
                .get(var)
                .filter(|token| !token.is_empty())
                .ok_or_else(|| ConfigError::MissingToken {
                    mode: mode.to_owned(),
                    var: var.to_owned(),
                })?;
            let auth = if mode == "oauth" {
                ContainerAuth::oauth_token(token.clone())?
            } else {
                ContainerAuth::api_key(token.clone())?
            };
            Ok(Some(auth))
        }
        other => Err(ConfigError::UnknownAuthMode(other.to_owned())),
    }
}

fn set<'a>(env: &'a BTreeMap<String, String>, name: &str) -> Option<&'a str> {
    env.get(name).map(String::as_str).filter(|v| !v.is_empty())
}

fn codex_login(dir: &str) -> Result<ContainerAuth, &'static str> {
    let path = std::path::Path::new(dir);
    if !path.is_absolute() {
        return Err("is not an absolute path");
    }
    if !path.join("auth.json").is_file() {
        return Err("holds no Codex login");
    }
    Ok(ContainerAuth::codex_login(dir))
}

fn account_auth(policy: &WorkPolicy) -> Result<Option<ContainerAuth>, ConfigError> {
    let Some(AgentCredential {
        source: CredentialSource::HomeDir(dir),
        ..
    }) = &policy.agent_credential
    else {
        return Ok(None);
    };
    let dir = dir.display().to_string();
    match codex_login(&dir) {
        Ok(auth) => Ok(Some(auth)),
        Err(why) => Err(ConfigError::CodexAccount { dir, why }),
    }
}

fn codex_auth(env: &BTreeMap<String, String>) -> Result<ContainerAuth, ConfigError> {
    if let Some(dir) = set(env, CODEX_LOGIN_DIR_ENV) {
        return codex_login(dir).map_err(|why| ConfigError::CodexLoginDir {
            dir: dir.to_owned(),
            why,
        });
    }
    let key = set(env, OPENAI_API_KEY_ENV)
        .or_else(|| set(env, CODEX_API_KEY_ENV))
        .ok_or(ConfigError::NoCodexCredential)?;
    Ok(ContainerAuth::codex_key(key)?)
}

fn gemini_auth(env: &BTreeMap<String, String>) -> Result<ContainerAuth, ConfigError> {
    if let Some(key) = set(env, GEMINI_API_KEY_ENV) {
        return Ok(ContainerAuth::gemini_key(key)?);
    }
    let credentials = set(env, GOOGLE_CREDENTIALS_ENV)
        .filter(|path| std::path::Path::new(path).is_absolute())
        .filter(|path| std::path::Path::new(path).is_file());
    match credentials {
        Some(path) if set(env, GEMINI_ADC_ENV) == Some("true") => {
            let project = ["GOOGLE_CLOUD_PROJECT", "GOOGLE_CLOUD_LOCATION"]
                .into_iter()
                .filter_map(|name| Some((name.to_owned(), set(env, name)?.to_owned())))
                .collect();
            Ok(ContainerAuth::gemini_adc(path, project))
        }
        _ => Err(ConfigError::NoGeminiCredential),
    }
}

pub fn resolve_agent_auth(
    agent_id: &str,
    mode: &str,
    env: &BTreeMap<String, String>,
    token_env: Option<&str>,
) -> Result<Option<ContainerAuth>, ConfigError> {
    match (agent_id, mode) {
        (DEFAULT_AGENT_ID, _) => resolve_auth(mode, env, token_env),
        ("codex", AUTO_AUTH) => codex_auth(env).map(Some),
        ("gemini", AUTO_AUTH) => gemini_auth(env).map(Some),
        ("codex" | "gemini", "none") => Ok(None),
        ("codex" | "gemini", other) => Err(ConfigError::UnknownAuthMode(other.to_owned())),
        (other, _) => Err(ConfigError::UnsupportedAgent(other.to_owned())),
    }
}

#[allow(clippy::too_many_arguments)]
pub fn build_container_config(
    image: &str,
    model: &str,
    exec_timeout: Option<i64>,
    network_policy: Option<&str>,
    allow_hosts: &[String],
    egress_network: Option<&str>,
    auth: Option<ContainerAuth>,
    env: BTreeMap<String, String>,
    management_timeout: Option<Duration>,
) -> ContainerConfig {
    ContainerConfig {
        auth,
        env,
        network_policy: network_policy.map(str::to_owned),
        allow_hosts: allow_hosts.to_vec(),
        egress_network: egress_network
            .filter(|name| !name.is_empty())
            .map(str::to_owned),
        exec_timeout: exec_timeout
            .filter(|seconds| *seconds > 0)
            .map(|s| s as f64),
        management_timeout,
        ..ContainerConfig::new(image, model)
    }
}

pub fn container_config_from_policy(
    policy: &WorkPolicy,
    model: Option<&str>,
    env: &BTreeMap<String, String>,
) -> Result<Option<ContainerConfig>, ConfigError> {
    let sandbox = &policy.sandbox;
    if sandbox.backend != "container" {
        return Ok(None);
    }
    let container = &sandbox.container;
    let resolved_model = if container.model.is_empty() {
        model.filter(|m| !m.is_empty())
    } else {
        Some(container.model.as_str())
    }
    .ok_or(ConfigError::MissingModel)?;
    let agent_id = policy.agent_id.as_deref().unwrap_or(DEFAULT_AGENT_ID);
    let auth = match account_auth(policy)? {
        Some(named) => Some(named),
        None => resolve_agent_auth(
            agent_id,
            &container.auth,
            env,
            Some(container.auth_env.as_str()).filter(|name| !name.is_empty()),
        )?,
    };
    let config = build_container_config(
        &container.image,
        resolved_model,
        Some(container.exec_timeout),
        Some(sandbox.network.policy.as_str()),
        &sandbox.network.allow_hosts,
        Some(container.egress_network.as_str()),
        auth,
        BTreeMap::new(),
        policy
            .deadlines
            .duration_for_class(DeadlineClass::DockerManagement),
    );
    Ok(Some(ContainerConfig {
        agent_id: agent_id.to_owned(),
        effort: policy.effort.clone(),
        ..config
    }))
}

pub fn maybe_wrap_for_backend(
    inner: Arc<dyn SubmitStrategy>,
    policy: Option<&WorkPolicy>,
    model: Option<&str>,
    env: &BTreeMap<String, String>,
    invoke_builder: HostInvokeBuilder,
    log: ContainerLog,
) -> Result<Arc<dyn SubmitStrategy>, ConfigError> {
    let Some(policy) = policy else {
        return Ok(inner);
    };
    let Some(config) = container_config_from_policy(policy, model, env)? else {
        return Ok(inner);
    };
    log(&format!(
        "backend=container image={} model={} auth={} network={}",
        config.image, config.model, policy.sandbox.container.auth, policy.sandbox.network.policy
    ));
    let strategy = ContainerSubmitStrategy::new(inner, config, invoke_builder)?.with_log(log);
    Ok(Arc::new(strategy))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::docker::{VolumeMount, default_management_timeout};
    use flywheel_orchestrator::strategy::{InvokeFn, PlainDirectoryStrategy};

    fn env(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    fn builder() -> HostInvokeBuilder {
        Arc::new(|_host, _spec| -> InvokeFn {
            Arc::new(|_req| Box::pin(async { unreachable!("never invoked in config tests") }))
        })
    }

    fn quiet() -> ContainerLog {
        Arc::new(|_line| {})
    }

    #[test]
    fn oauth_reads_default_env() {
        let auth = resolve_auth("oauth", &env(&[(OAUTH_TOKEN_ENV, "tok")]), None)
            .unwrap()
            .unwrap();
        let (resolved, _) = auth.resolve(&BTreeMap::new()).unwrap();
        assert_eq!(resolved, env(&[(OAUTH_TOKEN_ENV, "tok")]));
        assert!(auth.is_subscription());
    }

    #[test]
    fn api_key_reads_default_env() {
        let auth = resolve_auth("api_key", &env(&[(API_KEY_ENV, "sk-ant")]), None)
            .unwrap()
            .unwrap();
        let (resolved, _) = auth.resolve(&BTreeMap::new()).unwrap();
        assert_eq!(resolved, env(&[(API_KEY_ENV, "sk-ant")]));
        assert!(!auth.is_subscription());
    }

    #[test]
    fn custom_token_env_name() {
        let auth = resolve_auth("oauth", &env(&[("MY_TOKEN", "t")]), Some("MY_TOKEN"))
            .unwrap()
            .unwrap();
        let (resolved, _) = auth.resolve(&BTreeMap::new()).unwrap();
        assert_eq!(resolved, env(&[(OAUTH_TOKEN_ENV, "t")]));
    }

    #[test]
    fn missing_or_empty_token_env_is_clear_error() {
        let err = resolve_auth("oauth", &BTreeMap::new(), None).unwrap_err();
        assert_eq!(
            err,
            ConfigError::MissingToken {
                mode: "oauth".into(),
                var: OAUTH_TOKEN_ENV.into()
            }
        );
        assert!(err.to_string().contains(OAUTH_TOKEN_ENV));
        assert!(resolve_auth("api_key", &env(&[(API_KEY_ENV, "")]), None).is_err());
    }

    #[test]
    fn session_needs_no_env() {
        let auth = resolve_auth("session", &BTreeMap::new(), None)
            .unwrap()
            .unwrap();
        let (_, mounts) = auth.resolve(&BTreeMap::new()).unwrap();
        assert_eq!(mounts.len(), 1);
    }

    #[test]
    fn none_injects_nothing() {
        assert!(
            resolve_auth("none", &BTreeMap::new(), None)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn unknown_mode_rejected() {
        let err = resolve_auth("magic", &BTreeMap::new(), None).unwrap_err();
        assert_eq!(err, ConfigError::UnknownAuthMode("magic".into()));
        assert!(err.to_string().starts_with("unknown container auth mode"));
    }

    #[test]
    fn exec_timeout_zero_is_unbounded_and_empty_egress_is_unset() {
        let cfg = build_container_config(
            "img",
            "m",
            Some(0),
            Some("deny"),
            &[],
            Some(""),
            None,
            BTreeMap::new(),
            default_management_timeout(),
        );
        assert_eq!(cfg.exec_timeout, None);
        assert_eq!(cfg.egress_network, None);
        assert_eq!(cfg.network_policy.as_deref(), Some("deny"));
        assert_eq!(cfg.management_timeout, default_management_timeout());
        let cfg = build_container_config(
            "img",
            "m",
            Some(900),
            None,
            &[],
            Some("proxy"),
            None,
            BTreeMap::new(),
            Some(Duration::from_secs(3)),
        );
        assert_eq!(cfg.exec_timeout, Some(900.0));
        assert_eq!(cfg.egress_network.as_deref(), Some("proxy"));
        assert_eq!(cfg.management_timeout, Some(Duration::from_secs(3)));
    }

    fn container_policy() -> WorkPolicy {
        let mut policy = WorkPolicy::default();
        policy.deadlines.docker_management_seconds = Some(7.5);
        policy.sandbox.backend = "container".into();
        policy.sandbox.container.image = "flywheel-agent:latest".into();
        policy.sandbox.container.auth = "oauth".into();
        policy.sandbox.container.exec_timeout = 0;
        policy.sandbox.network.policy = "deny".into();
        policy.sandbox.network.allow_hosts = vec!["api.github.com".into()];
        policy
    }

    fn with_auth(auth: &str) -> WorkPolicy {
        let mut policy = container_policy();
        policy.sandbox.container.auth = auth.into();
        policy
    }

    #[test]
    fn auto_auth_prefers_a_subscription_then_falls_back_to_an_api_key() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().display().to_string();
        assert_eq!(
            detect_auth_mode(&env(&[(OAUTH_TOKEN_ENV, "t"), (API_KEY_ENV, "k")])).unwrap(),
            "oauth"
        );
        assert_eq!(
            detect_auth_mode(&env(&[("HOME", &home), (API_KEY_ENV, "k")])).unwrap(),
            "api_key"
        );
        std::fs::create_dir_all(tmp.path().join(".claude")).unwrap();
        std::fs::write(tmp.path().join(".claude/.credentials.json"), "{}").unwrap();
        assert_eq!(
            detect_auth_mode(&env(&[("HOME", &home), (API_KEY_ENV, "k")])).unwrap(),
            "session"
        );
        assert_eq!(
            detect_auth_mode(&env(&[(OAUTH_TOKEN_ENV, "")])).unwrap_err(),
            ConfigError::NoCredential
        );
        let auth = resolve_auth(AUTO_AUTH, &env(&[(OAUTH_TOKEN_ENV, "tok")]), None)
            .unwrap()
            .unwrap();
        assert!(auth.is_subscription());
        let mut p = container_policy();
        p.sandbox.container.auth = WorkPolicy::default().sandbox.container.auth;
        assert_eq!(p.sandbox.container.auth, AUTO_AUTH);
        assert!(
            container_config_from_policy(&p, Some("m"), &env(&[(API_KEY_ENV, "k")]))
                .unwrap()
                .is_some()
        );
    }

    fn for_agent(agent: &str, pairs: &[(&str, &str)]) -> Result<ContainerConfig, ConfigError> {
        let mut policy = with_auth(AUTO_AUTH);
        policy.agent_id = Some(agent.into());
        policy.effort = Some("low".into());
        container_config_from_policy(&policy, Some("m"), &env(pairs)).map(Option::unwrap)
    }

    #[test]
    fn codex_uses_only_a_key_or_the_login_directory_the_operator_named() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().display().to_string();
        std::fs::create_dir_all(tmp.path().join(".codex")).unwrap();
        std::fs::write(tmp.path().join(".codex/auth.json"), "{}").unwrap();
        let own_login = [("HOME", home.as_str()), (OAUTH_TOKEN_ENV, "claude")];
        assert_eq!(
            for_agent("codex", &own_login).unwrap_err(),
            ConfigError::NoCodexCredential
        );

        let cfg = for_agent("codex", &[(CODEX_API_KEY_ENV, "sk")]).unwrap();
        assert_eq!(
            (cfg.agent_id.as_str(), cfg.effort.as_deref()),
            ("codex", Some("low"))
        );
        let auth = cfg.auth.unwrap();
        let (resolved, mounts) = auth.resolve(&BTreeMap::new()).unwrap();
        assert_eq!(resolved, env(&[(OPENAI_API_KEY_ENV, "sk")]));
        assert!(mounts.is_empty());
        assert!(auth.launch().extra_cli_args[3].contains(OPENAI_API_KEY_ENV));

        let dir = tmp.path().join("container-codex");
        let named = dir.display().to_string();
        let err = for_agent("codex", &[(CODEX_LOGIN_DIR_ENV, &named)]).unwrap_err();
        assert!(err.to_string().contains("holds no Codex login"), "{err}");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("auth.json"), "{}").unwrap();
        let cfg = for_agent(
            "codex",
            &[(CODEX_LOGIN_DIR_ENV, &named), (OPENAI_API_KEY_ENV, "sk")],
        )
        .unwrap();
        let (resolved, mounts) = cfg.auth.unwrap().resolve(&BTreeMap::new()).unwrap();
        assert_eq!(resolved, env(&[("CODEX_HOME", "/home/agent/.codex")]));
        assert_eq!(mounts[0].to_flag(), format!("{named}:/home/agent/.codex"));
    }

    #[test]
    fn a_named_codex_account_mounts_its_own_login_directory_and_nothing_else() {
        let tmp = tempfile::tempdir().unwrap();
        let named = tmp.path().join("hub/codex-accounts/work");
        let other = tmp.path().join("other");
        for dir in [&named, &other] {
            std::fs::create_dir_all(dir).unwrap();
            std::fs::write(dir.join("auth.json"), "{}").unwrap();
        }
        let other = other.display().to_string();
        let given = env(&[(CODEX_LOGIN_DIR_ENV, &other), (OPENAI_API_KEY_ENV, "sk")]);
        let mut policy = with_auth(AUTO_AUTH);
        policy.agent_id = Some("codex".into());
        policy.agent_credential = Some(AgentCredential {
            env: "CODEX_HOME".into(),
            source: CredentialSource::HomeDir(named.clone()),
            removed_env: Vec::new(),
            cli_args: vec!["-c".into(), "hooks.state={}".into()],
        });
        let config = || container_config_from_policy(&policy, Some("m"), &given);
        let auth = config().unwrap().unwrap().auth.unwrap();
        assert!(auth.launch().extra_cli_args.is_empty());
        let (resolved, mounts) = auth.resolve(&BTreeMap::new()).unwrap();
        assert_eq!(resolved, env(&[("CODEX_HOME", "/home/agent/.codex")]));
        let flags: Vec<String> = mounts.iter().map(VolumeMount::to_flag).collect();
        assert_eq!(flags, [format!("{}:/home/agent/.codex", named.display())]);

        std::fs::remove_file(named.join("auth.json")).unwrap();
        let err = config().unwrap_err().to_string();
        assert!(err.contains("holds no Codex login"), "{err}");
        assert!(err.contains("fw hub account check"), "{err}");
    }

    #[test]
    fn gemini_uses_only_a_key_or_a_named_credentials_file() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().display().to_string();
        std::fs::create_dir_all(tmp.path().join(".gemini/antigravity-cli")).unwrap();
        for refused in [
            vec![("HOME", home.as_str())],
            vec![("HOME", home.as_str()), (GEMINI_ADC_ENV, "true")],
        ] {
            assert_eq!(
                for_agent("gemini", &refused).unwrap_err(),
                ConfigError::NoGeminiCredential
            );
        }
        let auth = for_agent("gemini", &[(GEMINI_API_KEY_ENV, "k")])
            .unwrap()
            .auth
            .unwrap();
        let (resolved, mounts) = auth.resolve(&BTreeMap::new()).unwrap();
        assert_eq!(resolved, env(&[(GEMINI_API_KEY_ENV, "k")]));
        assert!(mounts.is_empty());

        let file = tmp.path().join("adc.json");
        std::fs::write(&file, "{}").unwrap();
        let named = file.display().to_string();
        let given = [
            (GEMINI_ADC_ENV, "true"),
            (GOOGLE_CREDENTIALS_ENV, named.as_str()),
            ("GOOGLE_CLOUD_PROJECT", "p"),
        ];
        let auth = for_agent("gemini", &given).unwrap().auth.unwrap();
        let (resolved, mounts) = auth.resolve(&BTreeMap::new()).unwrap();
        assert_eq!(resolved["GOOGLE_CLOUD_PROJECT"], "p");
        assert_eq!(resolved[GEMINI_ADC_ENV], "true");
        assert!(mounts[0].readonly);
        assert_eq!(mounts[0].sandbox_path, resolved[GOOGLE_CREDENTIALS_ENV]);
    }

    #[cfg(unix)]
    #[test]
    fn agy_is_told_to_use_the_key_unless_the_image_has_its_own_settings() {
        let tmp = tempfile::tempdir().unwrap();
        let bin = tmp.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::os::unix::fs::symlink("/bin/echo", bin.join("agy")).unwrap();
        let auth = ContainerAuth::gemini_key("k").unwrap();
        let command = auth.launch().command.clone().unwrap();
        let run = || {
            let output = std::process::Command::new(&command[0])
                .args(&command[1..])
                .args(["acp", "--flag"])
                .env("HOME", tmp.path())
                .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            String::from_utf8(output.stdout).unwrap()
        };
        assert_eq!(run(), "acp --flag\n");
        let settings = tmp.path().join(".gemini/antigravity-cli/settings.json");
        let written = std::fs::read_to_string(&settings).unwrap();
        assert_eq!(written, "{\"modelProvider\":\"gemini\"}\n");
        std::fs::write(&settings, "{}").unwrap();
        run();
        assert_eq!(std::fs::read_to_string(&settings).unwrap(), "{}");
    }

    #[test]
    fn container_backend_resolves_from_policy() {
        let p = container_policy();
        let cfg = container_config_from_policy(
            &p,
            Some("claude-sonnet-4-6"),
            &env(&[(OAUTH_TOKEN_ENV, "tok")]),
        )
        .unwrap()
        .unwrap();
        assert_eq!(cfg.image, "flywheel-agent:latest");
        assert_eq!(cfg.model, "claude-sonnet-4-6");
        assert!(cfg.auth.as_ref().unwrap().is_subscription());
        assert_eq!(cfg.exec_timeout, None);
        assert_eq!(cfg.network_policy.as_deref(), Some("deny"));
        assert_eq!(cfg.allow_hosts, vec!["api.github.com"]);
        assert_eq!(cfg.egress_network, None);
        assert_eq!(cfg.management_timeout, Some(Duration::from_secs_f64(7.5)));
        assert!(cfg.preflight);
    }

    #[test]
    fn container_model_in_policy_wins_over_fallback() {
        let mut p = with_auth("none");
        p.sandbox.container.model = "claude-opus-4-8".into();
        let cfg = container_config_from_policy(&p, Some("fallback"), &BTreeMap::new())
            .unwrap()
            .unwrap();
        assert_eq!(cfg.model, "claude-opus-4-8");
        assert!(cfg.auth.is_none());
    }

    #[test]
    fn missing_model_is_an_error() {
        let p = with_auth("none");
        assert_eq!(
            container_config_from_policy(&p, None, &BTreeMap::new()).unwrap_err(),
            ConfigError::MissingModel
        );
    }

    #[test]
    fn missing_token_surfaces_through_the_bridge() {
        let p = container_policy();
        let err = container_config_from_policy(&p, Some("m"), &BTreeMap::new()).unwrap_err();
        assert!(matches!(err, ConfigError::MissingToken { .. }));
    }

    #[test]
    fn worktree_backend_resolves_to_none_and_wraps_nothing() {
        let p = WorkPolicy::default();
        assert!(
            container_config_from_policy(&p, Some("m"), &BTreeMap::new())
                .unwrap()
                .is_none()
        );
        let inner: Arc<dyn SubmitStrategy> = Arc::new(PlainDirectoryStrategy::new("/tmp/x"));
        let out = maybe_wrap_for_backend(
            Arc::clone(&inner),
            Some(&p),
            Some("m"),
            &BTreeMap::new(),
            builder(),
            quiet(),
        )
        .unwrap();
        assert!(Arc::ptr_eq(&inner, &out));
        let out = maybe_wrap_for_backend(
            Arc::clone(&inner),
            None,
            None,
            &BTreeMap::new(),
            builder(),
            quiet(),
        )
        .unwrap();
        assert!(Arc::ptr_eq(&inner, &out));
    }

    #[test]
    fn container_backend_wraps_inner_and_logs_selection() {
        let p = container_policy();
        let inner: Arc<dyn SubmitStrategy> = Arc::new(PlainDirectoryStrategy::new("/tmp/x"));
        let lines: Arc<std::sync::Mutex<Vec<String>>> = Arc::default();
        let sink = Arc::clone(&lines);
        let out = maybe_wrap_for_backend(
            Arc::clone(&inner),
            Some(&p),
            Some("claude-sonnet-4-6"),
            &env(&[(OAUTH_TOKEN_ENV, "tok")]),
            builder(),
            Arc::new(move |line| sink.lock().unwrap().push(line.to_owned())),
        )
        .unwrap();
        assert!(!Arc::ptr_eq(&inner, &out));
        assert_eq!(
            lines.lock().unwrap().as_slice(),
            [
                "backend=container image=flywheel-agent:latest model=claude-sonnet-4-6 auth=oauth network=deny"
            ]
        );
    }

    #[test]
    fn subscription_auth_with_api_key_in_container_env_is_rejected() {
        let p = container_policy();
        let host_env = env(&[(OAUTH_TOKEN_ENV, "tok"), (API_KEY_ENV, "sk-host")]);
        let cfg = container_config_from_policy(&p, Some("m"), &host_env)
            .unwrap()
            .unwrap();
        assert!(cfg.env.is_empty());
        let inner: Arc<dyn SubmitStrategy> = Arc::new(PlainDirectoryStrategy::new("/tmp/x"));
        ContainerSubmitStrategy::new(Arc::clone(&inner), cfg.clone(), builder()).unwrap();
        let mut conflicting = cfg;
        conflicting
            .env
            .insert(API_KEY_ENV.into(), "sk-container".into());
        assert_eq!(
            ContainerSubmitStrategy::new(inner, conflicting, builder())
                .err()
                .unwrap(),
            AuthError::ApiKeyConflict
        );
    }
}

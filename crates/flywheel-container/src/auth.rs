use crate::docker::{DEFAULT_AGENT_HOME, VolumeMount};
use std::collections::BTreeMap;
use std::fmt;

pub const OAUTH_TOKEN_ENV: &str = "CLAUDE_CODE_OAUTH_TOKEN";
pub const API_KEY_ENV: &str = "ANTHROPIC_API_KEY";
pub const OPENAI_API_KEY_ENV: &str = "OPENAI_API_KEY";
pub const CODEX_API_KEY_ENV: &str = "CODEX_API_KEY";
pub const CODEX_LOGIN_DIR_ENV: &str = "FLYWHEEL_CONTAINER_CODEX_HOME";
pub const GEMINI_API_KEY_ENV: &str = "GEMINI_API_KEY";
pub const GEMINI_ADC_ENV: &str = "AGY_ADC_AUTH";
pub const GOOGLE_CREDENTIALS_ENV: &str = "GOOGLE_APPLICATION_CREDENTIALS";

const ADC_FILE: &str = "/run/flywheel/google-adc.json";

const CODEX_KEY_PROVIDER: [&str; 4] = [
    "-c",
    r#"model_provider="openai-key""#,
    "-c",
    r#"model_providers.openai-key={name="OpenAI",base_url="https://api.openai.com/v1",env_key="OPENAI_API_KEY",wire_api="responses"}"#,
];

const AGY_WITH_KEY: &str = r#"F="$HOME/.gemini/antigravity-cli/settings.json"
[ -e "$F" ] || { mkdir -p "${F%/*}" && printf '{"modelProvider":"gemini"}\n' > "$F"; } || exit 1
exec agy "$@""#;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AuthError {
    #[error("ContainerAuth::oauth_token requires a non-empty token")]
    EmptyToken,
    #[error("ContainerAuth::api_key requires a non-empty key")]
    EmptyKey,
    #[error(
        "{API_KEY_ENV} is set in the container env alongside a subscription auth; the CLI \
         prefers the key over the subscription, so the session would never be used. Remove \
         {API_KEY_ENV} to authenticate with the subscription."
    )]
    ApiKeyConflict,
}

#[derive(Clone, PartialEq, Eq)]
pub struct ContainerAuth {
    env: BTreeMap<String, String>,
    mounts: Vec<VolumeMount>,
    subscription: bool,
    launch: Launch,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Launch {
    pub command: Option<Vec<String>>,
    pub extra_cli_args: Vec<String>,
}

impl fmt::Debug for ContainerAuth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ContainerAuth")
            .field("env_keys", &self.env.keys().collect::<Vec<_>>())
            .field("mounts", &self.mounts)
            .field("subscription", &self.subscription)
            .finish()
    }
}

fn expand_user(path: &str) -> String {
    let Some(rest) = path.strip_prefix('~') else {
        return path.to_owned();
    };
    if !(rest.is_empty() || rest.starts_with('/')) {
        return path.to_owned();
    }
    match std::env::var("HOME") {
        Ok(home) if !home.is_empty() => format!("{}{rest}", home.trim_end_matches('/')),
        _ => path.to_owned(),
    }
}

impl ContainerAuth {
    pub fn oauth_token(token: impl Into<String>) -> Result<Self, AuthError> {
        let token = token.into();
        if token.is_empty() {
            return Err(AuthError::EmptyToken);
        }
        Ok(Self {
            env: BTreeMap::from([(OAUTH_TOKEN_ENV.to_owned(), token)]),
            mounts: Vec::new(),
            subscription: true,
            launch: Launch::default(),
        })
    }

    pub fn session(claude_dir: Option<&str>) -> Self {
        let host = expand_user(claude_dir.unwrap_or("~/.claude"));
        let sandbox = format!("{DEFAULT_AGENT_HOME}/.claude");
        Self {
            env: BTreeMap::from([("HOME".to_owned(), DEFAULT_AGENT_HOME.to_owned())]),
            mounts: vec![VolumeMount::new(host, sandbox)],
            subscription: true,
            launch: Launch::default(),
        }
    }

    pub fn api_key(key: impl Into<String>) -> Result<Self, AuthError> {
        Self::key_in(API_KEY_ENV, key.into())
    }

    pub fn codex_login(dir: &str) -> Self {
        let sandbox = format!("{DEFAULT_AGENT_HOME}/.codex");
        Self {
            env: BTreeMap::from([("CODEX_HOME".to_owned(), sandbox.clone())]),
            mounts: vec![VolumeMount::new(dir, sandbox)],
            subscription: false,
            launch: Launch::default(),
        }
    }

    pub fn codex_key(key: impl Into<String>) -> Result<Self, AuthError> {
        Ok(Self {
            launch: Launch {
                command: None,
                extra_cli_args: CODEX_KEY_PROVIDER.map(str::to_owned).to_vec(),
            },
            ..Self::key_in(OPENAI_API_KEY_ENV, key.into())?
        })
    }

    pub fn gemini_key(key: impl Into<String>) -> Result<Self, AuthError> {
        Ok(Self {
            launch: Launch {
                command: Some(
                    ["sh", "-c", AGY_WITH_KEY, "agy"]
                        .map(str::to_owned)
                        .to_vec(),
                ),
                extra_cli_args: Vec::new(),
            },
            ..Self::key_in(GEMINI_API_KEY_ENV, key.into())?
        })
    }

    pub fn gemini_adc(credentials: &str, project: BTreeMap<String, String>) -> Self {
        let mut env = project;
        env.insert(GEMINI_ADC_ENV.to_owned(), "true".to_owned());
        env.insert(GOOGLE_CREDENTIALS_ENV.to_owned(), ADC_FILE.to_owned());
        Self {
            env,
            mounts: vec![VolumeMount::new(credentials, ADC_FILE).readonly()],
            subscription: false,
            launch: Launch::default(),
        }
    }

    fn key_in(name: &str, key: String) -> Result<Self, AuthError> {
        if key.is_empty() {
            return Err(AuthError::EmptyKey);
        }
        Ok(Self {
            env: BTreeMap::from([(name.to_owned(), key)]),
            mounts: Vec::new(),
            subscription: false,
            launch: Launch::default(),
        })
    }

    pub fn launch(&self) -> &Launch {
        &self.launch
    }

    pub fn is_subscription(&self) -> bool {
        self.subscription
    }

    pub fn resolve(
        &self,
        base_env: &BTreeMap<String, String>,
    ) -> Result<(BTreeMap<String, String>, Vec<VolumeMount>), AuthError> {
        if self.subscription && base_env.contains_key(API_KEY_ENV) {
            return Err(AuthError::ApiKeyConflict);
        }
        Ok((self.env.clone(), self.mounts.clone()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    #[test]
    fn oauth_token_sets_env_no_mounts() {
        let (resolved, mounts) = ContainerAuth::oauth_token("tok-123")
            .unwrap()
            .resolve(&BTreeMap::new())
            .unwrap();
        assert_eq!(resolved, env(&[(OAUTH_TOKEN_ENV, "tok-123")]));
        assert!(mounts.is_empty());
    }

    #[test]
    fn session_mounts_credentials_and_sets_home() {
        let (resolved, mounts) = ContainerAuth::session(None)
            .resolve(&BTreeMap::new())
            .unwrap();
        assert_eq!(resolved, env(&[("HOME", DEFAULT_AGENT_HOME)]));
        assert_eq!(mounts.len(), 1);
        assert_eq!(mounts[0].host_path, expand_user("~/.claude"));
        assert!(mounts[0].host_path.ends_with("/.claude"));
        assert!(!mounts[0].host_path.starts_with('~'));
        assert_eq!(
            mounts[0].sandbox_path,
            format!("{DEFAULT_AGENT_HOME}/.claude")
        );
        assert!(!mounts[0].readonly);
    }

    #[test]
    fn session_honors_custom_claude_dir() {
        let (_, mounts) = ContainerAuth::session(Some("/tmp/creds"))
            .resolve(&BTreeMap::new())
            .unwrap();
        assert_eq!(mounts[0].host_path, "/tmp/creds");
    }

    #[test]
    fn expand_user_only_rewrites_a_leading_tilde() {
        assert_eq!(expand_user("/abs/~"), "/abs/~");
        assert_eq!(expand_user("~other/x"), "~other/x");
        assert!(!expand_user("~").starts_with('~'));
    }

    #[test]
    fn api_key_sets_env() {
        let (resolved, mounts) = ContainerAuth::api_key("sk-ant-x")
            .unwrap()
            .resolve(&BTreeMap::new())
            .unwrap();
        assert_eq!(resolved, env(&[(API_KEY_ENV, "sk-ant-x")]));
        assert!(mounts.is_empty());
    }

    #[test]
    fn empty_token_or_key_rejected() {
        assert_eq!(
            ContainerAuth::oauth_token("").unwrap_err(),
            AuthError::EmptyToken
        );
        assert_eq!(ContainerAuth::api_key("").unwrap_err(), AuthError::EmptyKey);
    }

    #[test]
    fn subscription_rejects_api_key_in_env() {
        let base = env(&[(API_KEY_ENV, "sk-ant-x")]);
        assert_eq!(
            ContainerAuth::oauth_token("tok")
                .unwrap()
                .resolve(&base)
                .unwrap_err(),
            AuthError::ApiKeyConflict
        );
        assert_eq!(
            ContainerAuth::session(None).resolve(&base).unwrap_err(),
            AuthError::ApiKeyConflict
        );
        assert!(AuthError::ApiKeyConflict.to_string().contains(API_KEY_ENV));
    }

    #[test]
    fn api_key_mode_coexists_with_api_key_env() {
        let base = env(&[(API_KEY_ENV, "sk-ant-x")]);
        let (resolved, _) = ContainerAuth::api_key("sk-ant-x")
            .unwrap()
            .resolve(&base)
            .unwrap();
        assert_eq!(resolved, base);
    }

    #[test]
    fn debug_redacts_secret_values() {
        let rendered = format!("{:?}", ContainerAuth::oauth_token("super-secret").unwrap());
        assert!(rendered.contains(OAUTH_TOKEN_ENV));
        assert!(!rendered.contains("super-secret"));
    }
}

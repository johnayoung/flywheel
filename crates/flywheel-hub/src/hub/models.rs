use super::{Hub, HubError};
use crate::agent::{self, SessionKind};
use crate::models::{self, Listed, Stamp};
use crate::state::StateError;
use serde::Serialize;

#[derive(Debug, Clone, Serialize)]
pub struct AgentModels {
    pub kind: SessionKind,
    pub label: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    #[serde(flatten)]
    pub listed: Listed,
}

impl Hub {
    pub fn agent_models(
        &self,
        kind: Option<SessionKind>,
        account: Option<&str>,
    ) -> Result<Vec<AgentModels>, HubError> {
        let Some(kind) = kind else {
            if account.is_some_and(|a| !a.trim().is_empty()) {
                return Err(
                    StateError::Invalid("name the account's agent with kind".into()).into(),
                );
            }
            return Ok(std::thread::scope(|scope| {
                let asked: Vec<_> = SessionKind::agents()
                    .map(|kind| (kind, scope.spawn(move || self.models_of(kind, None))))
                    .collect();
                asked
                    .into_iter()
                    .map(|(kind, asked)| {
                        asked.join().unwrap_or_else(|_| {
                            view(kind, None, Listed::failed("the lookup failed".into()))
                        })
                    })
                    .collect()
            }));
        };
        if !kind.is_agent() {
            return Err(StateError::Invalid(format!(
                "a shell has no models: name {}",
                agent::agents_or()
            ))
            .into());
        }
        let account = self.chosen_account(kind, account)?;
        Ok(vec![self.models_of(kind, account)])
    }

    fn models_of(&self, kind: SessionKind, account: Option<String>) -> AgentModels {
        let listed = self
            .list_models(kind, account.as_deref())
            .unwrap_or_else(Listed::failed);
        view(kind, account, listed)
    }

    fn list_models(&self, kind: SessionKind, account: Option<&str>) -> Result<Listed, String> {
        let name = self.options.agents.program(kind).unwrap_or_default();
        let program = agent::which_agent(name)
            .ok_or_else(|| format!("{name} is not installed (not found on PATH)"))?;
        let (mut env, _) = self.login_env(kind, account).map_err(|e| e.to_string())?;
        if kind == SessionKind::Gemini {
            env.set.push((
                agent::gemini::NO_AUTO_UPDATE_ENV.to_owned(),
                "true".to_owned(),
            ));
        }
        let stamp = Stamp::of(kind, &program);
        Ok(self
            .models
            .get((kind, account.map(str::to_owned)), stamp, move || {
                models::look_up(kind, &program, &env)
            }))
    }
}

fn view(kind: SessionKind, account: Option<String>, listed: Listed) -> AgentModels {
    AgentModels {
        kind,
        label: kind.traits().label,
        account,
        listed,
    }
}

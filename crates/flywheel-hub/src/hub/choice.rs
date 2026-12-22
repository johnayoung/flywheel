use super::starts::{refused, trimmed};
use super::{Hub, HubError};
use crate::agent::{AgentLaunch, SessionKind, crossing};
use crate::state::SessionRecord;

#[derive(Debug, Clone, Default)]
pub struct Wanted<'a> {
    pub agent: Option<&'a str>,
    pub model: Option<&'a str>,
    pub account: Option<&'a str>,
}

#[derive(Debug, Clone)]
pub(super) struct Choice {
    pub kind: SessionKind,
    pub launch: AgentLaunch,
    pub account: Option<String>,
    pub note: Option<String>,
}

impl Hub {
    pub(super) fn choose_agent(
        &self,
        like: &SessionRecord,
        asker: SessionKind,
        wanted: &Wanted<'_>,
    ) -> Result<Choice, HubError> {
        let named = crossing::chosen(wanted.agent).map_err(refused)?;
        let kind = named.unwrap_or(like.kind);
        let given = like.launch.clone().unwrap_or_default();
        let (mut launch, account, note) = if kind == like.kind {
            (given, like.account.clone(), None)
        } else {
            let crossed = crossing::cross(like.kind, &given, kind);
            (crossed.launch, None, Some(crossed.note))
        };
        let model = trimmed(wanted.model);
        if let Some(model) = &model {
            let claude = SessionKind::Claude;
            if named.is_some() || kind != claude || asker != claude {
                crossing::check_model(kind, model).map_err(refused)?;
            }
            launch.model = Some(model.clone());
        }
        let account = match wanted.account.map(str::trim).filter(|a| !a.is_empty()) {
            Some(asked) => self.login_named(kind, asked)?,
            None => account,
        };
        Ok(Choice {
            kind,
            launch,
            account,
            note,
        })
    }

    pub(crate) fn choice_note(&self, like: &str, agent: Option<&str>) -> String {
        let Ok(like) = self.store().session(like).cloned() else {
            return String::new();
        };
        match crossing::chosen(agent) {
            Ok(Some(kind)) if kind != like.kind => {
                let given = like.launch.clone().unwrap_or_default();
                format!(" {}", crossing::cross(like.kind, &given, kind).note)
            }
            _ => String::new(),
        }
    }
}

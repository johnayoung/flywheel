use super::{Hub, HubError};
use crate::accounts::{self, Account, AccountError, codex};
use crate::agent::{self, SessionKind};
use crate::conversations::Conversation;
use crate::report;
use crate::review::runner::EnvChange;
use crate::state::{SessionRecord, StateError};
use crate::telemetry::reduce::RateWindow;
use serde::Serialize;
use std::collections::BTreeMap;
use std::path::Path;

pub const DEFAULT_LOGIN: &str = "default";

#[derive(Debug, Clone, Serialize)]
pub struct AccountView {
    #[serde(flatten)]
    pub account: Account,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub signed_in: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub login_command: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub quota: Vec<RateWindow>,
}

#[derive(Debug, Clone, Serialize)]
pub struct AgentAccounts {
    pub kind: SessionKind,
    pub label: &'static str,
    pub supported: bool,
    pub binds_conversations: bool,
    pub note: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub quota: Vec<RateWindow>,
    pub quota_refuse_pct: f64,
    pub accounts: Vec<AccountView>,
}

fn invalid(e: &AccountError) -> HubError {
    StateError::Invalid(e.to_string()).into()
}

fn given(asked: Option<&str>) -> Option<&str> {
    asked.map(str::trim).filter(|a| !a.is_empty())
}

impl Hub {
    pub fn agent_accounts(&self) -> Vec<AgentAccounts> {
        SessionKind::agents()
            .map(|kind| {
                let store = accounts::store_of(kind);
                AgentAccounts {
                    kind,
                    label: kind.traits().label,
                    supported: store.is_some(),
                    binds_conversations: store.is_some_and(accounts::Store::binds_conversations),
                    note: store.map_or_else(
                        || accounts::unsupported(kind),
                        |store| store.note().to_owned(),
                    ),
                    quota: self.account_quota(kind, None),
                    quota_refuse_pct: super::quota::REFUSE_PCT,
                    accounts: accounts::of(kind, self.state_dir())
                        .into_iter()
                        .map(|account| self.account_view(kind, account))
                        .collect(),
                }
            })
            .collect()
    }

    pub fn claude_accounts(&self) -> serde_json::Value {
        let kind = SessionKind::Claude;
        let accounts: Vec<AccountView> = accounts::list(self.state_dir())
            .into_iter()
            .map(|account| self.account_view(kind, account))
            .collect();
        serde_json::json!({
            "accounts": accounts,
            "note": accounts::CONNECTOR_NOTE,
            "quota": self.account_quota(kind, None),
            "quota_refuse_pct": super::quota::REFUSE_PCT,
        })
    }

    pub fn account_named(&self, kind: SessionKind, name: &str) -> Option<AccountView> {
        accounts::of(kind, self.state_dir())
            .into_iter()
            .find(|a| a.name == name)
            .map(|account| self.account_view(kind, account))
    }

    fn account_view(&self, kind: SessionKind, account: Account) -> AccountView {
        let home = accounts::store_of(kind) == Some(accounts::Store::Home);
        AccountView {
            signed_in: home
                .then(|| codex::sign_in(self.state_dir(), &account.name, self.codex_program()))
                .and_then(codex::SignIn::known),
            login_command: home.then(|| codex::login_command(self.state_dir(), &account.name)),
            quota: self.account_quota(kind, Some(&account.name)),
            account,
        }
    }

    pub fn codex_program(&self) -> &str {
        &self.options.agents.codex
    }

    pub fn add_codex_login(&self, name: &str) -> Result<(), AccountError> {
        codex::add(self.state_dir(), name, self.options.codex_home.as_deref())
    }

    pub(crate) fn check_account(&self, kind: SessionKind, name: &str) -> Result<(), HubError> {
        accounts::check(kind, self.state_dir(), name, &self.options.agents).map_err(|e| invalid(&e))
    }

    pub(super) fn login_env(
        &self,
        kind: SessionKind,
        account: Option<&str>,
    ) -> Result<(EnvChange, Option<accounts::Launch>), HubError> {
        let mut env = EnvChange {
            set: Vec::new(),
            remove: agent::inherited_agent_env()
                .chain([report::SOCKET_ENV, report::SECRET_ENV])
                .map(str::to_owned)
                .collect(),
        };
        let mut login = None;
        if let Some(account) = account.filter(|_| kind.traits().takes_account) {
            let mut found = accounts::launch(
                kind,
                self.state_dir(),
                account,
                self.options.codex_home.as_deref(),
            )
            .map_err(|e| invalid(&e))?;
            env.set.append(&mut found.env);
            env.remove
                .extend(found.env_remove.iter().map(|name| (*name).to_owned()));
            login = Some(found);
        } else if std::env::var_os(codex::HOME_ENV)
            .is_some_and(|home| codex::is_login_home(Path::new(&home)))
        {
            env.remove.push(codex::HOME_ENV.to_owned());
        }
        Ok((env, login))
    }

    pub(crate) fn chosen_account(
        &self,
        kind: SessionKind,
        asked: Option<&str>,
    ) -> Result<Option<String>, HubError> {
        let Some(name) = given(asked) else {
            return Ok(None);
        };
        if name == DEFAULT_LOGIN
            && !accounts::of(kind, self.state_dir())
                .iter()
                .any(|a| a.name == name)
        {
            return Ok(None);
        }
        self.check_account(kind, name)?;
        Ok(Some(name.to_owned()))
    }

    pub(crate) fn account_to_resume(
        &self,
        kind: SessionKind,
        conversation: &str,
        asked: Option<&str>,
    ) -> Result<Option<String>, HubError> {
        let binds = accounts::store_of(kind).is_some_and(accounts::Store::binds_conversations);
        if !binds {
            return self.chosen_account(kind, asked);
        }
        let own = codex::login_of_conversation(self.state_dir(), conversation);
        if given(asked).is_none() {
            return self.chosen_account(kind, own.as_deref());
        }
        let chosen = self.chosen_account(kind, asked)?;
        if chosen == own {
            return Ok(chosen);
        }
        let named = |login: Option<&str>| {
            login.map_or_else(
                || "the CLI's own login".to_owned(),
                |name| format!("login {name}"),
            )
        };
        Err(StateError::Invalid(format!(
            "conversation {conversation} was held under {}: {} may not be able to read its \
             history, so it is not resumed there. Resume it under its own login, or hand its \
             session over to a new one (`fw hub continue SESSION --prompt TEXT --account {}`)",
            named(own.as_deref()),
            named(chosen.as_deref()),
            chosen.as_deref().unwrap_or(DEFAULT_LOGIN),
        ))
        .into())
    }

    pub(super) fn latest_conversation(
        &self,
        kind: SessionKind,
        folder: &Path,
        asked: Option<&str>,
    ) -> Option<Conversation> {
        let logins = self.conversation_logins(kind);
        let asked = given(asked)
            .filter(|_| accounts::store_of(kind).is_some_and(accounts::Store::binds_conversations));
        let limit = asked.map_or(1, |_| crate::conversations::MAX_LIMIT);
        self.list_conversations(kind, folder, limit)?
            .into_iter()
            .find(|c| {
                asked.is_none_or(|name| {
                    logins.get(&c.id).map_or(DEFAULT_LOGIN, String::as_str) == name
                })
            })
    }

    pub(super) fn conversation_logins(&self, kind: SessionKind) -> BTreeMap<String, String> {
        if accounts::store_of(kind).is_some_and(accounts::Store::binds_conversations) {
            codex::logins_of_conversations(self.state_dir())
        } else {
            BTreeMap::new()
        }
    }

    pub(super) fn note_conversation_login(&self, record: &SessionRecord, conversation: &str) {
        let binds =
            accounts::store_of(record.kind).is_some_and(accounts::Store::binds_conversations);
        let Some(account) = record.account.as_deref().filter(|_| binds) else {
            return;
        };
        if let Err(e) = codex::note_conversation(self.state_dir(), conversation, account) {
            eprintln!(
                "fw hub: session {}: its conversation's login was not kept: {e}",
                record.id
            );
        }
    }
}

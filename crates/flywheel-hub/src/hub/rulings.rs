use super::HubEvent;
use super::{Hub, HubError};
use crate::rulings::{self, Ruling, RulingAction, RulingError};
use crate::state::StateError;

impl From<RulingError> for HubError {
    fn from(e: RulingError) -> Self {
        StateError::Invalid(e.0).into()
    }
}

pub(crate) fn check_prompt(id: &str) -> String {
    format!(
        "Can it be a check? Land one, then record_ruling link {id} with enforced_by and \
         pointer; if it is judgment only, link {id} enforced_by judgment."
    )
}

impl Hub {
    pub fn rulings(&self, id: &str) -> Vec<Ruling> {
        self.store()
            .session(id)
            .map(|r| r.rulings.clone())
            .unwrap_or_default()
    }

    pub fn agent_ruling(&self, caller: &str, action: RulingAction) -> Result<String, HubError> {
        let (name, folder, workspace) = {
            let store = self.store();
            let record = store.session(caller)?;
            (
                record.name.clone(),
                record.cwd.clone(),
                record.workspace_id.clone(),
            )
        };
        let said = match action {
            RulingAction::Record(mut new) => {
                if let Some(given) = &new.enforced_by {
                    new.enforced_by = Some(rulings::check_enforcement(given, &folder)?);
                }
                let now = chrono::Utc::now();
                let (ruling, replaced) = self.store().update_session(caller, |record| {
                    rulings::record(&mut record.rulings, &new, &name, now)
                })??;
                self.log_hub_event(
                    rulings::RECORDED_EVENT,
                    Some(caller),
                    serde_json::json!({
                        "ruling": ruling.id,
                        "topic": ruling.topic,
                        "text": ruling.text,
                        "replaced": replaced.as_ref().map(|r| &r.id),
                        "enforced_by": ruling.enforced_by,
                        "once": ruling.once,
                        "workspace": workspace,
                    }),
                );
                self.emit(HubEvent::Sessions);
                let recorded = match replaced {
                    Some(old) => match (&old.enforced_by, &ruling.enforced_by) {
                        (Some(link), None) => format!(
                            "Recorded {} (replaces {}; its link {} is dropped: link {} again if it \
                             still enforces this).",
                            ruling.id,
                            old.id,
                            link.tag(),
                            ruling.id
                        ),
                        _ => format!("Recorded {} (replaces {}).", ruling.id, old.id),
                    },
                    None => format!("Recorded {}.", ruling.id),
                };
                if ruling.enforced_by.is_some() {
                    recorded
                } else {
                    format!("{recorded}\n{}", check_prompt(&ruling.id))
                }
            }
            RulingAction::Retire(which) => {
                let gone = self.store().update_session(caller, |record| {
                    rulings::retire(&mut record.rulings, &which)
                })??;
                self.log_hub_event(
                    rulings::RETIRED_EVENT,
                    Some(caller),
                    serde_json::json!({
                        "ruling": gone.id,
                        "topic": gone.topic,
                        "text": gone.text,
                        "workspace": workspace,
                    }),
                );
                self.emit(HubEvent::Sessions);
                format!("Retired {}.", gone.id)
            }
            RulingAction::Link(which, given) => {
                let enforcement = rulings::check_enforcement(&given, &folder)?;
                let (linked, previous) = self.store().update_session(caller, |record| {
                    rulings::link(&mut record.rulings, &which, enforcement)
                })??;
                self.log_hub_event(
                    rulings::LINKED_EVENT,
                    Some(caller),
                    serde_json::json!({
                        "ruling": linked.id,
                        "topic": linked.topic,
                        "text": linked.text,
                        "enforced_by": linked.enforced_by,
                        "previous": previous,
                        "workspace": workspace,
                    }),
                );
                self.emit(HubEvent::Sessions);
                let tag = linked
                    .enforced_by
                    .as_ref()
                    .map(rulings::Enforcement::tag)
                    .unwrap_or_default();
                format!("Linked {} to {tag}.", linked.id)
            }
            RulingAction::List => String::new(),
        };
        let held = self.rulings(caller);
        let list = if held.is_empty() {
            "You hold no rulings.".to_owned()
        } else {
            let mut lines = vec![format!("Your rulings ({}):", held.len())];
            lines.extend(held.iter().map(|r| {
                rulings::lines(std::slice::from_ref(r))
                    .into_iter()
                    .next()
                    .unwrap_or_default()
            }));
            lines.join("\n")
        };
        Ok(if said.is_empty() {
            list
        } else {
            format!("{said}\n{list}")
        })
    }

    pub(crate) fn ruling_lines(&self, id: &str, heading: &str) -> Vec<String> {
        let citing = self
            .store()
            .session(id)
            .ok()
            .and_then(|r| r.work_state.as_ref().map(|s| s.text.clone()))
            .unwrap_or_default();
        let shown = rulings::compact_lines(&self.rulings(id), &citing, rulings::BRIEF_MAX_CHARS);
        if shown.is_empty() {
            return shown;
        }
        let mut lines = vec![heading.to_owned()];
        lines.extend(shown);
        lines
    }

    pub fn inherit_rulings(&self, from: &str, to: &str) {
        let inherited = self.rulings(from);
        if inherited.is_empty() {
            return;
        }
        match self.store().update_session(to, |record| {
            rulings::inherit(&mut record.rulings, &inherited)
        }) {
            Ok(added) => self.log_hub_event(
                rulings::INHERITED_EVENT,
                Some(to),
                serde_json::json!({ "from": from, "count": added }),
            ),
            Err(e) => eprintln!("fw hub: rulings of {from}: not passed on: {e}"),
        }
    }
}

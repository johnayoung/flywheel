use super::Hub;
use crate::budget::{Reading, SAMPLE_EVENT, TICK};
use serde::Serialize;
use std::sync::Arc;
use std::time::Duration;

const FLEET_SINCE: Duration = Duration::from_secs(15 * 60);
pub const READ_WINDOW: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, Serialize)]
pub struct HostSample {
    pub host: String,
    pub ts: i64,
    pub sample: serde_json::Value,
}

#[derive(Debug, Clone, Serialize)]
pub struct BudgetView {
    pub host: String,
    #[serde(flatten)]
    pub reading: Reading,
    pub disks: Vec<crate::sweep::disk::DiskUse>,
    pub sweep: SweepView,
    pub fleet: Vec<HostSample>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SweepView {
    pub enabled: bool,
    pub high_watermark: u8,
    pub low_watermark: u8,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last: Option<crate::sweep::LastSweep>,
}

impl Hub {
    pub(crate) fn budget_env(
        &self,
        record: &crate::state::SessionRecord,
        explicit: &[(String, String)],
    ) -> Vec<(String, String)> {
        if record.no_build_budget {
            return Vec::new();
        }
        let mut env = self.budget.env_for(explicit);
        let value = |key: &str| {
            explicit
                .iter()
                .rev()
                .find(|(k, _)| k == key)
                .map(|(_, v)| std::ffi::OsString::from(v))
                .or_else(|| std::env::var_os(key))
        };
        if self.budget.config().enabled
            && value(crate::budget::shared::ENV).is_none()
            && let Some(shared) =
                crate::budget::shared::for_cwd(&self.options.state_dir, &record.cwd)
        {
            env.extend(shared.env(value(crate::budget::shared::BASEDIRS_ENV).as_deref()));
        }
        env
    }

    pub(crate) fn start_budget(self: &Arc<Self>) {
        if !self.budget.ticks() {
            return;
        }
        let weak = Arc::downgrade(self);
        let spawned = std::thread::Builder::new()
            .name("hub-budget".into())
            .spawn(move || {
                loop {
                    std::thread::sleep(TICK);
                    let Some(hub) = weak.upgrade() else {
                        break;
                    };
                    if hub.queue_runtime().is_stopped() {
                        break;
                    }
                    let (reading, due) = hub.budget.tick();
                    if due {
                        let mut body = crate::budget::sample_body(&reading);
                        body["disks"] = serde_json::to_value(hub.workspace_disks())
                            .unwrap_or(serde_json::Value::Null);
                        hub.log_hub_event(SAMPLE_EVENT, None, body);
                    }
                }
            });
        if let Err(e) = spawned {
            eprintln!(
                "fw hub: build budget: its pool is not watched: cannot start its thread: {e}"
            );
        }
    }

    pub fn budget_view(&self) -> BudgetView {
        let mut reading = self.budget.read(READ_WINDOW);
        if let Some(sessions) = reading.pool.as_mut().and_then(|p| p.sessions.as_mut()) {
            let store = self.store();
            for usage in sessions.iter_mut() {
                usage.name = usage
                    .session
                    .as_deref()
                    .and_then(|id| store.session(id).ok())
                    .map(|record| record.name.clone());
            }
        }
        let host = self.telemetry.host().to_owned();
        let since =
            crate::telemetry::now_ms() - i64::try_from(FLEET_SINCE.as_millis()).unwrap_or(i64::MAX);
        let fleet = self
            .telemetry
            .latest_per_host(SAMPLE_EVENT, since)
            .unwrap_or_default()
            .into_iter()
            .filter(|(from, _, _)| *from != host)
            .map(|(host, ts, sample)| HostSample { host, ts, sample })
            .collect();
        let config = self.options.build_sweep;
        BudgetView {
            host,
            reading,
            disks: self.workspace_disks(),
            sweep: SweepView {
                enabled: config.enabled,
                high_watermark: config.high_watermark,
                low_watermark: config.low_watermark,
                last: self.last_sweep(),
            },
            fleet,
        }
    }
}

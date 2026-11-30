//! Quota as a resource (vision M4): before an agent starts another
//! session under its account, the hub reads that account's rate-limit
//! windows (the freshest reading of each, from any of its sessions'
//! status lines) and refuses the start when one is all but used up
//! (Claude's 7-day quota was the fleet's first ceiling, hit at two or
//! three workers). Close to it, the start goes ahead with a note.
//! Operator starts are never refused.

use super::{Hub, HubError};
use crate::agent::SessionKind;
use crate::state::SessionRecord;
use crate::telemetry::reduce::RateWindow;

/// At or past this much of a window used, an agent's start is refused.
pub const REFUSE_PCT: f64 = 95.0;
/// At or past this much, the start goes ahead with a note.
pub const WARN_PCT: f64 = 80.0;
/// A reading without a reset time counts this long (ms).
const UNDATED_FRESH_MS: i64 = 6 * 3600 * 1000;

impl Hub {
    /// The freshest reading of each rate-limit window for sessions of
    /// `kind` under `account` (`None`: the CLI's own login): windows that
    /// reset since are left out.
    pub fn account_quota(&self, kind: SessionKind, account: Option<&str>) -> Vec<RateWindow> {
        let now_ms = chrono::Utc::now().timestamp_millis();
        let ids: Vec<String> = self
            .store()
            .sessions()
            .iter()
            .filter(|s| s.kind == kind && s.account.as_deref() == account)
            .map(|s| s.id.clone())
            .collect();
        let mut freshest: Vec<RateWindow> = Vec::new();
        for id in ids {
            let Some(snap) = self.telemetry().snapshot(&id) else {
                continue;
            };
            for reading in snap.rate {
                let current = match reading.resets_at {
                    Some(reset) => reset * 1000 > now_ms,
                    None => now_ms - reading.at < UNDATED_FRESH_MS,
                };
                if !current {
                    continue;
                }
                match freshest.iter_mut().find(|w| w.window == reading.window) {
                    Some(have) if have.at >= reading.at => {}
                    Some(have) => *have = reading,
                    None => freshest.push(reading),
                }
            }
        }
        freshest.sort_by(|a, b| b.used_pct.total_cmp(&a.used_pct));
        freshest
    }

    /// Whether `from` may start another session under its account: `Err`
    /// when a window is at [`REFUSE_PCT`], else a note when one is past
    /// [`WARN_PCT`].
    pub(crate) fn quota_gate(&self, from: &SessionRecord) -> Result<Option<String>, HubError> {
        let windows = self.account_quota(from.kind, from.account.as_deref());
        let Some(top) = windows.first().filter(|w| w.used_pct >= WARN_PCT) else {
            return Ok(None);
        };
        let account = from.account.as_deref().map_or_else(
            || "the default login".to_owned(),
            |a| format!("account {a}"),
        );
        let said = format!(
            "{account}'s {} window is {:.0}% used{}",
            top.window,
            top.used_pct,
            resets(top.resets_at)
        );
        if top.used_pct < REFUSE_PCT {
            return Ok(Some(format!(
                "Note: {said}; this session's work counts against it too."
            )));
        }
        let room = self.accounts_with_room(from.kind, from.account.as_deref());
        Err(super::starts::refused(format!(
            "{said}: a new session would stop on it. Wait for the reset (a watch with at), \
             finish with the sessions you have, or ask the operator to start it{}",
            if room.is_empty() {
                ".".to_owned()
            } else {
                format!(" under {} (room left).", room.join(", "))
            }
        )))
    }

    /// Accounts (other than `except`) whose every known window is under
    /// [`WARN_PCT`] for `kind`: `name (7 day 40%)`, or `name (no reading
    /// yet)`; the CLI's own login as `default`.
    fn accounts_with_room(&self, kind: SessionKind, except: Option<&str>) -> Vec<String> {
        let mut names: Vec<Option<String>> = vec![None];
        names.extend(
            crate::accounts::list(self.state_dir())
                .into_iter()
                .map(|a| Some(a.name)),
        );
        names
            .into_iter()
            .filter(|n| n.as_deref() != except)
            .filter_map(|n| {
                let windows = self.account_quota(kind, n.as_deref());
                if windows.iter().any(|w| w.used_pct >= WARN_PCT) {
                    return None;
                }
                let name = n.unwrap_or_else(|| "default".into());
                Some(match windows.first() {
                    Some(top) => format!("{name} ({} {:.0}%)", top.window, top.used_pct),
                    None => format!("{name} (no reading yet)"),
                })
            })
            .collect()
    }
}

/// `, resetting 14:00 UTC` (or nothing).
fn resets(at: Option<i64>) -> String {
    at.and_then(|s| chrono::DateTime::from_timestamp(s, 0))
        .map(|t| format!(", resetting {}", t.format("%a %H:%M UTC")))
        .unwrap_or_default()
}

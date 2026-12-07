mod report;
pub mod schedule;
mod service;
pub mod store;
#[cfg(test)]
mod tests;

pub use report::{
    Counts, Delivery, FanoutLine, Inputs, Link, Live, LiveBlocked, LiveGate, LivePr, LiveStall,
    NEEDS_YOU, Named, NeedsYou, Report, WorkspaceDigest, build, rows_from,
};
pub use service::DigestService;

use chrono::{DateTime, Duration, NaiveTime, Utc};
use chrono_tz::Tz;
use serde::{Deserialize, Serialize};
use store::{Marker, Pending};

pub const STATE_FILE: &str = "digest.json";
pub const LOCK_FILE: &str = "digest.lock";
pub const GRACE: Duration = Duration::hours(2);
pub const CLAIM_TTL: Duration = Duration::minutes(5);
pub const MAX_SPAN: Duration = Duration::days(7);
pub const KEEP_RECENT: usize = 14;
pub const MAX_TIMES: usize = 8;
pub const CHANNELS: [&str; 3] = ["push", "browser", "plugin"];

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DigestSection {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub times: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timezone: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub channels: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quiet_if_empty: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ZoneSource {
    File,
    System,
    Utc,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Channels {
    pub push: bool,
    pub browser: bool,
    pub plugin: bool,
}

impl Default for Channels {
    fn default() -> Self {
        Self {
            push: true,
            browser: true,
            plugin: true,
        }
    }
}

impl Channels {
    pub fn names(self) -> Vec<&'static str> {
        CHANNELS
            .into_iter()
            .zip([self.push, self.browser, self.plugin])
            .filter_map(|(name, on)| on.then_some(name))
            .collect()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DigestConfig {
    pub times: Vec<NaiveTime>,
    pub timezone: Tz,
    pub zone_source: ZoneSource,
    pub channels: Channels,
    pub quiet_if_empty: bool,
}

impl Default for DigestConfig {
    fn default() -> Self {
        let (timezone, zone_source) = system_zone();
        Self {
            times: Vec::new(),
            timezone,
            zone_source,
            channels: Channels::default(),
            quiet_if_empty: true,
        }
    }
}

pub fn system_zone() -> (Tz, ZoneSource) {
    let named = std::env::var("TZ")
        .ok()
        .map(|tz| tz.trim_start_matches(':').to_owned())
        .filter(|tz| !tz.is_empty())
        .or_else(|| iana_time_zone::get_timezone().ok());
    match named.and_then(|name| name.parse::<Tz>().ok()) {
        Some(tz) => (tz, ZoneSource::System),
        None => (Tz::UTC, ZoneSource::Utc),
    }
}

pub fn parse_time_of_day(raw: &str) -> Result<NaiveTime, String> {
    let raw = raw.trim();
    let bad = || format!("{raw:?} is not a time of day (want HH:MM, 24-hour, e.g. \"08:00\")");
    let (h, m) = raw.split_once(':').ok_or_else(bad)?;
    if h.is_empty() || h.len() > 2 || m.len() != 2 {
        return Err(bad());
    }
    let h: u32 = h.parse().map_err(|_| bad())?;
    let m: u32 = m.parse().map_err(|_| bad())?;
    NaiveTime::from_hms_opt(h, m, 0).ok_or_else(bad)
}

impl DigestConfig {
    pub fn resolve(section: &DigestSection) -> Result<Self, Vec<String>> {
        let mut errors = Vec::new();
        let mut config = Self::default();
        if let Some(times) = &section.times {
            if times.len() > MAX_TIMES {
                errors.push(format!(
                    "digest.times: {} times; at most {MAX_TIMES}",
                    times.len()
                ));
            }
            for raw in times {
                match parse_time_of_day(raw) {
                    Ok(t) => config.times.push(t),
                    Err(message) => errors.push(format!("digest.times: {message}")),
                }
            }
            config.times.sort();
            config.times.dedup();
        }
        if let Some(raw) = &section.timezone {
            match raw.trim().parse::<Tz>() {
                Ok(tz) => {
                    config.timezone = tz;
                    config.zone_source = ZoneSource::File;
                }
                Err(_) => errors.push(format!(
                    "digest.timezone: {raw:?} is not an IANA time zone (e.g. \"Europe/Berlin\", \"America/New_York\", \"UTC\")"
                )),
            }
        }
        if let Some(list) = &section.channels {
            let mut channels = Channels {
                push: false,
                browser: false,
                plugin: false,
            };
            for name in list {
                match name.trim() {
                    "push" => channels.push = true,
                    "browser" => channels.browser = true,
                    "plugin" => channels.plugin = true,
                    other => errors.push(format!(
                        "digest.channels: {other:?} is not a channel (push, browser, plugin)"
                    )),
                }
            }
            if list.is_empty() {
                errors.push(
                    "digest.channels: empty; name at least one of push, browser, plugin (or remove digest.times to turn digests off)"
                        .to_owned(),
                );
            }
            config.channels = channels;
        }
        if let Some(quiet) = section.quiet_if_empty {
            config.quiet_if_empty = quiet;
        }
        if errors.is_empty() {
            Ok(config)
        } else {
            Err(errors)
        }
    }

    pub fn enabled(&self) -> bool {
        !self.times.is_empty()
    }

    pub fn times_text(&self) -> Vec<String> {
        self.times
            .iter()
            .map(|t| t.format("%H:%M").to_string())
            .collect()
    }

    pub fn fingerprint(&self) -> String {
        format!("{}@{}", self.times_text().join(","), self.timezone.name())
    }

    pub fn upcoming(&self, now: DateTime<Utc>, n: usize) -> Vec<DateTime<Utc>> {
        schedule::upcoming(&self.timezone, &self.times, now, n)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Due {
    Off,
    Idle,
    Skipped(DateTime<Utc>),
    Send(Pending),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Claimant {
    pub pid: u32,
    pub owner: String,
}

pub fn decide(
    marker: &mut Marker,
    config: &DigestConfig,
    now: DateTime<Utc>,
    me: &Claimant,
    alive: &dyn Fn(u32) -> bool,
) -> (Due, bool) {
    if !config.enabled() {
        return (Due::Off, false);
    }
    let fingerprint = config.fingerprint();
    if marker.schedule.as_deref() != Some(fingerprint.as_str()) {
        marker.schedule = Some(fingerprint);
        marker.armed_at = Some(now);
        return (Due::Idle, true);
    }
    let mut changed = false;
    if let Some(pending) = &mut marker.pending {
        let age = now - pending.claimed_at;
        let mine = pending.pid == me.pid && pending.owner == me.owner;
        let claimer_runs = mine || (pending.pid != me.pid && alive(pending.pid));
        if claimer_runs && age <= CLAIM_TTL {
            return (Due::Idle, false);
        }
        if !claimer_runs && age <= GRACE {
            pending.pid = me.pid;
            pending.owner.clone_from(&me.owner);
            pending.claimed_at = now;
            return (Due::Send(pending.clone()), true);
        }
        marker.pending = None;
        changed = true;
    }
    let tz = &config.timezone;
    let Some(due) = schedule::latest_at_or_before(tz, &config.times, now) else {
        return (Due::Idle, changed);
    };
    let floor = marker.last_slot.max(marker.armed_at);
    if floor.is_some_and(|floor| due <= floor) {
        return (Due::Idle, changed);
    }
    if now - due > GRACE {
        marker.last_slot = Some(due);
        return (Due::Skipped(due), true);
    }
    let since = marker
        .last_until
        .or_else(|| schedule::previous_before(tz, &config.times, due))
        .unwrap_or(due - Duration::days(1))
        .max(due - MAX_SPAN)
        .min(now);
    let pending = Pending {
        id: format!("dg-{}", due.timestamp()),
        slot: Some(due),
        since,
        until: now,
        pid: me.pid,
        owner: me.owner.clone(),
        claimed_at: now,
    };
    marker.last_slot = Some(due);
    marker.last_until = Some(now);
    marker.pending = Some(pending.clone());
    (Due::Send(pending), true)
}

pub fn finish(marker: &mut Marker, report: &Report) {
    if marker.pending.as_ref().is_some_and(|p| p.id == report.id) {
        marker.pending = None;
    }
    marker.recent.retain(|r| r.id != report.id);
    marker.recent.push(report.clone());
    let excess = marker.recent.len().saturating_sub(KEEP_RECENT);
    marker.recent.drain(..excess);
}

pub fn valid_id(id: &str) -> bool {
    id.strip_prefix("dg-")
        .map(|rest| rest.strip_prefix('m').unwrap_or(rest))
        .is_some_and(|digits| {
            !digits.is_empty() && digits.len() <= 20 && digits.bytes().all(|b| b.is_ascii_digit())
        })
}

pub fn splice_section(text: &str, section: &DigestSection) -> Result<String, String> {
    let body = toml::to_string(section).map_err(|e| e.to_string())?;
    let block = format!("[digest]\n{body}");
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let is_header = |line: &str| line.trim_start().starts_with('[');
    let is_digest = |line: &str| {
        let t = line.trim();
        t == "[digest]"
            || t.strip_prefix("[digest]")
                .is_some_and(|rest| rest.trim_start().starts_with('#'))
    };
    let mut out = String::with_capacity(text.len() + block.len());
    let mut i = 0;
    let mut replaced = false;
    while i < lines.len() {
        if !replaced && is_digest(lines[i]) {
            out.push_str(&block);
            i += 1;
            let start = i;
            while i < lines.len() && !is_header(lines[i]) {
                i += 1;
            }
            if i < lines.len() {
                let mut own = i;
                while own > start && lines[own - 1].trim_start().starts_with('#') {
                    own -= 1;
                }
                out.push('\n');
                for line in &lines[own..i] {
                    out.push_str(line);
                }
            }
            replaced = true;
            continue;
        }
        out.push_str(lines[i]);
        i += 1;
    }
    if !replaced {
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(&block);
    }
    Ok(out)
}

mod codex;

pub use codex::{
    CODEX_UNKNOWN_MODEL, CodexCursor, CodexLine, CodexTotals, codex_line, codex_usage,
    own_history_from,
};

use crate::agentlog::{self, Event, Format, Line};
use chrono::{DateTime, Datelike, Local, NaiveDate};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};

pub const PRICE_SOURCE: &str = "Anthropic API pricing (claude-api reference, cached 2026-11-03: per-model input/output/cache-read rates; cache writes 1.25x input for 5-minute TTL, 2x for 1-hour; fast mode 2x) and OpenAI API pricing (developers.openai.com/api/docs/pricing, 2026-12-22) for GPT models and Gemini API pricing (aistudio.google.com/docs/pricing, 2026-12-22) for Gemini models: estimates, as Codex and Gemini report no cost; first-party API list prices, not Bedrock/Vertex or subscription plans";
pub const PRICE_AS_OF: &str = "2026-10-06";
pub const KEEP_DAYS: i64 = 62;
pub(crate) const RECENT_TURNS: usize = 512;
pub const ARCHIVE_FILE: &str = "usage-archive.json";

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tokens {
    #[serde(default)]
    pub input: u64,
    #[serde(default)]
    pub output: u64,
    #[serde(default)]
    pub cache_read: u64,
    #[serde(default)]
    pub cache_write_5m: u64,
    #[serde(default)]
    pub cache_write_1h: u64,
}

impl Tokens {
    pub fn total(&self) -> u64 {
        self.input + self.output + self.cache_read + self.cache_write_5m + self.cache_write_1h
    }

    pub fn prompt(&self) -> u64 {
        self.input + self.cache_read + self.cache_write_5m + self.cache_write_1h
    }

    pub fn is_zero(&self) -> bool {
        self.total() == 0
    }

    fn add(&mut self, other: &Tokens) {
        self.input += other.input;
        self.output += other.output;
        self.cache_read += other.cache_read;
        self.cache_write_5m += other.cache_write_5m;
        self.cache_write_1h += other.cache_write_1h;
    }

    fn sub(&mut self, other: &Tokens) {
        self.input = self.input.saturating_sub(other.input);
        self.output = self.output.saturating_sub(other.output);
        self.cache_read = self.cache_read.saturating_sub(other.cache_read);
        self.cache_write_5m = self.cache_write_5m.saturating_sub(other.cache_write_5m);
        self.cache_write_1h = self.cache_write_1h.saturating_sub(other.cache_write_1h);
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rate {
    pub input: f64,
    pub output: f64,
    pub cache_read: f64,
}

#[derive(Debug, Clone, Copy)]
pub struct ModelPrice {
    pub id: &'static str,
    pub base: Rate,
    pub long_context: Option<(u64, Rate)>,
    pub fast: Option<f64>,
    pub estimate: bool,
}

const fn rate(input: f64, output: f64, cache_read: f64) -> Rate {
    Rate {
        input,
        output,
        cache_read,
    }
}

const fn model(id: &'static str, base: Rate) -> ModelPrice {
    ModelPrice {
        id,
        base,
        long_context: None,
        fast: None,
        estimate: false,
    }
}

const OPENAI_LONG_CONTEXT: u64 = 272_000;

const fn estimated(id: &'static str, base: Rate) -> ModelPrice {
    ModelPrice {
        estimate: true,
        ..model(id, base)
    }
}

const fn openai_long(id: &'static str, base: Rate) -> ModelPrice {
    ModelPrice {
        long_context: Some((
            OPENAI_LONG_CONTEXT,
            rate(base.input * 2.0, base.output * 1.5, base.cache_read * 2.0),
        )),
        ..estimated(id, base)
    }
}

pub const CACHE_WRITE_5M: f64 = 1.25;
pub const CACHE_WRITE_1H: f64 = 2.0;

pub const PRICES: &[ModelPrice] = &[
    ModelPrice {
        fast: Some(2.0),
        ..model("claude-fable-5-2", rate(8.0, 40.0, 0.20))
    },
    ModelPrice {
        fast: Some(2.0),
        ..model("claude-mythos-5-2", rate(8.0, 40.0, 0.20))
    },
    model("claude-fable-5-1", rate(10.0, 50.0, 0.25)),
    model("claude-mythos-5-1", rate(10.0, 50.0, 0.25)),
    model("claude-fable-5", rate(10.0, 50.0, 1.0)),
    model("claude-mythos-5", rate(10.0, 50.0, 1.0)),
    ModelPrice {
        fast: Some(2.0),
        ..model("claude-opus-5-5", rate(4.0, 20.0, 0.20))
    },
    ModelPrice {
        fast: Some(2.0),
        ..model("claude-opus-5", rate(5.0, 25.0, 0.50))
    },
    model("claude-opus-4-8", rate(5.0, 25.0, 0.50)),
    model("claude-opus-4-7", rate(5.0, 25.0, 0.50)),
    model("claude-opus-4-6", rate(5.0, 25.0, 0.50)),
    model("claude-opus-4-5", rate(5.0, 25.0, 0.50)),
    model("claude-opus-4-1", rate(15.0, 75.0, 1.50)),
    model("claude-opus-4-0", rate(15.0, 75.0, 1.50)),
    model("claude-opus-4", rate(15.0, 75.0, 1.50)),
    model("claude-sonnet-5-5", rate(2.0, 10.0, 0.20)),
    model("claude-sonnet-5", rate(2.0, 10.0, 0.20)),
    model("claude-sonnet-4-6", rate(3.0, 15.0, 0.30)),
    ModelPrice {
        long_context: Some((200_000, rate(6.0, 22.5, 0.60))),
        ..model("claude-sonnet-4-5", rate(3.0, 15.0, 0.30))
    },
    ModelPrice {
        long_context: Some((200_000, rate(6.0, 22.5, 0.60))),
        ..model("claude-sonnet-4-0", rate(3.0, 15.0, 0.30))
    },
    ModelPrice {
        long_context: Some((200_000, rate(6.0, 22.5, 0.60))),
        ..model("claude-sonnet-4", rate(3.0, 15.0, 0.30))
    },
    ModelPrice {
        long_context: Some((100_000, rate(0.50, 2.50, 0.05))),
        ..model("claude-haiku-5-5", rate(0.10, 0.50, 0.01))
    },
    model("claude-haiku-4-5", rate(1.0, 5.0, 0.10)),
    openai_long("gpt-6.3-astra", rate(8.0, 40.0, 0.40)),
    openai_long("gpt-6.2-astra", rate(8.0, 40.0, 0.40)),
    openai_long("gpt-6-astra", rate(10.0, 50.0, 1.0)),
    openai_long("gpt-6.2-sol", rate(2.0, 10.0, 0.10)),
    openai_long("gpt-6.1-sol", rate(2.0, 10.0, 0.10)),
    openai_long("gpt-6-sol", rate(2.0, 10.0, 0.20)),
    openai_long("gpt-6.1-terra", rate(1.0, 5.0, 0.05)),
    openai_long("gpt-6-luna", rate(0.10, 0.50, 0.01)),
    openai_long("gpt-5.6-sol", rate(5.0, 30.0, 0.50)),
    openai_long("gpt-5.6-terra", rate(2.0, 12.0, 0.20)),
    openai_long("gpt-5.6-luna", rate(0.20, 1.20, 0.02)),
    estimated("gpt-5", rate(1.25, 10.0, 0.125)),
    estimated("gpt-5-codex", rate(1.25, 10.0, 0.125)),
    estimated("gpt-5.1", rate(1.25, 10.0, 0.125)),
    estimated("gpt-5.1-codex", rate(1.25, 10.0, 0.125)),
    estimated("gpt-5-mini", rate(0.25, 2.0, 0.025)),
    estimated("gpt-5.1-codex-mini", rate(0.25, 2.0, 0.025)),
    estimated("gemini-4-carbon", rate(4.0, 20.0, 0.20)),
    estimated("gemini-4-neon", rate(3.0, 15.0, 0.15)),
    estimated("gemini-4-hydrogen", rate(1.5, 7.5, 0.075)),
    estimated("gemini-helium", rate(1.5, 7.5, 0.075)),
];

const GEMINI_EFFORTS: [&str; 4] = ["-low", "-medium", "-high", "-xhigh"];

pub fn price_of(model: &str) -> Option<&'static ModelPrice> {
    let model = GEMINI_EFFORTS
        .iter()
        .find_map(|effort| model.strip_suffix(effort))
        .filter(|base| base.starts_with("gemini-"))
        .unwrap_or(model);
    PRICES.iter().find(|p| {
        model == p.id
            || model.strip_prefix(p.id).is_some_and(|rest| {
                rest.len() == 9
                    && rest.starts_with('-')
                    && rest[1..].bytes().all(|b| b.is_ascii_digit())
            })
    })
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct BillingKey {
    pub model: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub fast: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub long_context: bool,
}

impl BillingKey {
    pub fn of(model: &str, fast: bool, tokens: &Tokens) -> Self {
        let long_context = price_of(model)
            .and_then(|p| p.long_context)
            .is_some_and(|(threshold, _)| tokens.prompt() > threshold);
        Self {
            model: model.to_owned(),
            fast,
            long_context,
        }
    }

    pub fn cost(&self, tokens: &Tokens) -> Option<f64> {
        let price = price_of(&self.model)?;
        let rate = if self.long_context {
            price.long_context?.1
        } else {
            price.base
        };
        let multiplier = if self.fast { price.fast? } else { 1.0 };
        let micro = tokens.input as f64 * rate.input
            + tokens.cache_write_5m as f64 * rate.input * CACHE_WRITE_5M
            + tokens.cache_write_1h as f64 * rate.input * CACHE_WRITE_1H
            + tokens.cache_read as f64 * rate.cache_read
            + tokens.output as f64 * rate.output;
        Some(micro * multiplier / 1_000_000.0)
    }

    pub fn label(&self) -> String {
        let mut label = self.model.clone();
        if self.fast {
            label.push_str(" (fast)");
        }
        if self.long_context {
            label.push_str(" (long context)");
        }
        label
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Ledger(Vec<(BillingKey, Tokens)>);

impl Ledger {
    pub fn add(&mut self, key: &BillingKey, tokens: &Tokens) {
        match self.0.iter_mut().find(|(k, _)| k == key) {
            Some((_, t)) => t.add(tokens),
            None => {
                self.0.push((key.clone(), *tokens));
                self.0.sort_by(|a, b| a.0.cmp(&b.0));
            }
        }
    }

    fn sub(&mut self, key: &BillingKey, tokens: &Tokens) {
        if let Some((_, t)) = self.0.iter_mut().find(|(k, _)| k == key) {
            t.sub(tokens);
        }
        self.0.retain(|(_, t)| !t.is_zero());
    }

    pub fn merge(&mut self, other: &Ledger) {
        for (key, tokens) in &other.0 {
            self.add(key, tokens);
        }
    }

    pub fn entries(&self) -> &[(BillingKey, Tokens)] {
        &self.0
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn cost(&self) -> Cost {
        let mut cost = Cost::default();
        for (key, tokens) in &self.0 {
            cost.tokens.add(tokens);
            match key.cost(tokens) {
                Some(usd) => {
                    cost.cost_usd += usd;
                    cost.cost_estimated |= price_of(&key.model).is_some_and(|p| p.estimate);
                }
                None => {
                    let label = key.label();
                    if !cost.unpriced_models.contains(&label) {
                        cost.unpriced_models.push(label);
                    }
                }
            }
        }
        cost.total_tokens = cost.tokens.total();
        cost.priced = cost.unpriced_models.is_empty();
        cost
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Cost {
    pub tokens: Tokens,
    pub total_tokens: u64,
    pub cost_usd: f64,
    pub priced: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cost_estimated: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unpriced_models: Vec<String>,
}

impl Default for Cost {
    fn default() -> Self {
        Self {
            tokens: Tokens::default(),
            total_tokens: 0,
            cost_usd: 0.0,
            priced: true,
            cost_estimated: false,
            unpriced_models: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Turn {
    pub id: Option<String>,
    pub model: String,
    pub fast: bool,
    pub timestamp: Option<String>,
    pub tokens: Tokens,
}

fn count(value: &serde_json::Value, key: &str) -> u64 {
    value
        .get(key)
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0)
}

pub fn claude_usage(line: &Line) -> Option<Turn> {
    line.events.iter().find_map(|event| match event {
        Event::Usage(turn) => Some(turn.clone()),
        _ => None,
    })
}

pub fn claude_turn(value: &serde_json::Value) -> Option<Turn> {
    claude_usage(&agentlog::parse(Format::Claude, value, 0))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Counted {
    id: String,
    day: NaiveDate,
    key: BillingKey,
    tokens: Tokens,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LastTurn {
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<String>,
    pub key: BillingKey,
    pub tokens: Tokens,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionUsage {
    #[serde(default)]
    pub workspace_id: Option<String>,
    #[serde(default)]
    pub turns: u64,
    #[serde(default)]
    pub total: Ledger,
    #[serde(default)]
    pub days: BTreeMap<NaiveDate, Ledger>,
    #[serde(default)]
    recent: VecDeque<Counted>,
    #[serde(default)]
    pub last: Option<LastTurn>,
}

pub fn local_day(timestamp: Option<&str>) -> NaiveDate {
    timestamp
        .and_then(|t| DateTime::parse_from_rfc3339(t).ok())
        .map(|t| t.with_timezone(&Local).date_naive())
        .unwrap_or_else(|| Local::now().date_naive())
}

pub fn week_start(day: NaiveDate) -> NaiveDate {
    day - chrono::Duration::days(i64::from(day.weekday().num_days_from_monday()))
}

impl SessionUsage {
    pub fn is_empty(&self) -> bool {
        self.turns == 0 && self.total.is_empty()
    }

    pub fn observe(&mut self, turn: &Turn) -> bool {
        let key = BillingKey::of(&turn.model, turn.fast, &turn.tokens);
        let day = local_day(turn.timestamp.as_deref());
        if let Some(id) = &turn.id
            && let Some(at) = self.recent.iter().position(|c| &c.id == id)
        {
            let old = self.recent[at].clone();
            if old.tokens == turn.tokens && old.key == key {
                return false;
            }
            self.total.sub(&old.key, &old.tokens);
            if let Some(ledger) = self.days.get_mut(&old.day) {
                ledger.sub(&old.key, &old.tokens);
                if ledger.is_empty() {
                    self.days.remove(&old.day);
                }
            }
            self.recent[at].key = key.clone();
            self.recent[at].tokens = turn.tokens;
            self.recent[at].day = day;
        } else {
            self.turns += 1;
            if let Some(id) = &turn.id {
                if self.recent.len() == RECENT_TURNS {
                    self.recent.pop_front();
                }
                self.recent.push_back(Counted {
                    id: id.clone(),
                    day,
                    key: key.clone(),
                    tokens: turn.tokens,
                });
            }
        }
        self.total.add(&key, &turn.tokens);
        self.days.entry(day).or_default().add(&key, &turn.tokens);
        let newest = *self.days.keys().next_back().unwrap_or(&day);
        let oldest_kept = newest - chrono::Duration::days(KEEP_DAYS);
        self.days.retain(|d, _| *d > oldest_kept);
        self.last = Some(LastTurn {
            model: turn.model.clone(),
            at: turn.timestamp.clone(),
            key,
            tokens: turn.tokens,
        });
        true
    }

    pub fn day_and_week(&self, today: NaiveDate) -> (Ledger, Ledger) {
        span(&self.days, today)
    }

    pub fn view(&self, today: NaiveDate) -> UsageView {
        let (day, week) = self.day_and_week(today);
        UsageView {
            turns: self.turns,
            total: self.total.cost(),
            today: day.cost(),
            week: week.cost(),
            models: self
                .total
                .entries()
                .iter()
                .map(|(key, tokens)| ModelUsage {
                    model: key.model.clone(),
                    label: key.label(),
                    tokens: *tokens,
                    cost_usd: key.cost(tokens),
                })
                .collect(),
            last_turn: self.last.as_ref().map(|last| LastTurnView {
                model: last.model.clone(),
                at: last.at.clone(),
                tokens: last.tokens,
                cost_usd: last.key.cost(&last.tokens),
            }),
        }
    }
}

fn span(days: &BTreeMap<NaiveDate, Ledger>, today: NaiveDate) -> (Ledger, Ledger) {
    let mut day = Ledger::default();
    let mut week = Ledger::default();
    for (date, ledger) in days.range(week_start(today)..=today) {
        week.merge(ledger);
        if *date == today {
            day.merge(ledger);
        }
    }
    (day, week)
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct UsageView {
    pub turns: u64,
    #[serde(flatten)]
    pub total: Cost,
    pub today: Cost,
    pub week: Cost,
    pub models: Vec<ModelUsage>,
    pub last_turn: Option<LastTurnView>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ModelUsage {
    pub model: String,
    pub label: String,
    pub tokens: Tokens,
    pub cost_usd: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct LastTurnView {
    pub model: String,
    pub at: Option<String>,
    pub tokens: Tokens,
    pub cost_usd: Option<f64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageArchive {
    #[serde(default)]
    pub total: BTreeMap<String, Ledger>,
    #[serde(default)]
    pub days: BTreeMap<NaiveDate, BTreeMap<String, Ledger>>,
}

impl UsageArchive {
    pub fn load(path: &Path) -> Self {
        std::fs::read(path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        let bytes = serde_json::to_vec(self).map_err(std::io::Error::other)?;
        crate::auth::write_private(path, &bytes)
    }

    pub fn fold(&mut self, usage: &SessionUsage, workspace_id: &str) {
        let workspace = usage.workspace_id.as_deref().unwrap_or(workspace_id);
        if usage.total.is_empty() {
            return;
        }
        self.total
            .entry(workspace.to_owned())
            .or_default()
            .merge(&usage.total);
        for (day, ledger) in &usage.days {
            self.days
                .entry(*day)
                .or_default()
                .entry(workspace.to_owned())
                .or_default()
                .merge(ledger);
        }
        if let Some(newest) = self.days.keys().next_back().copied() {
            let oldest_kept = newest - chrono::Duration::days(KEEP_DAYS);
            self.days.retain(|d, _| *d > oldest_kept);
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct UsageRollup {
    pub today: Cost,
    pub week: Cost,
    pub total: Cost,
}

#[derive(Debug, Clone, Default)]
pub struct RollupBuilder {
    today: Ledger,
    week: Ledger,
    total: Ledger,
}

impl RollupBuilder {
    pub fn add_session(&mut self, usage: &SessionUsage, today: NaiveDate) {
        let (day, week) = usage.day_and_week(today);
        self.today.merge(&day);
        self.week.merge(&week);
        self.total.merge(&usage.total);
    }

    pub fn add_archive(
        &mut self,
        archive: &UsageArchive,
        workspace: Option<&str>,
        today: NaiveDate,
    ) {
        let wanted = |id: &String| workspace.is_none_or(|w| w == id);
        for (id, ledger) in &archive.total {
            if wanted(id) {
                self.total.merge(ledger);
            }
        }
        for (date, by_workspace) in archive.days.range(week_start(today)..=today) {
            for (id, ledger) in by_workspace {
                if wanted(id) {
                    self.week.merge(ledger);
                    if *date == today {
                        self.today.merge(ledger);
                    }
                }
            }
        }
    }

    pub fn build(&self) -> UsageRollup {
        UsageRollup {
            today: self.today.cost(),
            week: self.week.cost(),
            total: self.total.cost(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct HubUsage {
    #[serde(flatten)]
    pub hub: UsageRollup,
    pub workspaces: Vec<WorkspaceUsage>,
    pub day: NaiveDate,
    pub week_start: NaiveDate,
    pub price_source: &'static str,
    pub prices_as_of: &'static str,
}

#[derive(Debug, Clone, Serialize)]
pub struct WorkspaceUsage {
    pub workspace_id: String,
    pub name: String,
    #[serde(flatten)]
    pub usage: UsageRollup,
}

pub fn archive_path(state_dir: &Path) -> PathBuf {
    state_dir.join(ARCHIVE_FILE)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-12
    }

    const REAL_TRANSCRIPT: &str = include_str!("../tests/fixtures/claude-usage.jsonl");

    #[test]
    fn captured_transcripts_give_the_golden_turns() {
        use std::fmt::Write as _;
        for &(name, codex) in crate::test_golden::TRANSCRIPTS {
            let text = std::fs::read_to_string(crate::test_golden::fixture(name)).unwrap();
            let mut cursor = CodexCursor::default();
            let mut out = String::new();
            for line in text.lines() {
                let value: serde_json::Value = serde_json::from_str(line).unwrap();
                let turn = if codex {
                    codex_line(&value).and_then(|l| cursor.feed(l))
                } else {
                    claude_turn(&value)
                };
                if let Some(turn) = turn {
                    writeln!(out, "{turn:?}").unwrap();
                }
            }
            writeln!(out, "{cursor:?}").unwrap();
            crate::test_golden::assert_golden(&format!("{name}.usage.txt"), &out);
        }
    }

    #[test]
    fn real_transcript_costs_what_claude_code_says() {
        let mut usage = SessionUsage::default();
        let mut claude_cost = None;
        for line in REAL_TRANSCRIPT.lines() {
            let value: serde_json::Value = serde_json::from_str(line).unwrap();
            if value["type"] == "cost-state" {
                claude_cost = value["totalCostUSD"].as_f64();
            }
            if let Some(turn) = claude_turn(&value) {
                usage.observe(&turn);
            }
        }
        assert_eq!(usage.turns, 1);
        let cost = usage.total.cost();
        assert_eq!(
            cost.tokens,
            Tokens {
                input: 2,
                output: 105,
                cache_read: 10579,
                cache_write_5m: 0,
                cache_write_1h: 21376,
            }
        );
        assert!(cost.priced);
        let expected = claude_cost.expect("fixture has Claude Code's own cost");
        assert!(
            (cost.cost_usd - expected).abs() < 1e-9,
            "{} vs {expected}",
            cost.cost_usd
        );
    }

    #[test]
    fn cost_math_covers_cache_ttls_tiers_and_fast_mode() {
        let tokens = Tokens {
            input: 1_000_000,
            output: 1_000_000,
            cache_read: 1_000_000,
            cache_write_5m: 1_000_000,
            cache_write_1h: 1_000_000,
        };
        let key = BillingKey::of("claude-opus-5-5", false, &Tokens::default());
        assert!(close(key.cost(&tokens).unwrap(), 37.2));
        let fast = BillingKey::of("claude-opus-5-5", true, &Tokens::default());
        assert!(close(fast.cost(&tokens).unwrap(), 74.4));
        assert_eq!(
            BillingKey::of("claude-opus-4-8", true, &Tokens::default()).cost(&tokens),
            None
        );
        let small = Tokens {
            input: 50_000,
            output: 1_000,
            ..Tokens::default()
        };
        let big = Tokens {
            input: 150_000,
            output: 1_000,
            ..Tokens::default()
        };
        let small_key = BillingKey::of("claude-haiku-5-5", false, &small);
        let big_key = BillingKey::of("claude-haiku-5-5", false, &big);
        assert!(!small_key.long_context && big_key.long_context);
        assert!(close(small_key.cost(&small).unwrap(), 0.005 + 0.0005));
        assert!(close(big_key.cost(&big).unwrap(), 0.075 + 0.0025));
        assert_eq!(big_key.label(), "claude-haiku-5-5 (long context)");
        assert!(price_of("claude-haiku-4-5-20251001").is_some());
        assert!(price_of("claude-haiku-4-5-2025").is_none());
        assert!(price_of("anthropic.claude-haiku-4-5").is_none());
        assert!(price_of("claude-sonnet-5-5").is_some());
        assert!(price_of("claude-fable-5-2").is_some());
        let gpt = Tokens {
            input: 1_000_000,
            cache_read: 1_000_000,
            output: 1_000_000,
            ..Tokens::default()
        };
        assert!(close(
            BillingKey::of("gpt-5-codex", false, &gpt)
                .cost(&gpt)
                .unwrap(),
            1.25 + 0.125 + 10.0
        ));
    }

    #[test]
    fn a_codex_turn_is_priced_as_an_estimate_and_an_unknown_model_shows_none() {
        let line = json!({"type": "event_msg", "payload": {"type": "token_count", "info": {
            "total_token_usage": {"input_tokens": 1000, "cached_input_tokens": 400,
                "cache_write_input_tokens": 100, "output_tokens": 50},
        }}});
        let priced = |model: &str| {
            let mut cursor = CodexCursor::default();
            let context = json!({"type": "turn_context", "payload": {"model": model}});
            assert!(cursor.feed(codex_line(&context).unwrap()).is_none());
            let turn = cursor.feed(codex_line(&line).unwrap()).unwrap();
            assert_eq!(turn.tokens.input, 500);
            assert_eq!(turn.tokens.cache_write_5m, 100);
            let mut usage = SessionUsage::default();
            usage.observe(&turn);
            usage.total.cost()
        };
        let luna = priced("gpt-6-luna");
        assert!(luna.priced && luna.cost_estimated);
        assert!(close(
            luna.cost_usd,
            (500.0 * 0.10 + 400.0 * 0.01 + 100.0 * 0.125 + 50.0 * 0.50) / 1e6
        ));
        let unknown = priced("gpt-99-comet");
        assert!(!unknown.priced && !unknown.cost_estimated);
        assert_eq!(unknown.unpriced_models, ["gpt-99-comet"]);
        assert!(!price_of("claude-opus-5-5").unwrap().estimate);
    }

    fn assistant(id: &str, model: &str, ts: &str, input: u64, output: u64) -> serde_json::Value {
        json!({
            "type": "assistant",
            "timestamp": ts,
            "message": {
                "id": id,
                "model": model,
                "usage": {"input_tokens": input, "output_tokens": output, "cache_creation_input_tokens": 100, "cache_read_input_tokens": 0},
            },
        })
    }

    #[test]
    fn repeats_replace_unknown_models_stay_unpriced_and_days_roll_up() {
        let mut usage = SessionUsage::default();
        let monday = NaiveDate::from_ymd_opt(2026, 11, 2).unwrap();
        assert_eq!(week_start(monday), monday);
        let ts = |d: u32, h: u32| {
            chrono::Local
                .with_ymd_and_hms(2026, 11, d, h, 0, 0)
                .unwrap()
                .to_rfc3339()
        };
        use chrono::TimeZone;
        let first = claude_turn(&assistant("m1", "claude-sonnet-5-5", &ts(2, 9), 10, 5)).unwrap();
        assert_eq!(first.tokens.cache_write_5m, 100);
        assert!(usage.observe(&first));
        assert!(
            !usage.observe(&first),
            "the same line again changes nothing"
        );
        let grown = claude_turn(&assistant("m1", "claude-sonnet-5-5", &ts(2, 9), 10, 50)).unwrap();
        assert!(usage.observe(&grown));
        assert_eq!(usage.turns, 1);
        assert_eq!(usage.total.cost().tokens.output, 50);
        let other = claude_turn(&assistant("m2", "claude-next-9", &ts(4, 9), 1000, 10)).unwrap();
        usage.observe(&other);
        let wednesday = NaiveDate::from_ymd_opt(2026, 11, 4).unwrap();
        let view = usage.view(wednesday);
        assert_eq!(view.turns, 2);
        assert!(!view.total.priced);
        assert_eq!(view.total.unpriced_models, ["claude-next-9"]);
        let sonnet = (10.0 * 2.0 + 100.0 * 2.0 * 1.25 + 50.0 * 10.0) / 1e6;
        assert!(close(view.total.cost_usd, sonnet), "priced part only");
        assert_eq!(view.today.tokens.input, 1000);
        assert_eq!(view.week.tokens.input, 1010);
        let model = view
            .models
            .iter()
            .find(|m| m.model == "claude-next-9")
            .unwrap();
        assert_eq!(model.cost_usd, None);
        assert_eq!(view.last_turn.unwrap().model, "claude-next-9");
        let next = NaiveDate::from_ymd_opt(2026, 11, 9).unwrap();
        assert!(usage.view(next).week.tokens.is_zero());
        assert!(claude_turn(&assistant("m3", "<synthetic>", &ts(4, 9), 1, 1)).is_none());
        assert!(claude_turn(&json!({"type": "user", "message": {"usage": {}}})).is_none());

        let mut archive = UsageArchive::default();
        archive.fold(&usage, "w1");
        let mut all = RollupBuilder::default();
        all.add_archive(&archive, None, wednesday);
        let mut none = RollupBuilder::default();
        none.add_archive(&archive, Some("w2"), wednesday);
        assert_eq!(all.build().week.tokens.input, 1010);
        assert!(none.build().total.tokens.is_zero());
        let dir = tempfile::tempdir().unwrap();
        let path = archive_path(dir.path());
        archive.save(&path).unwrap();
        assert_eq!(UsageArchive::load(&path), archive);
        let saved = serde_json::to_string(&usage).unwrap();
        assert_eq!(serde_json::from_str::<SessionUsage>(&saved).unwrap(), usage);
    }

    #[test]
    fn codex_counts_the_growth_of_its_totals() {
        let lines = [
            json!({"type": "session_meta", "payload": {"id": "t"}}),
            json!({"type": "event_msg", "timestamp": "2026-11-02T10:00:00Z", "payload": {"type": "token_count", "info": null}}),
            json!({"type": "turn_context", "payload": {"model": "gpt-5-codex"}}),
            json!({"type": "event_msg", "timestamp": "2026-11-02T10:00:01Z", "payload": {"type": "token_count", "info": {
                "total_token_usage": {"input_tokens": 1000, "cached_input_tokens": 400, "output_tokens": 50, "reasoning_output_tokens": 20, "total_tokens": 1050},
                "last_token_usage": {"input_tokens": 1000, "cached_input_tokens": 400, "output_tokens": 50},
            }}}),
            json!({"type": "event_msg", "payload": {"type": "token_count", "info": {
                "total_token_usage": {"input_tokens": 1000, "cached_input_tokens": 400, "output_tokens": 50},
            }}}),
            json!({"type": "event_msg", "payload": {"type": "token_count", "info": {
                "total_token_usage": {"input_tokens": 3000, "cached_input_tokens": 1400, "output_tokens": 80},
            }}}),
        ];
        let mut cursor = CodexCursor::default();
        let turns: Vec<Turn> = lines
            .iter()
            .filter_map(codex_line)
            .filter_map(|line| cursor.feed(line))
            .collect();
        assert_eq!(turns.len(), 2);
        assert_eq!(
            turns[0].tokens,
            Tokens {
                input: 600,
                cache_read: 400,
                output: 50,
                ..Tokens::default()
            }
        );
        assert_eq!(turns[0].model, "gpt-5-codex");
        assert_eq!(turns[1].tokens.input, 1000);
        assert_eq!(turns[1].tokens.cache_read, 1000);
        assert_eq!(turns[1].tokens.output, 30);
        let mut fresh = CodexCursor::default();
        let only_last = json!({"type": "event_msg", "payload": {"type": "token_count", "info": {
            "last_token_usage": {"input_tokens": 10, "output_tokens": 1},
        }}});
        let turn = fresh.feed(codex_line(&only_last).unwrap()).unwrap();
        assert_eq!(turn.model, CODEX_UNKNOWN_MODEL);
        assert!(price_of(&turn.model).is_none());
    }

    #[test]
    fn gemini_models_are_priced_whatever_their_effort_and_unknown_ones_not_at_all() {
        let price = price_of("gemini-4-hydrogen-low").unwrap();
        assert_eq!(
            price_of("gemini-4-hydrogen-xhigh").map(|p| p.id),
            Some(price.id)
        );
        assert!(price_of("gemini-4-neon-high").is_some());
        for unknown in [
            "gemini-pro-orchestrator",
            "gemini-pro-orchestrator-neon",
            "gemini-9-xenon-low",
            "claude-opus-5-5-low",
        ] {
            assert!(price_of(unknown).is_none(), "{unknown}");
        }
    }
}

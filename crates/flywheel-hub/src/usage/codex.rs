use super::*;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodexTotals {
    pub input: u64,
    pub cached: u64,
    #[serde(default)]
    pub cache_write: u64,
    pub output: u64,
}

impl CodexTotals {
    pub(crate) fn from_json(value: &serde_json::Value) -> Option<Self> {
        value.as_object()?;
        Some(Self {
            input: count(value, "input_tokens"),
            cached: count(value, "cached_input_tokens"),
            cache_write: count(value, "cache_write_input_tokens"),
            output: count(value, "output_tokens"),
        })
    }

    pub(super) fn tokens(&self) -> Tokens {
        Tokens {
            input: self
                .input
                .saturating_sub(self.cached)
                .saturating_sub(self.cache_write),
            cache_read: self.cached.min(self.input),
            cache_write_5m: self.cache_write.min(self.input.saturating_sub(self.cached)),
            output: self.output,
            ..Tokens::default()
        }
    }

    fn since(&self, before: &Self) -> Option<Self> {
        Some(Self {
            input: self.input.checked_sub(before.input)?,
            cached: self.cached.checked_sub(before.cached)?,
            cache_write: self.cache_write.saturating_sub(before.cache_write),
            output: self.output.checked_sub(before.output)?,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CodexLine {
    Model(String),
    Count {
        total: Option<CodexTotals>,
        last: Option<CodexTotals>,
        timestamp: Option<String>,
    },
}

pub fn codex_usage(line: &Line) -> Option<CodexLine> {
    line.events.iter().find_map(|event| match event {
        Event::Model(model) => Some(CodexLine::Model(model.clone())),
        Event::TokenCount { total, last } => Some(CodexLine::Count {
            total: *total,
            last: *last,
            timestamp: line.timestamp.clone(),
        }),
        _ => None,
    })
}

pub fn codex_line(value: &serde_json::Value) -> Option<CodexLine> {
    codex_usage(&agentlog::parse(Format::Codex, value, 0))
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodexCursor {
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub total: Option<CodexTotals>,
}

pub const CODEX_UNKNOWN_MODEL: &str = "codex (model not recorded)";

impl CodexCursor {
    pub fn feed(&mut self, line: CodexLine) -> Option<Turn> {
        match line {
            CodexLine::Model(model) => {
                self.model = Some(model);
                None
            }
            CodexLine::Count {
                total,
                last,
                timestamp,
            } => {
                let delta = match (total, self.total) {
                    (Some(total), Some(before)) => total.since(&before).unwrap_or(total),
                    (Some(total), None) => total,
                    (None, _) => last?,
                };
                if total.is_some() {
                    self.total = total;
                }
                let tokens = delta.tokens();
                (!tokens.is_zero()).then(|| Turn {
                    id: None,
                    model: self
                        .model
                        .clone()
                        .unwrap_or_else(|| CODEX_UNKNOWN_MODEL.to_owned()),
                    fast: false,
                    timestamp,
                    tokens,
                })
            }
        }
    }
}

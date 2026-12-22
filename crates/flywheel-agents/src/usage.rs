use crate::fold::number_as_i64;
use crate::models::Usage;
use serde_json::Value;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TokenCounts {
    pub input: i64,
    pub cached: i64,
    pub cache_write: i64,
    pub output: i64,
}

impl TokenCounts {
    pub fn read(raw: &Value, keys: [&str; 4]) -> Self {
        let int = |key: &str| raw.get(key).and_then(number_as_i64).unwrap_or(0);
        let [input, cached, cache_write, output] = keys;
        Self {
            input: int(input),
            cached: int(cached),
            cache_write: int(cache_write),
            output: int(output),
        }
    }

    pub fn from_app_server(raw: &Value) -> Self {
        Self::read(
            raw,
            [
                "inputTokens",
                "cachedInputTokens",
                "cacheWriteInputTokens",
                "outputTokens",
            ],
        )
    }

    pub fn minus(self, other: Self) -> Self {
        Self {
            input: self.input.saturating_sub(other.input),
            cached: self.cached.saturating_sub(other.cached),
            cache_write: self.cache_write.saturating_sub(other.cache_write),
            output: self.output.saturating_sub(other.output),
        }
    }

    pub fn plus(self, other: Self) -> Self {
        Self {
            input: self.input.saturating_add(other.input),
            cached: self.cached.saturating_add(other.cached),
            cache_write: self.cache_write.saturating_add(other.cache_write),
            output: self.output.saturating_add(other.output),
        }
    }

    pub fn usage(self) -> Usage {
        let uncached = self
            .input
            .saturating_sub(self.cached)
            .saturating_sub(self.cache_write)
            .max(0);
        Usage::from([
            ("input_tokens".to_string(), uncached),
            ("output_tokens".to_string(), self.output),
            ("cache_read_input_tokens".to_string(), self.cached),
            ("cache_creation_input_tokens".to_string(), self.cache_write),
        ])
    }
}

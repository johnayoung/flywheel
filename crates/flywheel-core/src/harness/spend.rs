use super::iterate::OCCUPANCY_USAGE_KEYS;
use crate::grader_transcript::{MessageKind, USAGE_TOKEN_KEYS, message_kind, message_usage};
use crate::lifecycle::{Attempt, ContextUse};
use serde_json::Value;
use std::collections::HashSet;

type Counts = [u64; USAGE_TOKEN_KEYS.len()];

#[derive(Debug, Default)]
pub(super) struct Spend {
    closed: Counts,
    open: Counts,
    counted: HashSet<Counts>,
    turns: u64,
    banked_usd: f64,
    usd: f64,
    estimated: bool,
    reading: Option<ContextUse>,
    last_call: Option<ContextUse>,
}

fn counts(usage: &Value) -> Counts {
    USAGE_TOKEN_KEYS.map(|key| usage.get(key).and_then(Value::as_u64).unwrap_or(0))
}

fn add(into: &mut Counts, more: &Counts) {
    for (sum, n) in into.iter_mut().zip(more) {
        *sum += n;
    }
}

fn is_zero(counts: &Counts) -> bool {
    counts.iter().all(|n| *n == 0)
}

fn reported<'a>(msg: &'a Value, key: &str) -> Option<&'a Value> {
    msg.get(key)
        .or_else(|| msg.get("payload").and_then(|payload| payload.get(key)))
        .filter(|value| !value.is_null())
}

impl Spend {
    pub fn begin_invocation(&mut self) {
        let open = std::mem::take(&mut self.open);
        add(&mut self.closed, &open);
        self.counted.clear();
        self.banked_usd += std::mem::take(&mut self.usd);
    }

    pub fn observe(&mut self, msg: &Value) -> bool {
        let usage = message_usage(msg).map(|usage| (usage, counts(usage)));
        match message_kind(msg) {
            MessageKind::Assistant | MessageKind::Usage => {
                let Some((usage, call)) = usage.filter(|(_, call)| !is_zero(call)) else {
                    return false;
                };
                if !self.counted.insert(call) {
                    return false;
                }
                add(&mut self.open, &call);
                self.last_call = Some(ContextUse {
                    tokens: OCCUPANCY_USAGE_KEYS
                        .iter()
                        .filter_map(|key| usage.get(key).and_then(Value::as_u64))
                        .sum(),
                    window: None,
                });
            }
            MessageKind::Result => {
                let open = std::mem::take(&mut self.open);
                let total = usage.map(|(_, total)| total).filter(|t| !is_zero(t));
                add(&mut self.closed, &total.unwrap_or(open));
                self.counted.clear();
                self.turns += reported(msg, "num_turns")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
            }
            MessageKind::Other => return false,
        }
        if let Some(usd) = reported(msg, "total_cost_usd").and_then(Value::as_f64) {
            if usd < self.usd {
                self.banked_usd += self.usd;
            }
            self.usd = usd;
            self.estimated |=
                reported(msg, "cost_estimated").and_then(Value::as_bool) == Some(true);
        }
        true
    }

    pub fn read_context(&mut self, reading: &Value) -> bool {
        let count = |key: &str| reading.get(key).and_then(Value::as_u64).filter(|n| *n > 0);
        let Some(tokens) = count("totalTokens") else {
            return false;
        };
        let reading = Some(ContextUse {
            tokens,
            window: count("maxTokens"),
        });
        let changed = self.reading != reading;
        self.reading = reading;
        changed
    }

    pub fn record_context(&self, attempt: &mut Attempt) {
        if let Some(context) = self.reading.or(self.last_call) {
            attempt.set_context_use(context);
        }
    }

    pub fn record(&self, attempt: &mut Attempt) {
        let mut spent = self.closed;
        add(&mut spent, &self.open);
        for (key, n) in USAGE_TOKEN_KEYS.iter().zip(spent) {
            match *key {
                "input_tokens" => attempt.input_tokens += n,
                "output_tokens" => attempt.output_tokens += n,
                "cache_creation_input_tokens" => attempt.cache_creation_input_tokens += n,
                "cache_read_input_tokens" => attempt.cache_read_input_tokens += n,
                _ => {}
            }
        }
        attempt.turns += self.turns;
        let usd = self.banked_usd + self.usd;
        if usd > 0.0 {
            attempt.add_cost(usd, self.estimated);
        }
        self.record_context(attempt);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn call(input: u64, output: u64) -> Value {
        json!({"type": "context.usage", "payload": {"usage": {
            "input_tokens": input, "output_tokens": output,
            "cache_read_input_tokens": 100, "cache_creation_input_tokens": 0,
        }}})
    }

    fn recorded(spend: &Spend) -> Attempt {
        let mut attempt = Attempt::new(1, chrono::Utc::now(), "run-1");
        spend.record(&mut attempt);
        attempt
    }

    #[test]
    fn a_reply_repeated_for_each_of_its_blocks_counts_once() {
        let mut spend = Spend::default();
        assert!(spend.observe(&call(2, 3)));
        assert!(!spend.observe(&call(2, 3)));
        assert!(spend.observe(&call(5, 7)));
        let attempt = recorded(&spend);
        assert_eq!((attempt.input_tokens, attempt.output_tokens), (7, 10));
        assert_eq!(attempt.cache_read_input_tokens, 200);
        assert_eq!(attempt.total_cost_usd, 0.0);
        assert!(!attempt.cost_estimated());
        let context = attempt.context_use().unwrap();
        assert_eq!((context.tokens, context.window), (105, None));
    }

    #[test]
    fn a_turns_own_total_replaces_the_calls_it_covers() {
        let mut spend = Spend::default();
        spend.observe(&call(2, 3));
        spend.observe(&json!({"type": "session.finished", "payload": {
            "usage": {"input_tokens": 10, "output_tokens": 20},
            "num_turns": 4, "total_cost_usd": 0.5,
        }}));
        spend.observe(&call(1, 1));
        let attempt = recorded(&spend);
        assert_eq!((attempt.input_tokens, attempt.output_tokens), (11, 21));
        assert_eq!((attempt.turns, attempt.total_cost_usd), (4, 0.5));
    }

    #[test]
    fn a_turn_that_ends_without_a_total_keeps_the_calls_seen() {
        let mut spend = Spend::default();
        spend.observe(&call(2, 3));
        spend.observe(&json!({"type": "session.finished", "payload": {"usage": {}}}));
        let attempt = recorded(&spend);
        assert_eq!((attempt.input_tokens, attempt.output_tokens), (2, 3));
    }

    #[test]
    fn running_estimates_replace_each_other_and_add_up_across_invocations() {
        let priced = |input: u64, usd: f64| {
            let mut msg = call(input, 1);
            msg["payload"]["total_cost_usd"] = json!(usd);
            msg["payload"]["cost_estimated"] = json!(true);
            msg
        };
        let mut spend = Spend::default();
        spend.observe(&priced(1, 0.25));
        spend.observe(&priced(2, 0.5));
        spend.begin_invocation();
        spend.observe(&priced(3, 0.125));
        let attempt = recorded(&spend);
        assert_eq!(attempt.total_cost_usd, 0.625);
        assert!(attempt.cost_estimated());
        assert_eq!(attempt.input_tokens, 6);
    }

    #[test]
    fn the_agents_own_context_reading_wins() {
        let mut spend = Spend::default();
        spend.observe(&call(2, 3));
        assert!(spend.read_context(&json!({"totalTokens": 34_000, "maxTokens": 200_000})));
        assert!(!spend.read_context(&json!({"totalTokens": 34_000, "maxTokens": 200_000})));
        assert!(!spend.read_context(&json!({"totalTokens": null, "maxTokens": null})));
        let context = recorded(&spend).context_use().unwrap();
        assert_eq!((context.tokens, context.window), (34_000, Some(200_000)));
        assert_eq!(context.to_string(), "34000/200000 (17%)");
    }
}

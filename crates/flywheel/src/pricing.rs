use std::sync::Arc;

use flywheel_agents::usage::TokenCounts;
use flywheel_hub::usage::{BillingKey, Tokens, price_of};

pub fn install() {
    flywheel_agents::install_prices(Arc::new(estimate_usd));
}

pub fn has_price(model: &str) -> bool {
    price_of(model).is_some()
}

pub fn estimate_usd(model: &str, counts: TokenCounts) -> Option<f64> {
    let count = |n: i64| u64::try_from(n).unwrap_or(0);
    let tokens = Tokens {
        input: count(counts.input - counts.cached - counts.cache_write),
        output: count(counts.output),
        cache_read: count(counts.cached),
        cache_write_5m: count(counts.cache_write),
        cache_write_1h: 0,
    };
    BillingKey::of(model, false, &tokens).cost(&tokens)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unattended_runs_are_priced_from_the_hubs_table() {
        let counts = |input| TokenCounts {
            input,
            cached: 100_000,
            cache_write: 0,
            output: 10_000,
        };
        for model in ["gpt-6.2-sol", "gemini-4-hydrogen-high"] {
            let rate = price_of(model).unwrap().base;
            let expected = (rate.input + rate.cache_read + rate.output / 10.0) / 10.0;
            let usd = estimate_usd(model, counts(200_000)).unwrap();
            assert!((usd - expected).abs() < 1e-9, "{model}: {usd}");
        }
        let long = estimate_usd("gpt-6.2-sol", counts(300_000)).unwrap();
        let short = estimate_usd("gpt-6.2-sol", counts(200_000)).unwrap();
        assert!(long > 2.0 * short, "a long prompt bills at the long rate");
        assert_eq!(estimate_usd("no-such-model", counts(200_000)), None);
        assert!(!has_price("no-such-model"));
    }
}

use crate::usage::TokenCounts;
use std::sync::{Arc, OnceLock};

pub type PriceFn = Arc<dyn Fn(&str, TokenCounts) -> Option<f64> + Send + Sync>;

static INSTALLED: OnceLock<PriceFn> = OnceLock::new();

pub fn install_prices(prices: PriceFn) {
    INSTALLED.set(prices).ok();
}

pub fn installed_prices() -> Option<PriceFn> {
    INSTALLED.get().cloned()
}

#[derive(Clone, Default)]
pub struct CostMeter {
    prices: Option<PriceFn>,
    usd: f64,
    metered: bool,
    unpriced: bool,
}

impl std::fmt::Debug for CostMeter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CostMeter")
            .field("estimate", &self.estimate())
            .finish_non_exhaustive()
    }
}

impl CostMeter {
    pub fn new(prices: Option<PriceFn>) -> Self {
        Self {
            prices,
            ..Self::default()
        }
    }

    pub fn observe(&mut self, model: Option<&str>, tokens: TokenCounts) {
        if tokens == TokenCounts::default() {
            return;
        }
        self.metered = true;
        let price = self.prices.as_ref().zip(model);
        match price.and_then(|(prices, model)| prices(model, tokens)) {
            Some(usd) => self.usd += usd,
            None => self.unpriced = true,
        }
    }

    pub fn estimate(&self) -> Option<f64> {
        (self.metered && !self.unpriced).then_some(self.usd)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_model_without_a_price_leaves_the_whole_run_without_a_cost() {
        let prices: PriceFn =
            Arc::new(|model, tokens| (model == "known").then_some(tokens.input as f64));
        let tokens = TokenCounts {
            input: 2,
            ..TokenCounts::default()
        };
        let mut meter = CostMeter::new(Some(prices));
        meter.observe(None, TokenCounts::default());
        assert_eq!(meter.estimate(), None);
        meter.observe(Some("known"), tokens);
        meter.observe(Some("known"), tokens);
        assert_eq!(meter.estimate(), Some(4.0));
        let mut unnamed = meter.clone();
        unnamed.observe(None, tokens);
        assert_eq!(unnamed.estimate(), None);
        meter.observe(Some("other"), tokens);
        assert_eq!(meter.estimate(), None);
        let mut unset = CostMeter::default();
        unset.observe(Some("known"), tokens);
        assert_eq!(unset.estimate(), None);
    }
}

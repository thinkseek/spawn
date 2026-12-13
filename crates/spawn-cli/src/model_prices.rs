//! Prices are `SPAWN_MODEL_PRICES`: a JSON object from model name to
//! `{"input", "output", "cache_write", "cache_read"}`, each US dollars per
//! million tokens, a number not below zero. Unset, [`BUILT_IN`] prices the
//! models the fleet runs; set, it overrides the named entries. A model with no
//! price counts its tokens and no cost (`usd` null: unpriced, never $0). A
//! value that is not such an object stops `spawn loop` and `spawn serve` at
//! start.

use serde_json::{Map, Value, json};
use spawn_postgres::ModelPrice;

use crate::config::env_value;

/// The setting's name.
const SETTING: &str = "SPAWN_MODEL_PRICES";

/// The four rates of a model, in the order a price names them.
const RATES: [&str; 4] = ["input", "output", "cache_write", "cache_read"];

/// The built-in prices, US dollars per million tokens (input, output, cache
/// write, cache read): Anthropic's first-party list prices as of 2026-11
/// plus the fleet's active non-Anthropic models (docs/fleet-architecture.md
/// §3.5 names them). A model not here needs an override or a registered
/// price; a suffixed fleet name (an effort tier or a 6-8 digit date
/// stamp) falls back to its base key, as `spawn_cost_price_lookup` does.
/// `model_api/seed-serving-dev-test` is the internal Seed quota at $0, so it
/// is priced `$0.00` rather than left unpriced.
const BUILT_IN: [(&str, [f64; 4]); 20] = [
    ("claude-fable-5-2", [8.0, 40.0, 10.0, 0.2]),
    ("claude-opus-5-5", [4.0, 20.0, 5.0, 0.2]),
    ("claude-sonnet-5-5", [2.0, 10.0, 2.5, 0.1]),
    ("claude-opus-4-8", [5.0, 25.0, 6.25, 0.5]),
    ("claude-opus-4-7", [5.0, 25.0, 6.25, 0.5]),
    ("claude-opus-4-6", [5.0, 25.0, 6.25, 0.5]),
    ("claude-sonnet-4-6", [3.0, 15.0, 3.75, 0.3]),
    ("claude-sonnet-4-5", [3.0, 15.0, 3.75, 0.3]),
    ("claude-haiku-4-5", [1.0, 5.0, 1.25, 0.1]),
    ("claude-opus-5", [4.0, 20.0, 5.0, 0.2]),
    ("deepseek-v4-1-flash", [0.27, 1.10, 0.27, 0.07]),
    ("gemini-4-neon", [1.25, 10.0, 1.25, 0.3125]),
    ("gemini-pro-orchestrator-neon", [1.25, 10.0, 1.25, 0.3125]),
    ("gemini-4-hydrogen", [0.30, 2.50, 0.30, 0.075]),
    ("grok-4.7-build", [3.0, 15.0, 3.0, 0.75]),
    ("gpt-6.3-astra", [2.5, 15.0, 2.5, 0.625]),
    ("gpt-6.2-astra", [2.5, 15.0, 2.5, 0.625]),
    ("gpt-6.2-sol", [1.25, 10.0, 1.25, 0.3125]),
    ("ark/kimi-k3.1-pro", [0.60, 2.50, 0.60, 0.15]),
    ("model_api/seed-serving-dev-test", [0.0, 0.0, 0.0, 0.0]),
];

/// The prices the cost step records messages at: the JSON object the store
/// takes (`{<model>: {input, output, cache_write, cache_read}}`).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Prices(Value);

impl Prices {
    /// Environment entries override only the built-in keys they name.
    pub(crate) fn from_env() -> Result<Self, String> {
        let mut prices = Self::built_in();
        if let Some(text) = env_value(SETTING)
            && let (Value::Object(models), Value::Object(entries)) =
                (&mut prices.0, Self::parse(&text)?.0)
        {
            models.extend(entries);
        }
        Ok(prices)
    }

    /// The built-in table ([`BUILT_IN`]).
    pub(crate) fn built_in() -> Self {
        let mut models = Map::new();
        for (model, rates) in BUILT_IN {
            let price: Map<String, Value> = RATES
                .iter()
                .zip(rates)
                .map(|(name, rate)| ((*name).to_string(), json!(rate)))
                .collect();
            models.insert(model.to_string(), Value::Object(price));
        }
        Self(Value::Object(models))
    }

    /// The setting's text, checked: a JSON object from model name to the
    /// four rates, each a number not below zero, and nothing else.
    pub(crate) fn parse(text: &str) -> Result<Self, String> {
        let bad = |why: String| format!("{SETTING}: {why}");
        let value: Value =
            serde_json::from_str(text).map_err(|error| bad(format!("not JSON ({error})")))?;
        let Value::Object(models) = &value else {
            return Err(bad(
                "not a JSON object from model name to its rates".to_string()
            ));
        };
        for (model, price) in models {
            if model.is_empty() {
                return Err(bad("a model has no name".to_string()));
            }
            let Value::Object(rates) = price else {
                return Err(bad(format!(
                    "{model}'s price is not an object of {}",
                    RATES.join(", ")
                )));
            };
            if let Some(unknown) = rates.keys().find(|key| !RATES.contains(&key.as_str())) {
                return Err(bad(format!(
                    "{model} has a rate {unknown}; the rates are {}",
                    RATES.join(", ")
                )));
            }
            for name in RATES {
                let rate = rates
                    .get(name)
                    .ok_or_else(|| bad(format!("{model} has no {name} rate")))?;
                match rate.as_f64() {
                    Some(number) if number.is_finite() && number >= 0.0 => {}
                    Some(_) => {
                        return Err(bad(format!("{model}'s {name} rate {rate} is below zero")));
                    }
                    None => {
                        return Err(bad(format!("{model}'s {name} rate {rate} is not a number")));
                    }
                }
            }
        }
        Ok(Self(value))
    }

    /// The object the store prices by.
    pub(crate) fn as_value(&self) -> &Value {
        &self.0
    }

    /// One message's cost at these prices, or `None` for a model they do
    /// not price. Single source of truth for `spawn_cost_usd` plus
    /// `spawn_cost_price_lookup`: the key order is exact, effort stripped,
    /// 6-8 digit date stripped, then both.
    pub(crate) fn usd(&self, model: &str, counts: [u64; 4]) -> Option<f64> {
        fn date_base(name: &str) -> Option<&str> {
            let dash = name.rfind('-')?;
            let stamp = &name[dash + 1..];
            ((6..=8).contains(&stamp.len()) && stamp.bytes().all(|byte| byte.is_ascii_digit()))
                .then_some(&name[..dash])
        }
        fn strip_effort(name: &str) -> &str {
            ["-low", "-medium", "-high", "-xhigh", "-max"]
                .into_iter()
                .find_map(|suffix| name.strip_suffix(suffix))
                .unwrap_or(name)
        }
        let no_effort = strip_effort(model);
        let no_date = date_base(model).unwrap_or(model);
        let base = date_base(no_effort).unwrap_or(no_effort);
        let reverse = strip_effort(no_date);
        let rates = [model, no_effort, no_date, base, reverse]
            .into_iter()
            .find_map(|key| self.0.get(key))?;
        Some(
            RATES
                .iter()
                .zip(counts)
                .map(|(name, count)| {
                    #[expect(clippy::cast_precision_loss, reason = "a test's token counts")]
                    let count = count as f64;
                    count * rates[*name].as_f64().unwrap_or_default()
                })
                .sum::<f64>()
                / 1_000_000.0,
        )
    }
}

const PRICE_FLAGS: &str = "use one of --price <input,output,cache_write,cache_read> (nonnegative, at least one positive), --price-like <model> or --price-free";

pub(crate) fn declaration(flags: &crate::Flags) -> Result<ModelPrice, String> {
    let rates = match (
        flags.get("price"),
        flags.get("price-like"),
        flags.switch("price-free"),
    ) {
        (None, None, false) => return Ok(ModelPrice::Lookup {}),
        (None, Some(name), false) if spawn_core::command::is_model_label(&name) => {
            return Ok(ModelPrice::Like(name));
        }
        (None, None, true) => [0.0; 4],
        (Some(raw), None, false) => {
            let mut values = raw.split(',');
            let mut rates = [0.0; 4];
            for rate in &mut rates {
                *rate = values
                    .next()
                    .and_then(|s| s.parse::<f64>().ok())
                    .filter(|v| v.is_finite() && *v >= 0.0)
                    .ok_or(PRICE_FLAGS)?;
            }
            if values.next().is_some() || rates.iter().all(|&v| v == 0.0) {
                return Err(PRICE_FLAGS.into());
            }
            rates
        }
        _ => return Err(PRICE_FLAGS.into()),
    };
    Ok(ModelPrice::Rates(rates))
}

#[cfg(test)]
mod tests {
    use super::{Prices, SETTING};

    const TWO: &str = r#"{"bb-model-x":{"input":3,"output":15,"cache_write":3.75,"cache_read":0.3},
                          "bb-model-y":{"input":1,"output":5,"cache_write":1.25,"cache_read":0.1}}"#;

    #[test]
    fn a_message_costs_each_count_at_its_rate_and_an_unpriced_model_nothing() {
        let prices = Prices::parse(TWO).expect("valid prices");
        let x = prices
            .usd("bb-model-x", [1000, 2000, 10_000, 50_000])
            .expect("priced");
        assert!((x - 0.0855).abs() < 1e-12, "{x}");
        let y = prices
            .usd("bb-model-y", [200_000, 40_000, 0, 0])
            .expect("priced");
        assert!((y - 0.4).abs() < 1e-12, "{y}");
        assert_eq!(prices.usd("bb-model-z", [5000, 500, 0, 0]), None);
    }

    #[test]
    fn the_setting_is_an_object_of_four_rates_not_below_zero() {
        for bad in [
            "not json",
            "[]",
            r#"{"m": 3}"#,
            r#"{"m": {"input": 1, "output": 1, "cache_write": 1}}"#,
            r#"{"m": {"input": -1, "output": 1, "cache_write": 1, "cache_read": 1}}"#,
            r#"{"m": {"input": "1", "output": 1, "cache_write": 1, "cache_read": 1}}"#,
            r#"{"m": {"input": 1, "output": 1, "cache_write": 1, "cache_read": 1, "cache": 1}}"#,
            r#"{"": {"input": 1, "output": 1, "cache_write": 1, "cache_read": 1}}"#,
        ] {
            let error = Prices::parse(bad).expect_err(bad);
            assert!(error.contains(SETTING), "{bad}: {error}");
        }
        // Zero is a price (a free model), and an empty object prices nothing.
        Prices::parse(r#"{"m": {"input": 0, "output": 0, "cache_write": 0, "cache_read": 0}}"#)
            .expect("zero rates");
        Prices::parse("{}").expect("no prices");
    }

    #[test]
    fn the_built_in_table_passes_its_own_check() {
        let built_in = Prices::built_in();
        let text = built_in.as_value().to_string();
        assert_eq!(Prices::parse(&text).expect("valid"), built_in);
        assert!(
            built_in
                .usd("claude-opus-5-5", [1_000_000, 0, 0, 0])
                .is_some()
        );
    }

    #[test]
    fn suffix_normalization_falls_back_to_the_base_price_and_exact_wins() {
        let built_in = Prices::built_in();
        // An effort tier and a 6-8 digit date stamp both resolve to the base.
        assert!(
            (built_in
                .usd("gemini-4-neon-high", [1_000_000, 0, 0, 0])
                .unwrap()
                - 1.25)
                .abs()
                < 1e-12
        );
        assert!(
            (built_in
                .usd("deepseek-v4-1-flash-261017", [1_000_000, 0, 0, 0])
                .unwrap()
                - 0.27)
                .abs()
                < 1e-12
        );
        // The internal Seed quota is an explicit $0: priced as 0.0, not unpriced.
        assert_eq!(
            built_in.usd(
                "model_api/seed-serving-dev-test-20261128",
                [1_000_000, 5, 0, 0]
            ),
            Some(0.0)
        );
        // An unknown model stays None even when a suffix would be stripped.
        assert_eq!(built_in.usd("fleet-model-unknown", [1, 0, 0, 0]), None);
        assert_eq!(
            built_in.usd("fleet-model-unknown-261017", [1, 0, 0, 0]),
            None
        );

        // An exact suffixed key overrides the stripped base key.
        let override_prices = Prices::parse(
            r#"{
                "gemini-4-neon": {"input": 1.25, "output": 10, "cache_write": 1.25, "cache_read": 0.3125},
                "gemini-4-neon-high": {"input": 9, "output": 90, "cache_write": 9, "cache_read": 0.9}
            }"#,
        )
        .expect("valid");
        assert!(
            (override_prices
                .usd("gemini-4-neon-high", [1_000_000, 0, 0, 0])
                .unwrap()
                - 9.0)
                .abs()
                < 1e-12
        );
        assert!(
            (override_prices
                .usd("gemini-4-neon", [1_000_000, 0, 0, 0])
                .unwrap()
                - 1.25)
                .abs()
                < 1e-12
        );
    }
}

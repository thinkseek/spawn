//! Model pricing table (`SPAWN_MODEL_PRICES` overrides over [`BUILT_IN`]).

use serde_json::{Map, Value, json};
use spawn_postgres::ModelPrice;

use crate::config::env_value;

const SETTING: &str = "SPAWN_MODEL_PRICES";
const RATES: [&str; 4] = ["input", "output", "cache_write", "cache_read"];
const PRICE_FLAGS: &str = "use one of --price <input,output,cache_write,cache_read> (nonnegative, at least one positive), --price-like <model> or --price-free";

const BUILT_IN: [(&str, [f64; 4]); 82] = [
    ("claude-fable-5-2", [8.0, 40.0, 10.0, 0.2]),
    ("claude-opus-5-6", [4.0, 20.0, 5.0, 0.2]),
    ("claude-opus-5-5", [4.0, 20.0, 5.0, 0.2]),
    ("claude-sonnet-5-6", [2.0, 10.0, 2.5, 0.1]),
    ("claude-sonnet-5-5", [2.0, 10.0, 2.5, 0.1]),
    ("claude-opus-4-8", [5.0, 25.0, 6.25, 0.5]),
    ("claude-opus-4-7", [5.0, 25.0, 6.25, 0.5]),
    ("claude-opus-4-6", [5.0, 25.0, 6.25, 0.5]),
    ("claude-opus-4-6-thinking", [5.0, 25.0, 6.25, 0.5]),
    ("claude-sonnet-4-6", [3.0, 15.0, 3.75, 0.3]),
    ("claude-sonnet-4-5", [3.0, 15.0, 3.75, 0.3]),
    ("claude-haiku-4-5", [1.0, 5.0, 1.25, 0.1]),
    ("claude-opus-5", [5.0, 25.0, 6.25, 0.5]),
    // DeepSeek / Fireworks / Volcengine official list prices (models.dev).
    ("deepseek-ai/deepseek-v4.1-flash", [0.15, 0.60, 0.15, 0.003]),
    ("deepseek-v4.1-flash", [0.15, 0.60, 0.15, 0.003]),
    ("deepseek-v4.1-flash-1214", [0.15, 0.60, 0.15, 0.003]),
    ("deepseek-v4-1-flash", [0.15, 0.60, 0.15, 0.003]),
    ("opensource/deepseek_v4_1_flash", [0.15, 0.60, 0.15, 0.003]),
    (
        "deepseek-v4-1-flash-economy",
        [0.1194, 0.4775, 0.1194, 0.0024],
    ),
    ("deepseek-v4p1-flash", [0.30, 1.20, 0.30, 0.006]),
    ("deepseek-v4p1-flash-1214", [0.15, 0.60, 0.15, 0.003]),
    (
        "deepseek-v4p1-flash-1214-ultrafast",
        [0.375, 1.50, 0.375, 0.0075],
    ),
    ("deepseek-flash", [0.15, 0.60, 0.15, 0.003]),
    ("deepseek-v4-pro", [0.66, 1.98, 0.66, 0.022]),
    ("deepseek-v4-pro-ga", [1.3359, 4.0077, 1.3359, 0.0445]),
    // Google Gemini official API list prices (models.dev).
    ("gemini-4-neon", [3.0, 15.0, 3.0, 0.15]),
    ("gemini-4-neon-s", [3.0, 15.0, 3.0, 0.15]),
    ("gemini-neon", [3.0, 15.0, 3.0, 0.15]),
    ("gemini-4-carbon", [4.0, 20.0, 4.0, 0.20]),
    ("gemini-4-argon", [4.0, 20.0, 4.0, 0.20]),
    ("gemini-pro-orchestrator-neon", [3.0, 15.0, 3.0, 0.15]),
    ("gemini-pro-orchestrator", [4.0, 20.0, 4.0, 0.20]),
    ("gemini-pro-orchestrator-argon", [4.0, 20.0, 4.0, 0.20]),
    ("gemini-4-hydrogen", [1.50, 7.50, 1.50, 0.075]),
    ("gemini-4-hydrogen-tiered", [1.50, 7.50, 1.50, 0.075]),
    ("gemini-4-hydrogen-orchestrator", [1.50, 7.50, 1.50, 0.075]),
    ("gemini-3.8-flash", [1.50, 7.50, 1.50, 0.15]),
    ("gemini-3.7-flash", [1.50, 7.50, 1.50, 0.15]),
    ("gemini-3.6-flash", [1.50, 7.50, 1.50, 0.15]),
    ("gemini-3.1-pro", [2.0, 12.0, 2.0, 0.20]),
    ("gemini-helium", [1.50, 7.50, 1.50, 0.075]),
    ("gemini-4-helium", [1.50, 7.50, 1.50, 0.075]),
    ("gemini-helium-orchestrator", [1.50, 7.50, 1.50, 0.075]),
    ("gemini-flash-worker-agy", [1.50, 7.50, 1.50, 0.075]),
    // xAI official API list prices (models.dev).
    ("grok-4.7-build", [2.0, 6.0, 2.0, 0.50]),
    ("grok-4.7", [2.0, 6.0, 2.0, 0.50]),
    // OpenAI official API list prices (models.dev).
    ("gpt-6.3-astra", [8.0, 40.0, 10.0, 0.40]),
    ("gpt-6.2-astra", [8.0, 40.0, 10.0, 0.40]),
    ("gpt-6.2-sol", [2.0, 10.0, 2.5, 0.10]),
    ("gpt-6-astra", [10.0, 50.0, 12.5, 1.0]),
    ("gpt-6-luna", [0.10, 0.50, 0.125, 0.01]),
    ("gpt-5.4", [2.5, 15.0, 2.5, 0.25]),
    ("gpt-5.3-codex", [1.75, 14.0, 1.75, 0.175]),
    ("codex-auto-review", [1.75, 14.0, 1.75, 0.175]),
    ("gpt-5.4-mini", [0.75, 4.5, 0.75, 0.075]),
    // Zhipu / Fireworks / MiniMax / Alibaba / Volcengine / Moonshot list prices (models.dev).
    ("glm-5-4", [1.20, 4.19, 1.20, 0.30]),
    ("glm-5p3", [1.40, 4.40, 1.40, 0.26]),
    ("glm-5p3-flash", [0.15, 0.50, 0.15, 0.03]),
    ("glm-5-3-flash", [0.1188, 0.4156, 0.1188, 0.0341]),
    ("glm-5p3-flash-ultrafast", [0.375, 1.25, 0.375, 0.075]),
    ("minimax-m4", [0.80, 3.10, 0.80, 0.05]),
    ("minimax-m4-1209", [0.80, 3.10, 0.80, 0.05]),
    ("qwen4-max", [1.50, 4.50, 1.50, 0.075]),
    // Volcengine Ark list price (CNY 3.00 in / 15.00 out / 0.15 cache read per 1M, USD via models.dev).
    ("coze-2-2-turbo", [0.4469, 2.2345, 0.4469, 0.0223]),
    ("coze-2.2-turbo", [0.4469, 2.2345, 0.4469, 0.0223]),
    ("doubao-seed-2-2-turbo", [0.4469, 2.2345, 0.4469, 0.0223]),
    ("doubao-seed-evolving", [0.4469, 2.2345, 0.4469, 0.0223]),
    ("ark/seed-evolving", [0.4469, 2.2345, 0.4469, 0.0223]),
    // Moonshot / Volcengine Ark Kimi K3.2 Flash (CNY 2.00 in / 8.00 out / 0.04 cache read per 1M).
    ("kimi-k3-2-flash", [0.30, 1.20, 0.30, 0.006]),
    ("kimi-k3.2-flash", [0.30, 1.20, 0.30, 0.006]),
    ("ark/kimi-k3.2-flash", [0.30, 1.20, 0.30, 0.006]),
    ("kimi-k3-1-pro", [2.00, 10.00, 2.00, 0.20]),
    ("ark/kimi-k3.1-pro", [1.95, 10.18, 1.95, 0.195]),
    ("kimi-k3", [3.0, 15.0, 3.0, 0.30]),
    ("kimi-k2.7-code", [0.95, 4.0, 0.95, 0.19]),
    // Internal zero-marginal-cost pools.
    ("model_api/seed-serving-dev-test", [0.0, 0.0, 0.0, 0.0]),
    ("model_api/seed-lite", [0.0, 0.0, 0.0, 0.0]),
    ("model_api/seed-lite-20261124-1", [0.0, 0.0, 0.0, 0.0]),
    ("model_api/experimental_0812_256k", [0.0, 0.0, 0.0, 0.0]),
    ("auto_model/alwaysday1_max", [0.0, 0.0, 0.0, 0.0]),
    ("ark/kuka-t", [0.0, 0.0, 0.0, 0.0]),
    ("passthrough/auto", [0.0, 0.0, 0.0, 0.0]),
];

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Prices(Value);

impl Prices {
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

    pub(crate) fn with_store(store: &spawn_postgres::PostgresStore) -> Result<Self, String> {
        let env = Self::from_env()?;
        match store.cost_catalog(env.as_value()) {
            Ok(merged) if merged.is_object() => Ok(Self(merged)),
            _ => Ok(env),
        }
    }

    pub(crate) fn built_in() -> Self {
        let models = BUILT_IN
            .into_iter()
            .map(|(model, rates)| {
                let price: Map<String, Value> = RATES
                    .iter()
                    .zip(rates)
                    .map(|(name, rate)| ((*name).to_string(), json!(rate)))
                    .collect();
                (model.to_string(), Value::Object(price))
            })
            .collect();
        Self(Value::Object(models))
    }

    pub(crate) fn parse(text: &str) -> Result<Self, String> {
        let bad = |why: String| format!("{SETTING}: {why}");
        let value: Value =
            serde_json::from_str(text).map_err(|e| bad(format!("not JSON ({e})")))?;
        let Value::Object(models) = &value else {
            return Err(bad("not a JSON object from model name to its rates".into()));
        };
        for (model, price) in models {
            if model.is_empty() {
                return Err(bad("a model has no name".into()));
            }
            let Value::Object(rates) = price else {
                return Err(bad(format!(
                    "{model}'s price is not an object of {}",
                    RATES.join(", ")
                )));
            };
            if let Some(unknown) = rates.keys().find(|k| !RATES.contains(&k.as_str())) {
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
                    Some(n) if n.is_finite() && n >= 0.0 => {}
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

    pub(crate) fn as_value(&self) -> &Value {
        &self.0
    }

    pub(crate) fn usd(&self, model: &str, counts: [u64; 4]) -> Option<f64> {
        fn date_base(name: &str) -> Option<&str> {
            let dash = name.rfind('-')?;
            let stamp = &name[dash + 1..];
            ((6..=8).contains(&stamp.len()) && stamp.bytes().all(|b| b.is_ascii_digit()))
                .then_some(&name[..dash])
        }
        fn strip_effort(name: &str) -> &str {
            ["-low", "-medium", "-high", "-xhigh", "-max", "-ultrafast"]
                .into_iter()
                .find_map(|s| name.strip_suffix(s))
                .unwrap_or(name)
        }
        fn strip_vendor_prefix(name: &str) -> Option<&str> {
            [
                "passthrough/accounts/fireworks/models/",
                "passthrough/accounts/fireworks/routers/",
                "accounts/fireworks/models/",
                "accounts/fireworks/routers/",
                "passthrough/",
                "anthropic/",
                "openai/",
                "google/",
                "deepseek/",
                "openrouter/",
                "vertex_ai/",
                "gemini/",
                "cursor/",
                "xai/",
            ]
            .into_iter()
            .find_map(|p| name.strip_prefix(p))
            .filter(|rest| !rest.is_empty())
        }
        let lookup = |m: &str| {
            let no_effort = strip_effort(m);
            let no_date = date_base(m).unwrap_or(m);
            let base = date_base(no_effort).unwrap_or(no_effort);
            let reverse = strip_effort(no_date);
            [m, no_effort, no_date, base, reverse]
                .into_iter()
                .find_map(|k| self.0.get(k))
        };
        let resolve = |m: &str| lookup(m).or_else(|| strip_vendor_prefix(m).and_then(lookup));
        let lower = model.to_ascii_lowercase();
        let rates =
            resolve(model).or_else(|| (lower != model).then(|| resolve(&lower)).flatten())?;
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
#[path = "model_prices_tests.rs"]
mod model_prices_tests;

#[cfg(test)]
mod tests {
    use super::{Prices, SETTING};

    #[test]
    fn prices_parse_usd_built_in_and_suffix_normalization_contract() {
        let two = Prices::parse(
            r#"{"bb-model-x":{"input":3,"output":15,"cache_write":3.75,"cache_read":0.3},
                "bb-model-y":{"input":1,"output":5,"cache_write":1.25,"cache_read":0.1}}"#,
        )
        .unwrap();
        assert!(
            (two.usd("bb-model-x", [1000, 2000, 10_000, 50_000]).unwrap() - 0.0855).abs() < 1e-12
        );
        assert!((two.usd("bb-model-y", [200_000, 40_000, 0, 0]).unwrap() - 0.4).abs() < 1e-12);
        assert_eq!(two.usd("bb-model-z", [5000, 500, 0, 0]), None);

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
            assert!(Prices::parse(bad).unwrap_err().contains(SETTING), "{bad}");
        }
        Prices::parse(r#"{"m":{"input":0,"output":0,"cache_write":0,"cache_read":0}}"#).unwrap();
        Prices::parse("{}").unwrap();

        let bi = Prices::built_in();
        assert_eq!(Prices::parse(&bi.as_value().to_string()).unwrap(), bi);
        assert!(bi.usd("claude-opus-5-5", [1_000_000, 0, 0, 0]).is_some());
        assert!((bi.usd("gemini-4-neon-high", [1_000_000, 0, 0, 0]).unwrap() - 3.0).abs() < 1e-12);
        assert!((bi.usd("gemini-helium", [1_000_000, 0, 0, 0]).unwrap() - 1.50).abs() < 1e-12);
        assert!((bi.usd("gemini-helium-high", [1_000_000, 0, 0, 0]).unwrap() - 1.50).abs() < 1e-12);
        assert!(
            (bi.usd("gemini-helium-medium", [0, 1_000_000, 0, 0])
                .unwrap()
                - 7.50)
                .abs()
                < 1e-12
        );
        assert!(
            (bi.usd("gemini-flash-worker-agy", [1_000_000, 0, 0, 0])
                .unwrap()
                - 1.50)
                .abs()
                < 1e-12
        );
        assert!(
            (bi.usd("deepseek-v4-1-flash-261017", [1_000_000, 0, 0, 0])
                .unwrap()
                - 0.15)
                .abs()
                < 1e-12
        );
        assert!(
            (bi.usd(
                "passthrough/deepseek-v4-1-flash-261214",
                [1_000_000, 0, 0, 0]
            )
            .unwrap()
                - 0.15)
                .abs()
                < 1e-12
        );
        assert!(
            (bi.usd("deepseek/deepseek-flash", [1_000_000, 0, 0, 0])
                .unwrap()
                - 0.15)
                .abs()
                < 1e-12
        );
        assert!((bi.usd("ark/kimi-k3.1-pro", [1_000_000, 0, 0, 0]).unwrap() - 1.95).abs() < 1e-12);
        assert!(
            (bi.usd("passthrough/glm-5-4-261123", [1_000_000, 0, 0, 0])
                .unwrap()
                - 1.20)
                .abs()
                < 1e-12
        );
        assert!(
            (bi.usd("google/gemini-4-carbon-high", [1_000_000, 0, 0, 0])
                .unwrap()
                - 4.0)
                .abs()
                < 1e-12
        );
        assert_eq!(
            bi.usd(
                "model_api/seed-serving-dev-test-20261128",
                [1_000_000, 5, 0, 0]
            ),
            Some(0.0)
        );
        assert_eq!(bi.usd("fleet-model-unknown", [1, 0, 0, 0]), None);
        assert_eq!(bi.usd("fleet-model-unknown-261017", [1, 0, 0, 0]), None);

        let ov = Prices::parse(
            r#"{"gemini-4-neon":{"input":3.0,"output":15,"cache_write":3.0,"cache_read":0.15},
                "gemini-4-neon-high":{"input":9,"output":90,"cache_write":9,"cache_read":0.9}}"#,
        )
        .unwrap();
        assert!((ov.usd("gemini-4-neon-high", [1_000_000, 0, 0, 0]).unwrap() - 9.0).abs() < 1e-12);
        assert!((ov.usd("gemini-4-neon", [1_000_000, 0, 0, 0]).unwrap() - 3.0).abs() < 1e-12);
    }

    #[test]
    fn deepseek_v4p1_fireworks_aliases_match_built_in_rates() {
        let bi = Prices::built_in();
        for fw_model in [
            "deepseek-v4p1-flash-1214",
            "passthrough/deepseek-v4p1-flash-1214",
            "passthrough/accounts/fireworks/models/deepseek-v4p1-flash-1214",
        ] {
            assert!(
                (bi.usd(fw_model, [1_000_000, 0, 0, 0]).unwrap() - 0.15).abs() < 1e-12,
                "{fw_model} should match deepseek-v4p1-flash-1214 pricing"
            );
        }
        for ufast in [
            "deepseek-v4p1-flash-1214-ultrafast",
            "DeepSeek-V4P1-Flash-1214-Ultrafast",
            "passthrough/accounts/fireworks/models/deepseek-v4p1-flash-1214-ultrafast",
            "passthrough/accounts/fireworks/routers/deepseek-v4p1-flash-1214-ultrafast",
            "accounts/fireworks/routers/deepseek-v4p1-flash-1214-ultrafast",
        ] {
            assert!(
                (bi.usd(ufast, [1_000_000, 0, 0, 0]).unwrap() - 0.375).abs() < 1e-12,
                "{ufast} should match deepseek-v4p1-flash-1214-ultrafast pricing"
            );
        }
        assert!(
            (bi.usd(
                "passthrough/accounts/fireworks/models/glm-5p3-flash",
                [1_000_000, 0, 0, 0]
            )
            .unwrap()
                - 0.15)
                .abs()
                < 1e-12
        );
        assert!(
            (bi.usd(
                "passthrough/accounts/fireworks/models/qwen4-max",
                [1_000_000, 0, 0, 0]
            )
            .unwrap()
                - 1.50)
                .abs()
                < 1e-12
        );
    }

    #[test]
    fn tail_models_and_xai_prefix_match_verified_rates() {
        let bi = Prices::built_in();
        for (model, want) in [
            ("model_api/seed-lite-20261124-1", [0.0, 0.0, 0.0, 0.0]),
            (
                "passthrough/accounts/fireworks/models/minimax-m4-1209",
                [0.80, 3.10, 0.80, 0.05],
            ),
            (
                "deepseek-v4-1-flash-economy-261214",
                [0.1194, 0.4775, 0.1194, 0.0024],
            ),
            ("gpt-6-luna", [0.10, 0.50, 0.125, 0.01]),
            (
                "deepseek-v4-pro-ga-260813",
                [1.3359, 4.0077, 1.3359, 0.0445],
            ),
            ("passthrough/auto", [0.0, 0.0, 0.0, 0.0]),
            ("glm-5p3", [1.40, 4.40, 1.40, 0.26]),
            ("codex-auto-review", [1.75, 14.0, 1.75, 0.175]),
            ("glm-5-3-flash-260828", [0.1188, 0.4156, 0.1188, 0.0341]),
            ("xai/grok-4.7-build", [2.0, 6.0, 2.0, 0.50]),
        ] {
            for (idx, rate) in want.into_iter().enumerate() {
                let mut counts = [0_u64; 4];
                counts[idx] = 1_000_000;
                let got = bi
                    .usd(model, counts)
                    .unwrap_or_else(|| panic!("{model} must be priced"));
                assert!(
                    (got - rate).abs() < 1e-12,
                    "{model} rate[{idx}]: expected {rate}, got {got}"
                );
            }
        }
        assert_eq!(bi.usd("auto", [1_000_000, 0, 0, 0]), None);
    }
}

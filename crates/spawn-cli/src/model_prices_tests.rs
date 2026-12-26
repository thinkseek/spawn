use super::Prices;

fn assert_rates(model: &str, expected: [f64; 4]) {
    let prices = Prices::built_in();
    for (index, rate) in expected.into_iter().enumerate() {
        let mut counts = [0_u64; 4];
        counts[index] = 1_000_000;
        let actual = prices
            .usd(model, counts)
            .unwrap_or_else(|| panic!("{model} must be priced"));
        assert!(
            (actual - rate).abs() < 1e-12,
            "{model} rate {index}: expected {rate}, got {actual}"
        );
    }
}

#[test]
fn claude_5_6_rates_match_the_current_family() {
    assert_rates("claude-opus-5-6", [4.0, 20.0, 5.0, 0.2]);
    assert_rates("claude-sonnet-5-6", [2.0, 10.0, 2.5, 0.1]);
}

#[test]
fn deepseek_v41_spelling_and_date_effort_suffixes_match() {
    for model in [
        "deepseek-ai/DeepSeek-V4.1-Flash",
        "deepseek-ai/DeepSeek-V4.1-Flash-261214",
        "deepseek-ai/DeepSeek-V4.1-Flash-high",
        "deepseek-v4.1-flash",
        "deepseek-v4.1-flash-261214",
    ] {
        assert_rates(model, [0.27, 1.10, 0.27, 0.07]);
    }
}

#[test]
fn internal_zero_marginal_cost_pools_are_explicitly_zero() {
    for model in [
        "model_api/seed-lite",
        "model_api/seed-lite-20261124",
        "model_api/experimental_0812_256k",
        "auto_model/alwaysday1_max",
        "ark/kuka-t",
    ] {
        assert_eq!(
            Prices::built_in().usd(model, [1_000_000, 1_000_000, 0, 0]),
            Some(0.0),
            "{model}"
        );
    }
}

#[test]
fn undocumented_coze_rate_is_not_fabricated() {
    // No documented built-in rate exists in the repository or its history.
    // A database catalog override can still supply the verified price.
    assert_eq!(
        Prices::built_in().usd("coze-2-2-turbo", [1_000_000, 0, 0, 0]),
        None
    );
}

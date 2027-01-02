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
        assert_rates(model, [0.15, 0.60, 0.15, 0.003]);
    }
}

#[test]
fn official_vendor_rates_and_cursor_prefix_match() {
    assert_rates("gpt-6.3-astra", [8.0, 40.0, 10.0, 0.40]);
    assert_rates("gemini-4-argon", [4.0, 20.0, 4.0, 0.20]);
    assert_rates("cursor/claude-opus-5-6", [4.0, 20.0, 5.0, 0.2]);
    assert_rates("doubao-seed-2-2-turbo", [0.4469, 2.2345, 0.4469, 0.0223]);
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
fn gemini_4_hydrogen_tiered_variants_match_hydrogen_rates() {
    for model in [
        "gemini-4-hydrogen-tiered",
        "gemini-4-hydrogen-tiered-high",
        "gemini-4-hydrogen-tiered-medium",
        "google/gemini-4-hydrogen-tiered-high",
    ] {
        assert_rates(model, [1.50, 7.50, 1.50, 0.075]);
    }
}

#[test]
fn coze_2_2_turbo_volcengine_rates_match() {
    for model in [
        "coze-2-2-turbo",
        "coze-2-2-turbo-261215",
        "passthrough/coze-2-2-turbo-261215",
        "coze-2.2-turbo",
    ] {
        assert_rates(model, [0.4469, 2.2345, 0.4469, 0.0223]);
    }
}

#[test]
fn kimi_k3_2_flash_and_active_fleet_aliases_are_priced() {
    for model in [
        "kimi-k3-2-flash",
        "kimi-k3-2-flash-261221",
        "passthrough/kimi-k3-2-flash-261221",
        "kimi-k3.2-flash",
        "ark/kimi-k3.2-flash",
    ] {
        assert_rates(model, [0.30, 1.20, 0.30, 0.006]);
    }
    for model in ["deepseek-v4.1-flash-1214", "opensource/deepseek_v4_1_flash"] {
        assert_rates(model, [0.15, 0.60, 0.15, 0.003]);
    }
    for model in ["doubao-seed-evolving", "ark/seed-evolving"] {
        assert_rates(model, [0.4469, 2.2345, 0.4469, 0.0223]);
    }
    assert_rates("claude-opus-4-6-thinking", [5.0, 25.0, 6.25, 0.5]);
    for model in [
        "gemini-4-helium",
        "gemini-helium-orchestrator",
        "gemini-4-hydrogen-orchestrator",
    ] {
        assert_rates(model, [1.50, 7.50, 1.50, 0.075]);
    }
    for model in ["gemini-4-neon-s", "gemini-neon-high", "gemini-neon-xhigh"] {
        assert_rates(model, [3.0, 15.0, 3.0, 0.15]);
    }
}

#[test]
fn unknown_model_stays_unpriced() {
    assert_eq!(
        Prices::built_in().usd("nonexistent-model-x", [1_000_000, 0, 0, 0]),
        None
    );
}

//! Cross-repo Cairn proof integrity & watermark invariant tests for `spec/cairn/tier_watermarks.ca`.

use std::path::PathBuf;

use serde_json::Value;
use spawn_core::node_proto::codec::sha256_hex;
use spawn_core::node_proto::tier_watermarks_verified::{
    SpawnTierWatermarksMemoryFieldsState, spawn_tier_watermarks_clamp_tier_free_mb,
    spawn_tier_watermarks_disk_recovery_bytes, spawn_tier_watermarks_double_floor_bytes,
    spawn_tier_watermarks_is_l1_kill, spawn_tier_watermarks_is_pre_oom,
    spawn_tier_watermarks_mem_low_floor_bytes, spawn_tier_watermarks_next_hysteresis_low,
    spawn_tier_watermarks_pre_oom_floor_bytes, spawn_tier_watermarks_validate_beat_memory,
    spawn_tier_watermarks_validate_scratch_budget,
};

const GIB: i64 = 1 << 30;
const TIB: i64 = 1 << 40;

#[test]
fn cairn_tier_watermarks_proof_sha256_matches_source_and_rust_artifact() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|p| p.parent())
        .expect("workspace root")
        .to_path_buf();
    let proof_raw =
        std::fs::read_to_string(root.join("spec/cairn/tier_watermarks.proof.json")).expect("proof");
    let proof: Value = serde_json::from_str(&proof_raw).expect("parse proof json");
    assert_eq!(proof["schema"], "cairn.proof.v1");
    assert_eq!(proof["extern_policy"], "require_real");
    assert_eq!(proof["go_package"], "tiers");
    assert!(proof["verified_cases"].as_u64().unwrap_or(0) >= 1_000);

    let ca_bytes = std::fs::read(root.join("spec/cairn/tier_watermarks.ca")).expect("read .ca");
    let want_ca = proof["sources"][0]["sha256"]
        .as_str()
        .expect("source sha256");
    assert_eq!(
        sha256_hex(&ca_bytes),
        want_ca,
        "spec/cairn/tier_watermarks.ca drifted from tier_watermarks.proof.json"
    );

    let rs_bytes =
        std::fs::read(root.join("crates/spawn-core/src/node_proto/tier_watermarks_verified.rs"))
            .expect("read generated rust");
    let want_rs = proof["rust_sha256"].as_str().expect("rust_sha256");
    assert_eq!(
        sha256_hex(&rs_bytes),
        want_rs,
        "tier_watermarks_verified.rs drifted from tier_watermarks.proof.json"
    );
}

#[test]
fn cairn_tier_watermarks_floors_hysteresis_clamp_and_beat_bounds_hold() {
    assert_eq!(spawn_tier_watermarks_mem_low_floor_bytes(32 * GIB), 4 * GIB);
    assert_eq!(
        spawn_tier_watermarks_mem_low_floor_bytes(2 * TIB),
        128 * GIB
    );
    assert_eq!(spawn_tier_watermarks_double_floor_bytes(4 * GIB), 8 * GIB);
    assert_eq!(spawn_tier_watermarks_double_floor_bytes(i64::MAX), i64::MAX);
    assert_eq!(
        spawn_tier_watermarks_disk_recovery_bytes(16 * GIB),
        20 * GIB
    );
    assert_eq!(
        spawn_tier_watermarks_disk_recovery_bytes(i64::MAX),
        i64::MAX
    );
    assert_eq!(spawn_tier_watermarks_pre_oom_floor_bytes(32 * GIB), 2 * GIB);
    assert_eq!(spawn_tier_watermarks_pre_oom_floor_bytes(2 * TIB), 64 * GIB);
    assert!(spawn_tier_watermarks_is_pre_oom(2 * TIB, 63 * GIB));
    assert!(!spawn_tier_watermarks_is_pre_oom(2 * TIB, 64 * GIB));
    assert!(spawn_tier_watermarks_is_l1_kill(31 * GIB, 64 * GIB));
    assert!(!spawn_tier_watermarks_is_l1_kill(32 * GIB, 64 * GIB));

    // Hysteresis deadband [4 GiB, 8 GiB)
    assert!(spawn_tier_watermarks_next_hysteresis_low(
        false,
        4 * GIB - 1,
        4 * GIB,
        8 * GIB
    ));
    assert!(!spawn_tier_watermarks_next_hysteresis_low(
        false,
        6 * GIB,
        4 * GIB,
        8 * GIB
    ));
    assert!(spawn_tier_watermarks_next_hysteresis_low(
        true,
        6 * GIB,
        4 * GIB,
        8 * GIB
    ));
    assert!(!spawn_tier_watermarks_next_hysteresis_low(
        true,
        8 * GIB,
        4 * GIB,
        8 * GIB
    ));

    // Tier free clamp + wire cap
    assert_eq!(
        spawn_tier_watermarks_clamp_tier_free_mb(32_768, 8_192, 40_000),
        24_576
    );
    assert_eq!(
        spawn_tier_watermarks_clamp_tier_free_mb(32_768, 8_192, 20_000),
        11_808
    );
    assert_eq!(
        spawn_tier_watermarks_clamp_tier_free_mb(32_768, 40_000, 40_000),
        0
    );

    // Beat memory & scratch bounds
    assert!(spawn_tier_watermarks_validate_beat_memory(
        SpawnTierWatermarksMemoryFieldsState::AllAbsent,
        0,
        0,
        0,
    ));
    assert!(!spawn_tier_watermarks_validate_beat_memory(
        SpawnTierWatermarksMemoryFieldsState::Partial,
        64 * GIB,
        32 * GIB,
        0,
    ));
    assert!(spawn_tier_watermarks_validate_beat_memory(
        SpawnTierWatermarksMemoryFieldsState::AllPresent,
        64 * GIB,
        40 * GIB,
        8 * GIB,
    ));
    assert!(!spawn_tier_watermarks_validate_beat_memory(
        SpawnTierWatermarksMemoryFieldsState::AllPresent,
        64 * GIB,
        40 * GIB,
        41 * GIB,
    ));
    assert!(spawn_tier_watermarks_validate_scratch_budget(
        0,
        (1_i64 << 43) - 1
    ));
    assert!(!spawn_tier_watermarks_validate_scratch_budget(10, 9));
    assert!(!spawn_tier_watermarks_validate_scratch_budget(
        0,
        1_i64 << 43
    ));
}

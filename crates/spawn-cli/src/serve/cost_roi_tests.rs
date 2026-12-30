//! Focused unit tests for [`super::cost_roi`].

use super::*;
use std::os::unix::fs::MetadataExt as _;

fn sample_window() -> RoiWindowReport {
    RoiWindowReport {
        matched_tokens: 1_000_000,
        threads_analyzed: 12,
        match_rate_pct: 99,
        free_cheap_tokens: 650_000,
        scarce_tokens: 350_000,
        ark_weighted_tokens: 420_000,
        directions: vec![RoiDirectionRow {
            id: "oge".into(),
            label: "OGE 2D/3D".into(),
            threads: 5,
            total_tokens: 500_000,
            free_cheap_tokens: 300_000,
            scarce_tokens: 200_000,
            ark_weighted_tokens: 300_000,
            top_case: "OGE marathon".into(),
            note: "rotate at 200k".into(),
        }],
        archetypes: vec![RoiArchetypeRow {
            code: "D1".into(),
            label: "Marathon orchestrator".into(),
            threads: 1,
            free_cheap_tokens: 0,
            scarce_tokens: 200_000,
            ark_weighted_tokens: 0,
        }],
        marathons: vec![RoiMarathonAlert {
            title: "OGE marathon".into(),
            total_tokens: 200_000,
            calls: 500,
            avg_ctx_k: 292,
            pct_over_200k: 88,
            human_msgs: 20,
            wake_msgs: 180,
            node: "n252".into(),
        }],
        gpt62: RoiGpt62Split {
            total_threads: 4,
            total_raw_tokens: 10_000,
            total_ark_weighted: 286_000,
            micro_review_pct: 10,
            hard_p0_pct: 30,
            routine_misuse_pct: 60,
        },
        model_bench: vec![RoiModelBench {
            repo: "oge".into(),
            task_kind: "coding".into(),
            model: "deepseek-v4.1-flash-1214".into(),
            samples: 12,
            median_tokens: 3_500_000,
            median_calls: 38,
            median_ark_weighted: 2_100_000,
            pass_pct: 100,
        }],
        tool_bloat: vec![RoiToolBloatCase {
            title: "Audit 27".into(),
            total_tokens: 149_800_000,
            calls: 540,
            read_cmds: 315,
            dup_cmds: 4,
            stdout_kb: 1771,
            pattern: "sed_stdout_dump".into(),
        }],
        actions: vec!["Rotate marathon threads above 200k context floor".into()],
    }
}

fn sample_snapshot() -> CostRoiSnapshot {
    CostRoiSnapshot {
        generated_at_ms: 1_798_600_000_000,
        analyzer_version: "cost-roi-v1".into(),
        sources: vec!["n252:t3".into(), "n252:agy".into()],
        health: RoiHealth::Watch { alerts: 1 },
        summary: "65% free/low-mult; 1 marathon thread over 200k floor".into(),
        window_7d: sample_window(),
        window_24h: sample_window(),
    }
}

#[test]
fn closed_adt_rejects_unknown_fields_and_unit_variants_are_structs() {
    let mut s = sample_snapshot();
    s.health = RoiHealth::Healthy {};
    let raw = serde_json::to_string(&s).unwrap();
    let v: Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(v["health"]["kind"], "Healthy");
    let mut extra = v.clone();
    extra["health"]["bogus"] = json!(1);
    assert!(serde_json::from_value::<CostRoiSnapshot>(extra).is_err());
    let mut extra_top = v;
    extra_top["unknown_field"] = json!(true);
    assert!(serde_json::from_value::<CostRoiSnapshot>(extra_top).is_err());
    assert!(validate(&s).is_ok());
}

#[test]
fn validation_rejects_bad_conservation_and_bounds() {
    let mut s = sample_snapshot();
    s.health = RoiHealth::Alert { alerts: 0 };
    assert!(validate(&s).is_err());

    s = sample_snapshot();
    s.window_7d.free_cheap_tokens = 900_000;
    s.window_7d.scarce_tokens = 900_000;
    assert!(validate(&s).is_err());

    s = sample_snapshot();
    s.window_24h.gpt62.routine_misuse_pct = 90;
    assert!(validate(&s).is_err());

    s = sample_snapshot();
    s.window_7d.marathons[0].pct_over_200k = 101;
    assert!(validate(&s).is_err());
}

#[test]
fn ingest_persists_0600_redacts_secrets_and_rejects_symlinks() {
    let dir = std::env::temp_dir().join(format!("spawn-cost-roi-test-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    let path = dir.join("cost-roi").join("latest.json");
    let mut s = sample_snapshot();
    s.summary = "token sk-1234567890abcdef1234567890abcdef leaked".into();
    let bytes = serde_json::to_vec(&s).unwrap();
    let saved = ingest_bytes(&bytes, &path).unwrap();
    assert!(!saved.summary.contains("sk-1234567890"));
    assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o600);
    let loaded = load_snapshot(&path).unwrap();
    assert_eq!(loaded.analyzer_version, "cost-roi-v1");

    let link = dir.join("symlink.json");
    std::os::unix::fs::symlink(&path, &link).unwrap();
    assert!(load_snapshot(&link).is_none());
    let _ = fs::remove_dir_all(&dir);
}

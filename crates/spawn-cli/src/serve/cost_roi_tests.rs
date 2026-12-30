//! Focused tests for [`super::cost_roi`].

use super::*;
use std::os::unix::fs::MetadataExt as _;

fn sample_case() -> RoiCaseRef {
    RoiCaseRef {
        title: "Implement #1480 MCP param errors".into(),
        model: "GPT-6.2 Astra (28.6x)".into(),
        tokens: 23_000_000,
        calls: 65,
        role_tag: "A1".into(),
        detail: "常规功能实现，可切 DS Flash 0.6x".into(),
    }
}

fn sample_window() -> RoiWindowReport {
    RoiWindowReport {
        health: RoiHealth::Healthy {},
        summary: "窗口健康，低倍占比 80%".into(),
        matched_tokens: 1_000_000,
        threads_analyzed: 12,
        match_rate_pct: 99,
        total_merged_prs: 10,
        free_cheap_tokens: 800_000,
        scarce_tokens: 200_000,
        ark_weighted_tokens: 500_000,
        models: vec![RoiModelRow {
            model: "Ark DS Flash (0.6x)".into(),
            channel: "arkPlan".into(),
            tier: ModelCostTier::CheapPlan {},
            multiplier_x10: 6,
            threads: 10,
            calls: 120,
            total_tokens: 800_000,
            ark_weighted_tokens: 480_000,
            share_pct: 80,
            ark_share_pct: 96,
            top_directions: "OGE 80%".into(),
            top_cases: vec![sample_case()],
        }],
        directions: vec![RoiDirectionRow {
            id: "oge".into(),
            label: "OGE 2D/3D 引擎".into(),
            threads: 8,
            total_tokens: 800_000,
            free_cheap_tokens: 650_000,
            scarce_tokens: 150_000,
            ark_weighted_tokens: 450_000,
            merged_prs: 10,
            tokens_per_pr: 80_000,
            roi_tier: RoiTier::High {},
            model_mix: "DS Flash 81% · Neon 19%".into(),
            top_cases: vec![sample_case()],
        }],
        archetypes: vec![RoiArchetypeRow {
            code: "A1".into(),
            label: "核心功能实现".into(),
            threads: 6,
            free_cheap_tokens: 600_000,
            scarce_tokens: 100_000,
            ark_weighted_tokens: 400_000,
            top_case: "Implement #1480".into(),
        }],
        marathons: vec![RoiMarathonAlert {
            title: "OGE 主线程".into(),
            direction: "OGE 2D/3D 引擎".into(),
            model: "AGY Neon (5h)".into(),
            total_tokens: 500_000,
            calls: 120,
            avg_ctx_k: 220,
            pct_over_200k: 65,
            human_msgs: 12,
            wake_msgs: 40,
            node: "n252".into(),
        }],
        gpt62: RoiGpt62Split {
            total_threads: 2,
            total_raw_tokens: 10_000,
            total_ark_weighted: 286_000,
            micro_review_pct: 20,
            hard_p0_pct: 50,
            routine_misuse_pct: 30,
            cases: vec![sample_case()],
        },
        model_bench: vec![RoiModelBench {
            repo: "oge".into(),
            task_kind: "coding".into(),
            model: "Ark DS Flash (0.6x)".into(),
            samples: 20,
            median_tokens: 4_000_000,
            median_calls: 35,
            median_ark_weighted: 2_400_000,
            pass_pct: 95,
        }],
        tool_bloat: vec![RoiToolBloatCase {
            title: "Audit 27".into(),
            direction: "多仓安全审计与修复".into(),
            model: "Ark DS Flash (0.6x)".into(),
            total_tokens: 150_000_000,
            calls: 400,
            read_cmds: 220,
            dup_cmds: 25,
            stdout_kb: 1100,
            pattern: "shell-read 刷屏".into(),
        }],
        actions: vec!["常规编码优先 DS Flash 0.6x".into()],
    }
}

fn sample_snapshot() -> CostRoiSnapshot {
    CostRoiSnapshot {
        generated_at_ms: 1_798_500_000_000,
        analyzer_version: "cost-roi-v2".into(),
        sources: vec!["n252:t3-sqlite".into()],
        health: RoiHealth::Healthy {},
        summary: "7d 归集 1.0M，健康".into(),
        daily_trend: vec![RoiHistoryPoint {
            day: "2026-12-29".into(),
            matched_tokens: 500_000,
            free_pct: 80,
            gpt62_raw_tokens: 5_000,
            gpt62_misuse_pct: 30,
            marathons: 1,
            tool_bloat: 1,
            merged_prs: 5,
        }],
        window_7d: sample_window(),
        window_24h: sample_window(),
    }
}

#[test]
fn closed_adt_rejects_unknown_fields_and_unit_variants_are_structs() {
    let s = sample_snapshot();
    let v: Value = serde_json::to_value(&s).unwrap();
    assert_eq!(v["health"]["kind"], "Healthy");
    assert_eq!(v["window_7d"]["directions"][0]["roi_tier"]["kind"], "High");
    assert_eq!(v["window_7d"]["models"][0]["tier"]["kind"], "CheapPlan");
    let mut extra = v.clone();
    extra["health"]["bogus"] = json!(1);
    assert!(serde_json::from_value::<CostRoiSnapshot>(extra).is_err());
    let mut extra_top = v;
    extra_top["unknown_field"] = json!(true);
    assert!(serde_json::from_value::<CostRoiSnapshot>(extra_top).is_err());
    assert!(validate(&s).is_ok());
}

#[test]
fn validation_rejects_bad_conservation_day_and_bounds() {
    let mut s = sample_snapshot();
    s.window_24h.health = RoiHealth::Alert { alerts: 0 };
    assert!(validate(&s).is_err());

    s = sample_snapshot();
    s.window_7d.free_cheap_tokens = 900_000;
    s.window_7d.scarce_tokens = 900_000;
    assert!(validate(&s).is_err());

    s = sample_snapshot();
    s.daily_trend[0].day = "bad-date".into();
    assert!(validate(&s).is_err());

    s = sample_snapshot();
    s.window_7d.models[0].share_pct = 101;
    assert!(validate(&s).is_err());
}

#[test]
fn ingest_persists_0600_merges_history_redacts_secrets_and_rejects_symlinks() {
    let dir = std::env::temp_dir().join(format!("spawn-cost-roi-v2-test-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    let path = dir.join("cost-roi").join("latest.json");
    let mut s1 = sample_snapshot();
    s1.summary = "token sk-1234567890abcdef1234567890abcdef leaked".into();
    let saved1 = ingest_bytes(&serde_json::to_vec(&s1).unwrap(), &path).unwrap();
    assert!(!saved1.summary.contains("sk-1234567890"));
    assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o600);
    assert_eq!(saved1.daily_trend.len(), 1);

    let mut s2 = sample_snapshot();
    s2.daily_trend = vec![RoiHistoryPoint {
        day: "2026-12-30".into(),
        matched_tokens: 400_000,
        free_pct: 85,
        gpt62_raw_tokens: 1_000,
        gpt62_misuse_pct: 10,
        marathons: 0,
        tool_bloat: 0,
        merged_prs: 6,
    }];
    let saved2 = ingest_bytes(&serde_json::to_vec(&s2).unwrap(), &path).unwrap();
    assert_eq!(saved2.daily_trend.len(), 2);
    assert_eq!(saved2.daily_trend[0].day, "2026-12-29");
    assert_eq!(saved2.daily_trend[1].day, "2026-12-30");
    assert_eq!(
        fs::metadata(path.with_file_name("history.json"))
            .unwrap()
            .mode()
            & 0o777,
        0o600
    );

    let loaded = load_snapshot(&path).unwrap();
    assert_eq!(loaded.analyzer_version, "cost-roi-v2");
    let link = dir.join("symlink.json");
    std::os::unix::fs::symlink(&path, &link).unwrap();
    assert!(load_snapshot(&link).is_none());
    let _ = fs::remove_dir_all(&dir);
}

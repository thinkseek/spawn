//! Focused tests for [`super::ui_eval`]; mirror of `graft_monitor_tests.rs`.

use super::*;
use std::os::unix::fs::MetadataExt as _;

fn base() -> UiEvalSnapshot {
    UiEvalSnapshot {
        generated_at_ms: 1_700_000_000_000,
        evaluator_version: "ui-craft-1".into(),
        projects: vec![ProjectUiEval {
            project: "spawn".into(),
            target_url: "https://spawn.example".into(),
            evaluated_commit: "0123456789abcdef".into(),
            views_checked: 4,
            l1_verdict: UiGateVerdict::Pass {},
            l1_counts: L1Counts {
                veto: 0,
                warn: 0,
                pass: 18,
            },
            score: 60,
            ceiling_cap: 74,
            ceiling_reason: "missing L1.5 blind benchmark".into(),
            grade: UiEvalGrade::L2_Clear {},
            axes: UiEvalAxes {
                hierarchy_signal: 3,
                rhythm_optical: 3,
                feel_ergonomics: 3,
                type_surface: 3,
                mobile_resilience: 3,
                benchmark_fit: 3,
            },
            top_bottleneck: "dense table scan".into(),
            next_upgrade: "xray annotation pass".into(),
        }],
    }
}

#[test]
fn closed_adt_rejects_unknown_fields_and_empty_variants_are_structs() {
    let raw = serde_json::to_string(&base()).unwrap();
    let v: Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(v["projects"][0]["l1_verdict"]["kind"], "Pass");
    assert_eq!(v["projects"][0]["grade"]["kind"], "L2_Clear");
    let mut extra = v.clone();
    extra["projects"][0]["score"] = json!(99);
    extra["projects"][0]["l1_verdict"]["bogus"] = json!(1);
    assert!(serde_json::from_value::<UiEvalSnapshot>(extra).is_err());
    let unknown_top = json!({"generated_at_ms":1,"evaluator_version":"x","projects":[],"nope":1});
    assert!(serde_json::from_value::<UiEvalSnapshot>(unknown_top).is_err());
    assert!(validate(&base()).is_ok());
}

#[test]
fn ratchet_enforces_score_and_count_caps() {
    let mut s = base();
    s.projects[0].score = 75;
    s.projects[0].ceiling_cap = 74;
    s.projects[0].grade = UiEvalGrade::L3_Crafted {};
    assert!(validate(&s).is_err());
    s.projects[0].score = 40;
    s.projects[0].ceiling_cap = 49;
    s.projects[0].grade = UiEvalGrade::L1_Functional {};
    s.projects[0].l1_counts.veto = 1;
    s.projects[0].l1_verdict = UiGateVerdict::Veto {
        redline: "contrast".into(),
        view: "readme".into(),
    };
    assert!(validate(&s).is_ok());
    s.projects[0].ceiling_cap = 50;
    assert!(validate(&s).is_err());
    s.projects[0].l1_counts.veto = 0;
    s.projects[0].l1_counts.warn = 1;
    s.projects[0].l1_verdict = UiGateVerdict::Warn { count: 1 };
    s.projects[0].ceiling_cap = 69;
    assert!(validate(&s).is_ok());
    s.projects[0].ceiling_cap = 70;
    assert!(validate(&s).is_err());
}

#[test]
fn ratchet_enforces_verdict_grade_and_url_invariants() {
    let mut s = base();
    s.projects[0].l1_counts.veto = 2;
    assert!(validate(&s).is_err());
    s = base();
    s.projects[0].l1_verdict = UiGateVerdict::Veto {
        redline: "r".into(),
        view: "v".into(),
    };
    assert!(validate(&s).is_err());
    s = base();
    s.projects[0].l1_counts.warn = 2;
    s.projects[0].l1_verdict = UiGateVerdict::Warn { count: 1 };
    s.projects[0].ceiling_cap = 69;
    assert!(validate(&s).is_err());
    s = base();
    s.projects[0].grade = UiEvalGrade::L4_Signature {};
    assert!(validate(&s).is_err());
    s = base();
    s.projects[0].score = 95;
    s.projects[0].ceiling_cap = 100;
    s.projects[0].grade = UiEvalGrade::L4_Signature {};
    assert!(validate(&s).is_err());
    s = base();
    s.projects[0].target_url = "javascript:alert(1)".into();
    assert!(validate(&s).is_err());
}

#[test]
fn atomic_write_read_roundtrip_and_redaction() {
    let dir = std::env::temp_dir().join(format!("ui-eval-test-{}", std::process::id()));
    let path = dir.join("latest.json");
    let mut snap = base();
    snap.projects[0].top_bottleneck = "token sk-abcdef0123456789ABCDEF".into();
    let bytes = serde_json::to_vec(&snap).unwrap();
    ingest_bytes(&bytes, &path).unwrap();
    let read = load_snapshot(&path).expect("round-trip");
    assert_eq!(read.projects[0].score, 60);
    assert!(read.projects[0].top_bottleneck.contains("[redacted]"));
    assert!(!read.projects[0].top_bottleneck.contains("sk-"));
    let mode = std::fs::metadata(&path).unwrap().mode() & 0o777;
    assert_eq!(mode, 0o600);
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn upgrade_framed_ingest_is_refused_before_reading_declared_body() {
    use tiny_http::{Header, Method, TestRequest};
    let raw: tiny_http::Request = TestRequest::new()
        .with_method(Method::Post)
        .with_path("/api/grading/ui-eval")
        .with_header(Header::from_bytes("Connection", "Upgrade").unwrap())
        .with_header(Header::from_bytes("Content-Length", "2").unwrap())
        .into();
    let mut request = raw;
    let (status, msg) = ingest_request(&mut request).expect_err("upgrade framed ingest refused");
    assert_eq!(status, 400, "{msg}");
    assert!(msg.contains("upgrade"), "{msg}");

    let raw: tiny_http::Request = TestRequest::new()
        .with_method(Method::Post)
        .with_path("/api/grading/ui-eval")
        .with_header(
            Header::from_bytes("Content-Length", (MAX_FILE_BYTES + 1).to_string()).unwrap(),
        )
        .into();
    let mut request = raw;
    let (status, _) = ingest_request(&mut request).expect_err("oversized ingest refused");
    assert_eq!(status, 413);
}

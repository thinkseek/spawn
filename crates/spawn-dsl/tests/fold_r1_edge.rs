#![allow(missing_docs)]

//! R2 Codex R1 regression suite for PR #449.
//!
//! Covers the fold-side R1 findings through the ambitious
//! `r1_wire_edge` protocol (camelCase wire names, three-way Option
//! presence, collision-free SQL names, nullable List parity, safe integers)
//! and the compiler rejection paths added for findings #7 and #8:
//! pure compile-time constants in `forbid_unrecorded_transition`,
//! state-dependent defaults, duplicate `when` clauses and duplicate
//! `set <field>` targets.
//!
//! The exact committed generated Rust artifact is `include!`d and compiled
//! as part of this test crate, so the codegen's borrow/Option/clone shapes
//! are proven to compile (not merely to contain marker strings).

use spawn_dsl::fold::compile_fold_spec;
use spawn_dsl::fold::safe_int::{MAX_SAFE_INTEGER, MIN_SAFE_INTEGER, is_safe_integer};

/// The shipped generated artifact for `specs/folds/r1_wire_edge.fold`.
/// Path is relative to this test file: `crates/spawn-dsl/tests/` → repo root.
mod r1_edge_generated {
    include!("../../../specs/generated/folds/r1_wire_edge.rs");
}

use r1_edge_generated::{R1WireEdgeEvent, WireBoard, WirePhase};

/// The exact user-data literal carried by `dollar_probe` in the shipped spec.
/// R3 F9: the compiler must NOT globally replace the placeholder token; the
/// literal survives verbatim on every target and forces per-body tag choice.
const DOLLAR_PROBE_LITERAL: &str = "@@SPAWN_DSL_DOLLAR_TAG@@ | $dsl_0$ | $dsl_1$ | $spawn_dsl_0$";

fn edge_spec_src() -> String {
    let root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    std::fs::read_to_string(root.join("specs/folds/r1_wire_edge.fold"))
        .expect("read specs/folds/r1_wire_edge.fold")
}

#[test]
fn safe_integer_domain_matches_javascript_and_sql_bounds() {
    assert!(is_safe_integer(MAX_SAFE_INTEGER));
    assert!(is_safe_integer(MIN_SAFE_INTEGER));
    // Millisecond timestamps around 2026 (~1.77e12) are inside the domain.
    assert!(is_safe_integer(1_780_000_000_000));
    assert!(!is_safe_integer(MAX_SAFE_INTEGER + 1));
    assert!(!is_safe_integer(MIN_SAFE_INTEGER - 1));
}

#[test]
fn generated_edge_rust_round_trips_camel_case_wire_names() {
    let raw = r#"{"kind":"workStarted","taskId":42,"workLabel":"done","altLabel":"alt","note":"n1","tags":["a","b"]}"#;
    let event: R1WireEdgeEvent =
        serde_json::from_str(raw).expect("camelCase event payload must decode");

    match &event {
        R1WireEdgeEvent::WorkStarted {
            task_id,
            work_label,
            alt_label,
            note,
            tags,
        } => {
            assert_eq!(*task_id, 42);
            assert_eq!(work_label, "done");
            assert_eq!(alt_label, &Some("alt".to_string()));
            assert_eq!(note, &Some("n1".to_string()));
            assert_eq!(tags, &vec!["a".to_string(), "b".to_string()]);
        }
        other => panic!("expected WorkStarted, got {other:?}"),
    }

    // Serialization must emit the RAW DSL spellings (camelCase), not the
    // old snake_case rename_all output.
    let value = serde_json::to_value(&event).expect("serialize event");
    assert_eq!(value["kind"], "workStarted");
    assert_eq!(value["taskId"], 42);
    assert_eq!(value["workLabel"], "done");
    assert_eq!(value["altLabel"], "alt");
    assert_eq!(value["note"], "n1");
    assert_eq!(value["tags"], serde_json::json!(["a", "b"]));

    // Enum variant wire names for the other arms.
    let retagged: R1WireEdgeEvent =
        serde_json::from_str(r#"{"kind":"retagged","tags":["x"]}"#).unwrap();
    assert_eq!(serde_json::to_value(&retagged).unwrap()["kind"], "retagged");
    let seen: R1WireEdgeEvent = serde_json::from_str(r#"{"kind":"noteSeen","note":"z"}"#).unwrap();
    assert_eq!(serde_json::to_value(&seen).unwrap()["kind"], "noteSeen");
    let relabel: R1WireEdgeEvent =
        serde_json::from_str(r#"{"kind":"relabel","newLabel":"L"}"#).unwrap();
    assert_eq!(serde_json::to_value(&relabel).unwrap()["newLabel"], "L");
    let cleared: R1WireEdgeEvent = serde_json::from_str(r#"{"kind":"clearLabel"}"#).unwrap();
    assert_eq!(
        serde_json::to_value(&cleared).unwrap()["kind"],
        "clearLabel"
    );
}

#[test]
fn optional_and_option_event_fields_map_to_rust_option_with_serde_presence() {
    // Three-way wire presence contract (R3 F10), enforced identically on all
    // three targets:
    //   * `note: String optional` (the `optional` keyword) carries
    //     `#[serde(default)]`: an ABSENT key → None; explicit null → None;
    //     a string → Some.
    //   * `altLabel: Option<String>` (required explicit Option) carries a
    //     presence-preserving `deserialize_with` and NO `#[serde(default)]`:
    //     an ABSENT key is a hard `missing field` error; explicit null → None;
    //     a string → Some. The TS validator uses `hasOwnProperty` and the SQL
    //     fold emits `payload ? 'altLabel'` guards for the same rule.
    //
    // `note: String optional`: absent key is accepted → None.
    let absent_note =
        r#"{"kind":"workStarted","taskId":1,"workLabel":"w","altLabel":null,"tags":[]}"#;
    let ev: R1WireEdgeEvent =
        serde_json::from_str(absent_note).expect("optional `note` may be absent");
    match ev {
        R1WireEdgeEvent::WorkStarted { note, .. } => assert_eq!(note, None),
        _ => panic!("wrong variant"),
    }

    let null_note = r#"{"kind":"workStarted","taskId":1,"workLabel":"w","altLabel":null,"note":null,"tags":[]}"#;
    let ev: R1WireEdgeEvent = serde_json::from_str(null_note).unwrap();
    match ev {
        R1WireEdgeEvent::WorkStarted { note, .. } => assert_eq!(note, None),
        _ => panic!("wrong variant"),
    }

    let string_note =
        r#"{"kind":"workStarted","taskId":1,"workLabel":"w","altLabel":null,"note":"q","tags":[]}"#;
    let ev: R1WireEdgeEvent = serde_json::from_str(string_note).unwrap();
    match ev {
        R1WireEdgeEvent::WorkStarted { note, .. } => assert_eq!(note, Some("q".to_string())),
        _ => panic!("wrong variant"),
    }

    // `altLabel: Option<String>` (required explicit Option): explicit null
    // decodes to None and a string decodes to Some.
    let null_alt = r#"{"kind":"workStarted","taskId":1,"workLabel":"w","altLabel":null,"tags":[]}"#;
    let ev: R1WireEdgeEvent = serde_json::from_str(null_alt).unwrap();
    match ev {
        R1WireEdgeEvent::WorkStarted { alt_label, .. } => assert_eq!(alt_label, None),
        _ => panic!("wrong variant"),
    }
    let some_alt =
        r#"{"kind":"workStarted","taskId":1,"workLabel":"w","altLabel":"alt","tags":[]}"#;
    let ev: R1WireEdgeEvent = serde_json::from_str(some_alt).unwrap();
    match ev {
        R1WireEdgeEvent::WorkStarted { alt_label, .. } => {
            assert_eq!(alt_label, Some("alt".to_string()));
        }
        _ => panic!("wrong variant"),
    }

    // R3 F10: a MISSING required explicit Option key must FAIL at the Rust
    // serde boundary (the custom helper preserves derive's required-field
    // check instead of the implicit plain-Option absent→None rule).
    let missing_alt = r#"{"kind":"workStarted","taskId":1,"workLabel":"w","note":null,"tags":[]}"#;
    let err = serde_json::from_str::<R1WireEdgeEvent>(missing_alt)
        .expect_err("missing required Option key `altLabel` must fail");
    let msg = err.to_string();
    assert!(
        msg.contains("missing field `altLabel`"),
        "expected missing-field diagnostic for altLabel, got: {msg}"
    );

    // Unknown kind and wrong integer type are rejected.
    assert!(serde_json::from_str::<R1WireEdgeEvent>(r#"{"kind":"bogus"}"#).is_err());
    assert!(
        serde_json::from_str::<R1WireEdgeEvent>(
            r#"{"kind":"workStarted","taskId":"42","workLabel":"w","altLabel":null,"tags":[]}"#
        )
        .is_err()
    );
}

#[test]
fn r3_numeric_wire_fields_enforce_safe_integer_domain_at_serde_boundary() {
    // The exact upper/lower safe-integer boundaries decode for every numeric
    // shape in the shipped protocol.
    let boundary = 9_007_199_254_740_991_i64;
    let neg_boundary = -9_007_199_254_740_991_i64;

    let ok = serde_json::from_str::<R1WireEdgeEvent>(&format!(
        r#"{{"kind":"intListProbe","nums":[{boundary},{neg_boundary}],"when_ms":{boundary},"maybe_ms":null,"maybe_count":{neg_boundary},"maybe_extra":{boundary},"stamps":[{boundary}]}}"#
    ))
    .expect("safe-integer boundaries must decode");
    match ok {
        R1WireEdgeEvent::IntListProbe {
            nums,
            when_ms,
            maybe_ms,
            maybe_count,
            maybe_extra,
            stamps,
        } => {
            assert_eq!(nums, vec![boundary, neg_boundary]);
            assert_eq!(when_ms, boundary);
            assert_eq!(maybe_ms, None);
            assert_eq!(maybe_count, Some(neg_boundary));
            assert_eq!(maybe_extra, Some(boundary));
            assert_eq!(stamps, vec![boundary]);
        }
        other => panic!("expected IntListProbe, got {other:?}"),
    }

    // One past the upper boundary is rejected for a concrete scalar.
    let too_big_scalar = r#"{"kind":"workStarted","taskId":9007199254740992,"workLabel":"w","altLabel":null,"tags":[]}"#;
    let err = serde_json::from_str::<R1WireEdgeEvent>(too_big_scalar)
        .expect_err("2^53 must be rejected by dsl_deser_safe_i64");
    assert!(err.to_string().contains("safe-integer range"), "{}", err);

    // Out-of-domain element inside a concrete List<Int>.
    let too_big_list = r#"{"kind":"intListProbe","nums":[1,9007199254740992],"when_ms":0,"maybe_ms":null,"maybe_count":null,"stamps":[]}"#;
    let err = serde_json::from_str::<R1WireEdgeEvent>(too_big_list)
        .expect_err("unsafe list element must be rejected");
    assert!(err.to_string().contains("safe-integer range"), "{}", err);

    // Out-of-domain value inside a required Option<Int>.
    let too_big_opt = r#"{"kind":"intListProbe","nums":[],"when_ms":0,"maybe_ms":9007199254740992,"maybe_count":null,"stamps":[]}"#;
    assert!(serde_json::from_str::<R1WireEdgeEvent>(too_big_opt).is_err());

    // The `optional` numeric field also range-checks when present.
    let too_big_optional = r#"{"kind":"intListProbe","nums":[],"when_ms":0,"maybe_ms":null,"maybe_count":null,"maybe_extra":-9007199254740992,"stamps":[]}"#;
    assert!(serde_json::from_str::<R1WireEdgeEvent>(too_big_optional).is_err());

    // Required explicit Option<List<Int>>: missing key fails, explicit null
    // succeeds as None, and an unsafe element fails.
    let missing_list = r#"{"kind":"optListProbe"}"#;
    let err = serde_json::from_str::<R1WireEdgeEvent>(missing_list)
        .expect_err("missing maybe_nums key must fail");
    assert!(
        err.to_string().contains("missing field `maybe_nums`"),
        "{}",
        err
    );

    let null_list = r#"{"kind":"optListProbe","maybe_nums":null}"#;
    match serde_json::from_str::<R1WireEdgeEvent>(null_list).unwrap() {
        R1WireEdgeEvent::OptListProbe { maybe_nums } => assert_eq!(maybe_nums, None),
        other => panic!("expected OptListProbe, got {other:?}"),
    }

    let unsafe_opt_list = r#"{"kind":"optListProbe","maybe_nums":[9007199254740992]}"#;
    assert!(serde_json::from_str::<R1WireEdgeEvent>(unsafe_opt_list).is_err());

    let good_opt_list = r#"{"kind":"optListProbe","maybe_nums":[1,2,3]}"#;
    match serde_json::from_str::<R1WireEdgeEvent>(good_opt_list).unwrap() {
        R1WireEdgeEvent::OptListProbe { maybe_nums } => {
            assert_eq!(maybe_nums, Some(vec![1, 2, 3]));
        }
        other => panic!("expected OptListProbe, got {other:?}"),
    }

    // prevProbe decodes its `prev` string and camelCase `taskId`.
    let prev = serde_json::from_str::<R1WireEdgeEvent>(
        r#"{"kind":"prevProbe","prev":"hello","taskId":7}"#,
    )
    .unwrap();
    match prev {
        R1WireEdgeEvent::PrevProbe { prev, task_id } => {
            assert_eq!(prev, "hello");
            assert_eq!(task_id, 7);
        }
        other => panic!("expected PrevProbe, got {other:?}"),
    }
}

#[test]
fn generated_default_board_coerces_concrete_default_into_option() {
    let board = WireBoard::default();
    // `label: Option<String> = "ready"` must become `Some("ready")`, not a
    // bare String or a None.
    assert_eq!(board.label, Some("ready".to_string()));
    assert_eq!(board.phase, WirePhase::Idle);
    assert_eq!(board.ev, None);
    assert_eq!(board.tag_list, None);
    // R3 F9: the full user literal (placeholder text + candidate tags) is
    // preserved verbatim in the generated Rust default.
    assert_eq!(board.dollar_probe, DOLLAR_PROBE_LITERAL);
    assert_eq!(board.count, 0);
    assert_eq!(board.order, 0);

    // State wire names are the raw DSL snake spellings and round-trip.
    let value = serde_json::to_value(&board).unwrap();
    assert_eq!(value["label"], "ready");
    assert_eq!(value["dollar_probe"], DOLLAR_PROBE_LITERAL);
    assert_eq!(value["ev_collision_probe"], 0);
    let back: WireBoard = serde_json::from_value(value).unwrap();
    assert_eq!(back, board);

    // The Done phase variant exists and serializes to its wire spelling.
    let done = WireBoard {
        phase: WirePhase::Done,
        ..WireBoard::default()
    };
    assert_eq!(serde_json::to_value(&done).unwrap()["phase"], "done");
}

#[test]
fn apply_work_started_runs_full_simultaneous_assignment_sequence() {
    let mut board = WireBoard::default();
    let started = R1WireEdgeEvent::WorkStarted {
        task_id: 42,
        work_label: "done".to_string(),
        alt_label: Some("alt".to_string()),
        note: Some("n1".to_string()),
        tags: vec!["a".to_string(), "b".to_string()],
    };
    board.apply(&started);

    assert_eq!(board.phase, WirePhase::Working);
    assert_eq!(board.label, Some("done".to_string()));
    assert_eq!(board.ev, Some("n1".to_string()));
    // Four distinct state columns fed from the same camelCase `taskId`.
    assert_eq!(board.count, 42);
    assert_eq!(board.p_count, 42);
    assert_eq!(board.ev_collision_probe, 42);
    assert_eq!(board.order, 42);
    assert_eq!(board.tag_list, Some(vec!["a".to_string(), "b".to_string()]));

    // The guard `state.label == "ready"` is now false; re-applying the same
    // event must be a no-op (counts stay 42, label stays "done").
    board.apply(&started);
    assert_eq!(board.count, 42);
    assert_eq!(board.label, Some("done".to_string()));
    assert_eq!(board.phase, WirePhase::Working);
}

#[test]
fn retagged_guard_uses_structural_list_equality() {
    let mut board = WireBoard::default();
    board.apply(&R1WireEdgeEvent::WorkStarted {
        task_id: 1,
        work_label: "w".to_string(),
        alt_label: None,
        note: None,
        tags: vec!["a".to_string(), "b".to_string()],
    });

    // Equal list (same elements/order) passes the guard and re-assigns.
    board.apply(&R1WireEdgeEvent::Retagged {
        tags: vec!["a".to_string(), "b".to_string()],
    });
    assert_eq!(board.tag_list, Some(vec!["a".to_string(), "b".to_string()]));

    // Different content fails the structural guard → state unchanged.
    board.apply(&R1WireEdgeEvent::Retagged {
        tags: vec!["a".to_string(), "c".to_string()],
    });
    assert_eq!(board.tag_list, Some(vec!["a".to_string(), "b".to_string()]));

    // Different length fails too.
    board.apply(&R1WireEdgeEvent::Retagged {
        tags: vec!["a".to_string()],
    });
    assert_eq!(board.tag_list, Some(vec!["a".to_string(), "b".to_string()]));

    // On a fresh board the state list is None; an empty event list is not
    // structurally equal to null (mirrors TS dslDeepEq and SQL nullif).
    let mut fresh = WireBoard::default();
    fresh.apply(&R1WireEdgeEvent::Retagged { tags: vec![] });
    assert_eq!(fresh.tag_list, None);
}

#[test]
fn note_seen_compares_optional_with_null_semantics() {
    let mut board = WireBoard::default();
    // Fresh board: state.ev is None; an absent note decodes to None and the
    // guard `event.note == state.ev` fires (None == None).
    board.apply(&R1WireEdgeEvent::NoteSeen { note: None });
    assert_eq!(board.ev, None);

    // A concrete note that differs from None does not fire.
    board.apply(&R1WireEdgeEvent::NoteSeen {
        note: Some("first".to_string()),
    });
    // Wait: the guard compares `note.clone() == self.ev`; here event note is
    // Some("first") while state.ev is None → false, so ev stays None.
    assert_eq!(board.ev, None);

    // Now drive ev to Some("n1") via workStarted.
    board.apply(&R1WireEdgeEvent::WorkStarted {
        task_id: 7,
        work_label: "w".to_string(),
        alt_label: None,
        note: Some("n1".to_string()),
        tags: vec![],
    });
    assert_eq!(board.ev, Some("n1".to_string()));

    // Matching note fires and re-assigns the same value.
    board.apply(&R1WireEdgeEvent::NoteSeen {
        note: Some("n1".to_string()),
    });
    assert_eq!(board.ev, Some("n1".to_string()));

    // Non-matching note leaves state untouched.
    board.apply(&R1WireEdgeEvent::NoteSeen {
        note: Some("other".to_string()),
    });
    assert_eq!(board.ev, Some("n1".to_string()));

    // Explicit null note against a concrete state does not match.
    board.apply(&R1WireEdgeEvent::NoteSeen { note: None });
    assert_eq!(board.ev, Some("n1".to_string()));
}

#[test]
fn relabel_uses_prev_snapshot_and_clear_label_then_fires() {
    // Fresh board: label=Some("ready"), ev=None. The relabel fold has two
    // simultaneous assignments `set label = state.ev; set ev = event.newLabel`;
    // codegen snapshots self first so label receives the OLD ev (None), not
    // the value just written to ev.
    let mut board = WireBoard::default();
    board.apply(&R1WireEdgeEvent::Relabel {
        new_label: "new".to_string(),
    });
    assert_eq!(
        board.label, None,
        "label must take the pre-assignment state.ev"
    );
    assert_eq!(board.ev, Some("new".to_string()));

    // Now `state.label == null` holds → clearLabel fires its constants.
    board.apply(&R1WireEdgeEvent::ClearLabel);
    assert_eq!(board.p_count, 99);
    assert_eq!(board.order, 7);

    // clearLabel on a board whose label is concrete does nothing. Note the
    // preceding workStarted already copied task_id=1 into p_count/order, so
    // the non-firing clearLabel must leave those at 1 (not overwrite 99/7).
    let mut other = WireBoard::default();
    other.apply(&R1WireEdgeEvent::WorkStarted {
        task_id: 1,
        work_label: "ready-ish".to_string(),
        alt_label: None,
        note: None,
        tags: vec![],
    });
    assert_eq!(other.p_count, 1);
    assert_eq!(other.order, 1);
    other.apply(&R1WireEdgeEvent::ClearLabel);
    assert_eq!(other.p_count, 1);
    assert_eq!(other.order, 1);

    // Relabel copies the current ev into label when ev is concrete.
    let mut board2 = WireBoard::default();
    board2.apply(&R1WireEdgeEvent::WorkStarted {
        task_id: 1,
        work_label: "wl".to_string(),
        alt_label: None,
        note: Some("old-ev".to_string()),
        tags: vec![],
    });
    board2.apply(&R1WireEdgeEvent::Relabel {
        new_label: "new-ev".to_string(),
    });
    assert_eq!(board2.label, Some("old-ev".to_string()));
    assert_eq!(board2.ev, Some("new-ev".to_string()));
    // label is now concrete → clearLabel must not fire; p_count/order keep
    // the taskId=1 values written by workStarted.
    board2.apply(&R1WireEdgeEvent::ClearLabel);
    assert_eq!(board2.p_count, 1);
    assert_eq!(board2.order, 1);
}

#[test]
fn prev_probe_borrow_comparison_preserves_old_required_str_and_prev_binding() {
    // F6 regression for the generated shape
    //   let _dsl_prev = self.clone();
    //   if self.optional_str.as_ref() == Some(&self.required_str) {
    //       self.prev_echo.clone_from(&_dsl_prev.required_str);
    //       self.required_str.clone_from(prev);
    //       self.task_id_mirror = *task_id;
    //   }
    // The event field named `prev` stays bound as `prev` (the snapshot gets
    // the collision-free `_dsl_prev` name), and simultaneous assignment
    // ordering captures the OLD required_str into prev_echo.
    let mut board = WireBoard::default();
    // Fresh board: optional_str=None, required_str="base" → guard false.
    board.apply(&R1WireEdgeEvent::PrevProbe {
        prev: "new-prev".to_string(),
        task_id: 7,
    });
    assert_eq!(board.optional_str, None);
    assert_eq!(board.required_str, "base");
    assert_eq!(board.prev_echo, "");
    assert_eq!(board.task_id_mirror, 0);

    // Align the Option state with the concrete state value, then fire.
    board.optional_str = Some("base".to_string());
    board.apply(&R1WireEdgeEvent::PrevProbe {
        prev: "new-prev".to_string(),
        task_id: 7,
    });
    assert_eq!(
        board.prev_echo, "base",
        "prev_echo must capture the pre-assignment required_str via snapshot"
    );
    assert_eq!(board.required_str, "new-prev");
    assert_eq!(board.task_id_mirror, 7);
    // optional_str still holds the old aligned value "base", so the guard
    // (`optional_str == required_str`) is now false; re-applying must no-op.
    board.apply(&R1WireEdgeEvent::PrevProbe {
        prev: "again".to_string(),
        task_id: 8,
    });
    assert_eq!(board.prev_echo, "base");
    assert_eq!(board.required_str, "new-prev");
    assert_eq!(board.task_id_mirror, 7);

    // Re-align to the NEW required_str and fire a third event: the snapshot
    // must carry "new-prev" into prev_echo while required_str takes "third".
    board.optional_str = Some("new-prev".to_string());
    board.apply(&R1WireEdgeEvent::PrevProbe {
        prev: "third".to_string(),
        task_id: 9,
    });
    assert_eq!(board.prev_echo, "new-prev");
    assert_eq!(board.required_str, "third");
    assert_eq!(board.task_id_mirror, 9);
}

#[test]
fn int_list_and_opt_list_probe_apply_mirrors_all_numeric_shapes() {
    let mut board = WireBoard::default();
    board.apply(&R1WireEdgeEvent::IntListProbe {
        nums: vec![1, 2, 3],
        when_ms: 1_780_000_000_000,
        maybe_ms: Some(123),
        maybe_count: Some(-5),
        maybe_extra: Some(42),
        stamps: vec![10, 20],
    });
    assert_eq!(board.last_ms, 1_780_000_000_000);
    assert_eq!(board.maybe_ms_state, Some(123));
    assert_eq!(board.opt_count, Some(-5));
    assert_eq!(board.stamp_list, Some(vec![10, 20]));
    assert_eq!(board.num_list, Some(vec![1, 2, 3]));

    // Explicit null Option scalars clear the state mirrors.
    board.apply(&R1WireEdgeEvent::IntListProbe {
        nums: vec![],
        when_ms: 0,
        maybe_ms: None,
        maybe_count: None,
        maybe_extra: None,
        stamps: vec![],
    });
    assert_eq!(board.maybe_ms_state, None);
    assert_eq!(board.opt_count, None);
    assert_eq!(board.stamp_list, Some(vec![]));
    assert_eq!(board.num_list, Some(vec![]));

    // optListProbe mirrors the required Option<List<Int>>, including null.
    board.apply(&R1WireEdgeEvent::OptListProbe {
        maybe_nums: Some(vec![7, 8, 9]),
    });
    assert_eq!(board.num_list, Some(vec![7, 8, 9]));
    board.apply(&R1WireEdgeEvent::OptListProbe { maybe_nums: None });
    assert_eq!(board.num_list, None);
}

#[test]
#[allow(clippy::too_many_lines)] // one marker block per R3 finding family
fn edge_spec_codegen_markers_cover_sql_ts_r1_fixes() {
    let src = edge_spec_src();
    let compiled = compile_fold_spec(&src).expect("r1_wire_edge.fold compiles");
    let sql = &compiled.sql;
    let ts = &compiled.typescript;
    let rust = &compiled.rust;

    // ---- F9: per-body dollar-tag selection, no global placeholder replace ----
    // The enum DO block and the safe-helper functions each assemble bodies
    // without user dollar literals and therefore keep the first candidate
    // `$dsl_0$`. The fold function body contains the user literal with
    // `$dsl_0$`/`$dsl_1$`, so its wrapper must select `$dsl_2$`.
    assert!(
        sql.starts_with("-- Generated by spawn-dsl FoldSpec"),
        "SQL header"
    );
    assert!(sql.contains("do $dsl_0$"), "enum DO block tag:\n{sql}");
    assert!(
        sql.contains("as $dsl_0$"),
        "safe-helper function tag:\n{sql}"
    );
    assert!(
        sql.contains("as $dsl_2$"),
        "fold body must select $dsl_2$:\n{sql}"
    );
    assert!(
        sql.contains("$dsl_2$;\ncreate or replace view"),
        "fold closing tag:\n{sql}"
    );
    // The placeholder text survives exactly once, as user data inside the
    // E-string default — never as a codegen substitution token.
    assert_eq!(
        sql.matches("@@SPAWN_DSL_DOLLAR_TAG@@").count(),
        1,
        "placeholder must appear exactly once (the user literal):\n{sql}"
    );
    assert!(
        sql.contains("E'@@SPAWN_DSL_DOLLAR_TAG@@ | $dsl_0$ | $dsl_1$ | $spawn_dsl_0$'"),
        "raw dollar literal preserved in SQL default:\n{sql}"
    );
    assert!(!sql.contains("$$"), "no generic $$ tags may remain:\n{sql}");
    assert!(
        !sql.contains("$spawn_dsl_1$"),
        "old global tag scheme gone:\n{sql}"
    );

    // ---- F8: raw DSL spelling as quoted SQL columns; deterministic _pN ----
    assert!(
        sql.contains("    \"taskIdMirror\" bigint,"),
        "raw camelCase column:\n{sql}"
    );
    assert!(
        sql.contains("    \"order\" bigint"),
        "reserved word quoted:\n{sql}"
    );
    assert!(sql.contains("\"order\" := (0)::bigint;"));
    assert!(sql.contains("\"taskIdMirror\" := (0)::bigint;"));
    // Index map follows state declaration order: taskIdMirror is field #9 →
    // `_p9`; required_str is #11 → `_p11`.
    assert!(sql.contains("    _p9 bigint;"));
    assert!(sql.contains("    _p11 text;"));
    assert!(
        sql.contains("    _ev record;"),
        "loop var disambiguated from state `ev`:\n{sql}"
    );
    assert!(sql.contains("for _ev in select e.kind as kind, e.payload as payload"));
    assert!(sql.contains("_p9 := \"taskIdMirror\";"));
    assert!(sql.contains("_p11 := required_str;"));
    assert!(sql.contains(
        "\"order\" := r1_wire_edge_dsl_safe_i64((_ev.payload ->> E'taskId')::bigint, E'taskId');"
    ));

    // Raw wire keys in event routing and extraction.
    assert!(sql.contains("if _ev.kind = E'workStarted' then"));
    assert!(sql.contains("(_ev.payload ->> E'workLabel')::text"));
    assert!(sql.contains("(_ev.payload ->> E'taskId')::bigint"));

    // ---- F10 SQL: presence guards for required explicit Option fields ----
    assert!(
        sql.contains("if not (_ev.payload ? E'altLabel') then"),
        "altLabel presence guard:\n{sql}"
    );
    assert!(
        sql.contains(
            "raise exception 'DSL event workStarted requires payload key \"altLabel\" \
                      (an explicit null is allowed)' using errcode = '22023';"
        ),
        "altLabel guard diagnostic:\n{sql}"
    );
    assert!(sql.contains("if not (_ev.payload ? E'maybe_ms') then"));
    assert!(sql.contains("if not (_ev.payload ? E'maybe_count') then"));
    assert!(sql.contains("if not (_ev.payload ? E'maybe_nums') then"));

    // ---- F10 SQL: safe-integer helpers and wrappers ----
    assert!(sql.contains(
        "create or replace function r1_wire_edge_dsl_safe_i64(v bigint, field_name text)"
    ));
    assert!(sql.contains(
        "create or replace function r1_wire_edge_dsl_safe_int_list(v jsonb, field_name text)"
    ));
    assert!(sql.contains("v < -9007199254740991 or v > 9007199254740991"));
    assert!(sql.contains("raise exception 'DSL safe-integer check failed for field %"));
    // Numeric lists (stamps/nums) and the required Option<List<Int>> all go
    // through the jsonb element checker; the String list `tags` does not.
    assert!(sql.contains(
        "r1_wire_edge_dsl_safe_int_list(nullif((_ev.payload -> E'stamps'), E'null'::jsonb), \
         E'stamps')"
    ));
    assert!(sql.contains(
        "r1_wire_edge_dsl_safe_int_list(nullif((_ev.payload -> E'nums'), E'null'::jsonb), E'nums')"
    ));
    assert!(sql.contains(
        "r1_wire_edge_dsl_safe_int_list(nullif((_ev.payload -> E'maybe_nums'), E'null'::jsonb), \
         E'maybe_nums')"
    ));
    assert!(
        sql.contains("r1_wire_edge_dsl_safe_i64((_ev.payload ->> E'when_ms')::bigint, E'when_ms')")
    );
    assert!(
        sql.contains(
            "r1_wire_edge_dsl_safe_i64((_ev.payload ->> E'maybe_ms')::bigint, E'maybe_ms')"
        )
    );
    // The String list extraction stays a plain nullif (no numeric helper).
    assert!(
        sql.contains("tag_list := nullif((_ev.payload -> E'tags'), E'null'::jsonb);"),
        "String list must not be wrapped by the safe-int helper:\n{sql}"
    );
    assert!(
        !sql.contains("dsl_safe_int_list(nullif((_ev.payload -> E'tags')"),
        "String list must not be int-checked:\n{sql}"
    );

    // ---- F6 SQL: borrow-free NULL-safe comparison + snapshot reads ----
    assert!(sql.contains("if (optional_str is not distinct from required_str) then"));
    assert!(sql.contains("prev_echo := _p11;"));
    assert!(sql.contains("required_str := (_ev.payload ->> E'prev')::text;"));

    // List extraction normalizes JSON null to SQL NULL; comparisons are
    // NULL-safe.
    assert!(sql.contains("tag_list := nullif((_ev.payload -> E'tags'), E'null'::jsonb);"));
    assert!(sql.contains("is not distinct from tag_list"));
    assert!(sql.contains("label is not distinct from null"));

    // ---- TS: deep equality, presence, safe integers, null coalescing ----
    assert!(ts.contains("export function dslDeepEq(a: unknown, b: unknown): boolean"));
    assert!(ts.contains("Object.prototype.hasOwnProperty.call(rec, \"altLabel\")"));
    assert!(ts.contains("Object.prototype.hasOwnProperty.call(rec, \"maybe_nums\")"));
    assert!(ts.contains("Number.isSafeInteger(rec.taskId)"));
    assert!(ts.contains("Number.isSafeInteger(rec.maybe_extra)"));
    assert!(ts.contains("event.note ?? null"));
    assert!(ts.contains("dslDeepEq(event.tags, state.tag_list)"));
    // The optional field keeps the `?` marker; required Options do not.
    assert!(ts.contains("altLabel: string | null;"));
    assert!(ts.contains("note?: string | null;"));
    assert!(ts.contains("maybe_extra?: number | null;"));
    // Last field of the last union variant: followed by ` }` before the `;`
    // that closes the union type alias.
    assert!(ts.contains("maybe_nums: Array<number> | null }"));
    // F9 literal preserved in the TS default.
    assert!(ts.contains(&format!("dollar_probe: \"{DOLLAR_PROBE_LITERAL}\",")));

    // ---- Rust: raw renames replace rename_all ----
    assert!(rust.contains("#[serde(rename = \"workStarted\")]"));
    assert!(rust.contains("#[serde(rename = \"taskId\")]"));
    assert!(rust.contains("#[serde(rename = \"altLabel\")]"));
    assert!(rust.contains("#[serde(rename = \"taskIdMirror\")]"));
    assert!(!rust.contains("rename_all = \"snake_case\""));

    // ---- F10 Rust: the five helper shapes are emitted and attached ----
    assert!(rust.contains("use serde::de::Error as _;"));
    for helper in [
        "fn dsl_deser_required_option",
        "fn dsl_deser_safe_i64",
        "fn dsl_deser_safe_opt_i64",
        "fn dsl_deser_safe_vec_i64",
        "fn dsl_deser_safe_opt_vec_i64",
    ] {
        assert!(rust.contains(helper), "missing helper {helper}:\n{rust}");
    }
    assert!(rust.contains(
        "#[serde(deserialize_with = \"dsl_deser_required_option\")]\n        alt_label: Option<String>,"
    ));
    assert!(
        rust.contains("#[serde(deserialize_with = \"dsl_deser_safe_i64\")]\n        task_id: i64,")
    );
    assert!(rust.contains(
        "#[serde(deserialize_with = \"dsl_deser_safe_opt_i64\")]\n        maybe_extra: Option<i64>,"
    ));
    assert!(rust.contains("#[serde(default)]\n        note: Option<String>,"));
    // State-side numeric fields also get the safe helpers.
    assert!(rust.contains(
        "#[serde(deserialize_with = \"dsl_deser_safe_opt_vec_i64\")]\n    pub num_list: Option<Vec<i64>>,"
    ));

    // ---- F6 Rust: pure-borrow pair comparisons and snapshot naming ----
    assert!(
        rust.contains("let _dsl_prev = self.clone();"),
        "per-arm snapshot allocated:\n{rust}"
    );
    assert!(
        rust.contains("if self.optional_str.as_ref() == Some(&self.required_str) {"),
        "Option-vs-concrete state comparison must use pure borrows:\n{rust}"
    );
    assert!(
        rust.contains("self.prev_echo.clone_from(&_dsl_prev.required_str);"),
        "snapshot cross-field clone_from:\n{rust}"
    );
    assert!(rust.contains("self.required_str.clone_from(prev);"));
    assert!(
        rust.contains("if Some(tags) == self.tag_list.as_ref() {"),
        "Option<Vec> vs Vec pair renderer orientation:\n{rust}"
    );
    assert!(
        rust.contains("if self.label.as_deref() == Some(\"ready\") {"),
        "Option<String> vs string literal uses as_deref:\n{rust}"
    );
    assert!(
        rust.contains("#[allow(clippy::used_underscore_binding, clippy::too_many_lines)]"),
        "generated apply carries the clippy allow header:\n{rust}"
    );

    // ---- Still-valid R2 shapes and negative markers ----
    assert!(
        rust.contains("self.ev.clone_from(note);"),
        "optional event Option passthrough must use clone_from:\n{rust}"
    );
    assert!(
        rust.contains("self.label.clone_from(&_dsl_prev.ev);"),
        "simultaneous prev-snapshot assignment must use clone_from:\n{rust}"
    );
    assert!(
        rust.contains("if self.label.is_none() {"),
        "null Option guard must render is_none:\n{rust}"
    );
    assert!(
        !rust.contains("None::<String>"),
        "turbofish null comparison gone:\n{rust}"
    );
    assert!(!rust.contains("self.ev = note.clone();"));
    assert!(!rust.contains("self.label = prev.ev.clone();"));
    // The event field `prev` is still bound by its raw name (not renamed to
    // the snapshot), and no stale `_dsl_prev_ev` snapshot name remains.
    assert!(rust.contains("R1WireEdgeEvent::PrevProbe { prev, task_id } => {"));
    assert!(!rust.contains("_dsl_prev_ev"));
}

#[test]
fn f7_rejects_nested_option_types_and_optional_option_combo() {
    let nested_state = r"
protocol NestedOptStateR3 version 1 {
    event e { }
    state S { x: Option<Option<String>> = null; }
    fold on e { }
}
";
    let err = compile_fold_spec(nested_state).expect_err("Option<Option<T>> state must fail");
    assert!(
        err.to_string().contains("nested `Option<Option<T>>`"),
        "{}",
        err
    );

    let nested_event = r"
protocol NestedOptEventR3 version 1 {
    event e { x: Option<Option<Int>>; }
    state S { n: Int = 0; }
    fold on e { set n = 0; }
}
";
    let err = compile_fold_spec(nested_event).expect_err("Option<Option<T>> event must fail");
    assert!(
        err.to_string().contains("nested `Option<Option<T>>`"),
        "{}",
        err
    );

    let optional_combo = r"
protocol OptionalComboR3 version 1 {
    event e { x: Option<String> optional; }
    state S { n: Int = 0; }
    fold on e { set n = 0; }
}
";
    let err =
        compile_fold_spec(optional_combo).expect_err("`optional` + explicit Option<T> must fail");
    let msg = err.to_string();
    assert!(
        msg.contains("combines `optional` with an explicit `Option<T>`"),
        "got: {msg}"
    );

    // A single Option layer and the `optional` keyword on a concrete type
    // remain accepted.
    let ok = r"
protocol SingleOptR3 version 1 {
    event e { a: Option<String>; b: Int optional; }
    state S { x: Option<String> = null; n: Int = 0; }
    fold on e { set n = 0; }
}
";
    compile_fold_spec(ok).expect("single Option layer and optional concrete field pass");
}

#[test]
fn f8_rejects_normalized_rust_identifier_collisions() {
    // State fields `taskId` and `task_id` both normalize to `task_id`.
    let state_collision = r"
protocol StateIdentCollisionR3 version 1 {
    event e { }
    state S { taskId: Int = 0; task_id: Int = 0; }
    fold on e { }
}
";
    let err = compile_fold_spec(state_collision).expect_err("state ident collision must fail");
    let msg = err.to_string();
    assert!(msg.contains("state field `task_id`"), "got: {msg}");
    assert!(
        msg.contains("collides with an earlier state field"),
        "got: {msg}"
    );

    // Event names `taskUpdated` and `task_updated` both become variant
    // `TaskUpdated`.
    let event_variant_collision = r"
protocol EventVariantCollisionR3 version 1 {
    event taskUpdated { x: Int; }
    event task_updated { x: Int; }
    state S { n: Int = 0; }
    fold on taskUpdated { set n = x; }
    fold on task_updated { set n = x; }
}
";
    let err =
        compile_fold_spec(event_variant_collision).expect_err("event variant collision must fail");
    let msg = err.to_string();
    assert!(msg.contains("event `task_updated`"), "got: {msg}");
    assert!(
        msg.contains("normalizes to Rust enum variant `TaskUpdated`"),
        "got: {msg}"
    );

    // Enum variants `FooBar` and `Foo_Bar` both PascalCase to `FooBar`.
    let enum_variant_collision = r"
protocol EnumVariantCollisionR3 version 1 {
    enum E { FooBar, Foo_Bar }
    event e { }
    state S { phase: E = E.FooBar; }
    fold on e { }
}
";
    let err =
        compile_fold_spec(enum_variant_collision).expect_err("enum variant collision must fail");
    let msg = err.to_string();
    assert!(msg.contains("enum `E` variants `Foo_Bar`"), "got: {msg}");
    assert!(
        msg.contains("normalize to the same Rust variant `FooBar`"),
        "got: {msg}"
    );

    // Two fields in one event normalizing to the same Rust ident.
    let event_field_collision = r"
protocol EventFieldCollisionR3 version 1 {
    event e { taskId: Int; task_id: Int; }
    state S { n: Int = 0; }
    fold on e { set n = taskId; }
}
";
    let err =
        compile_fold_spec(event_field_collision).expect_err("event field collision must fail");
    assert!(err.to_string().contains("field `task_id`"), "{}", err);
}

#[test]
fn f9_inline_dollar_literal_forces_tag_shift_and_survives_verbatim() {
    let src = r#"
protocol DollarInlineR3 version 1 {
    event ping { }
    state Board {
        probe: String = "@@SPAWN_DSL_DOLLAR_TAG@@ | $dsl_0$";
        n: Int = 0;
    }
    fold on ping { set n = 1; }
}
"#;
    let compiled = compile_fold_spec(src).expect("dollar literal spec compiles");
    let sql = &compiled.sql;
    // The fold body contains `$dsl_0$` in the default literal, so the first
    // free tag is `$dsl_1$`.
    assert!(
        sql.contains("as $dsl_1$"),
        "expected $dsl_1$ wrapper:\n{sql}"
    );
    assert!(
        sql.contains("$dsl_1$;\ncreate or replace view"),
        "closing tag:\n{sql}"
    );
    assert_eq!(sql.matches("@@SPAWN_DSL_DOLLAR_TAG@@").count(), 1);
    assert!(
        sql.contains("E'@@SPAWN_DSL_DOLLAR_TAG@@ | $dsl_0$'"),
        "literal verbatim:\n{sql}"
    );
    // The generated Rust/TS defaults carry the same raw text.
    assert!(
        compiled
            .rust
            .contains("\"@@SPAWN_DSL_DOLLAR_TAG@@ | $dsl_0$\".to_string()")
    );
    assert!(
        compiled
            .typescript
            .contains("probe: \"@@SPAWN_DSL_DOLLAR_TAG@@ | $dsl_0$\",")
    );
}

#[test]
fn duplicate_when_clause_is_rejected_at_second_span() {
    let src = r"
protocol DupWhenR1 version 1 {
    event e { x: Int; }
    state S { n: Int = 0; }
    fold on e {
        when n == 0;
        when n == 1;
        set n = event.x;
    }
}
";
    let err = compile_fold_spec(src).expect_err("two when clauses must fail");
    let msg = err.to_string();
    assert!(
        msg.contains("duplicate `when` clause in fold block"),
        "got: {msg}"
    );
}

#[test]
fn duplicate_set_target_is_rejected_at_duplicate_field_span() {
    let src = r"
protocol DupSetR1 version 1 {
    event e { x: Int; }
    state S { n: Int = 0; }
    fold on e {
        set n = event.x;
        set n = 5;
    }
}
";
    let err = compile_fold_spec(src).expect_err("two sets of the same field must fail");
    let msg = err.to_string();
    assert!(
        msg.contains("duplicate `set n` target in fold block"),
        "got: {msg}"
    );
}

#[test]
fn state_dependent_default_is_rejected() {
    let src = r"
protocol StateDefaultR1 version 1 {
    event e { }
    state S {
        n: Int = 0;
        other: Int = state.n;
    }
    fold on e { set n = 1; }
}
";
    let err = compile_fold_spec(src).expect_err("state.* default must be rejected");
    let msg = err.to_string();
    assert!(
        msg.contains("state field `other` default must be a compile-time constant"),
        "got: {msg}"
    );
    assert!(msg.contains("`state.*` reads a mutable"), "got: {msg}");
}

#[test]
fn invariant_forbidden_value_must_be_pure_constant() {
    // Finding #7: `phase == state.other` makes the forbidden target itself
    // mutable and must be rejected.
    let src = r"
protocol ImpureInvariantR1 version 1 {
    enum Phase { Idle, Working }
    event start { }
    event land { }
    state S {
        phase: Phase = Phase.Idle;
        other: Phase = Phase.Idle;
    }
    fold on start { set phase = Phase.Working; }
    fold on land { set phase = Phase.Idle; }
    invariant no_dynamic_forbidden {
        forbid_unrecorded_transition phase == state.other without land;
    }
}
";
    let err = compile_fold_spec(src).expect_err("state.* forbidden value must fail");
    let msg = err.to_string();
    assert!(
        msg.contains(
            "invariant `no_dynamic_forbidden` forbidden value must be a compile-time constant"
        ),
        "got: {msg}"
    );
    assert!(msg.contains("`state.*` reads a mutable"), "got: {msg}");

    // A pure binary constant (Enum.Variant compared via arithmetic-free
    // composition of literals) remains accepted by the purity gate; the
    // causal proof then handles the disjoint writes.
    let pure = r"
protocol PureInvariantR1 version 1 {
    enum Phase { Idle, Working, Done }
    event start { }
    event land { }
    state S { phase: Phase = Phase.Idle; }
    fold on start { set phase = Phase.Working; }
    fold on land { set phase = Phase.Done; }
    invariant no_phantom_done {
        forbid_unrecorded_transition phase == Phase.Done without land;
    }
}
";
    // The land fold itself writes Phase.Done and IS the required event, so
    // the causal proof accepts it; start writes Working (disjoint).
    compile_fold_spec(pure).expect("pure enum forbidden value with recording fold passes");
}

#[test]
fn integer_literals_outside_safe_domain_are_rejected_cleanly() {
    // 2^53 fits i64 but violates the shared JS-safe domain.
    let too_big_safe = r"
protocol BigIntR1 version 1 {
    event e { x: Int; }
    state S { n: Int = 0; }
    fold on e { set n = 9007199254740992; }
}
";
    let err = compile_fold_spec(too_big_safe).expect_err("2^53 must be rejected");
    let msg = err.to_string();
    assert!(
        msg.contains("outside the shared safe-integer range"),
        "got: {msg}"
    );
    assert!(msg.contains("9007199254740992"), "got: {msg}");

    // i64::MAX+1 cannot even parse as i64; the lexer rejects it cleanly
    // (no panic, no truncation).
    let overflow_i64 = r"
protocol OverflowR1 version 1 {
    event e { x: Int; }
    state S { n: Int = 0; }
    fold on e { set n = 9223372036854775808; }
}
";
    let err = compile_fold_spec(overflow_i64).expect_err("i64 overflow literal must fail");
    let msg = err.to_string();
    assert!(
        msg.contains("integer literal"),
        "expected an integer-literal diagnostic, got: {msg}"
    );

    // The upper boundary itself (2^53-1) is accepted as a state default.
    let boundary = r"
protocol BoundaryR1 version 1 {
    event e { }
    state S { n: Int = 9007199254740991; }
    fold on e { set n = 0; }
}
";
    let compiled = compile_fold_spec(boundary).expect("2^53-1 is within the safe domain");
    assert!(compiled.rust.contains("n: i64"));
}

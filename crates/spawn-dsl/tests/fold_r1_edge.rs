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
        .expect_err("2^53 must be rejected by dsl_deser_safe_integer_i64");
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
#[allow(clippy::too_many_lines)] // one marker block per R4 validation family
fn edge_spec_codegen_markers_cover_sql_ts_r4_scheme() {
    let src = edge_spec_src();
    let compiled = compile_fold_spec(&src).expect("r1_wire_edge.fold compiles");
    let sql = &compiled.sql;
    let ts = &compiled.typescript;
    let rust = &compiled.rust;

    // ---- F9/R4: per-body dollar-tag selection, no global placeholder replace ----
    // The enum DO block and the chk functions assemble bodies without user
    // dollar literals and therefore keep the first candidate `$dsl_0$`. The
    // fold function body contains the user literal with `$dsl_0$`/`$dsl_1$`,
    // so its wrapper must select `$dsl_2$`.
    assert!(
        sql.starts_with("-- Generated by spawn-dsl FoldSpec"),
        "SQL header"
    );
    assert!(sql.contains("do $dsl_0$"), "enum DO block tag:\n{sql}");
    assert!(sql.contains("as $dsl_0$"), "chk-function tag:\n{sql}");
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

    // ---- F5/F6: raw DSL spelling as quoted SQL columns; indexed _e0/_pN ----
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
    // R4 F6: the loop record uses the indexed collision-free allocator name
    // `_e0` (the old hard-coded `_ev` is gone; a raw state column named `ev`
    // is quoted separately as an OUT column).
    assert!(
        sql.contains("    _e0 record;"),
        "indexed loop record:\n{sql}"
    );
    assert!(sql.contains("for _e0 in select e.kind as kind, e.payload as payload"));
    assert!(sql.contains("_p9 := \"taskIdMirror\";"));
    assert!(sql.contains("_p11 := required_str;"));
    // Assignment extraction for integer/timestamp leaves now goes through the
    // R5 numeric-first NULL-preserving CASE: integral float spellings
    // (`1.0`/`1e2`) cast via `numeric` to bigint instead of the text
    // `->> ... ::bigint` path which raised 22P02 on `1.0`. The recursive
    // chk call (below) still owns range/type validation.
    assert!(
        sql.contains("\"order\" := (case when (_e0.payload -> E'taskId') is null"),
        "order extraction uses the NULL-preserving numeric CASE:\n{sql}"
    );
    assert!(
        sql.contains("else ((_e0.payload -> E'taskId')::numeric)::bigint end)"),
        "taskId numeric-first integral-float cast:\n{sql}"
    );
    assert!(
        sql.contains("jsonb_typeof((_e0.payload -> E'taskId')) = 'null'"),
        "CASE must distinguish SQL NULL (missing key) from jsonb null:\n{sql}"
    );

    // Raw wire keys in event routing and extraction.
    assert!(sql.contains("if _e0.kind = E'workStarted' then"));
    assert!(sql.contains("(_e0.payload ->> E'workLabel')::text"));
    // R5 F3: every replay row passes the top-of-loop object guard BEFORE kind
    // dispatch, so array/jsonb-null/scalar payloads raise 22023 even for
    // zero-field or optional-only events (clearLabel/noteSeen).
    assert!(
        sql.contains("if jsonb_typeof(_e0.payload) is distinct from 'object' then"),
        "R5 top-of-loop object guard:\n{sql}"
    );
    assert!(
        sql.contains(
            "raise exception 'DSL event payload for kind % must be a JSON object', _e0.kind using errcode = '22023';"
        ),
        "R5 object guard diagnostic with SQLSTATE 22023:\n{sql}"
    );

    // ---- F10/R4 SQL: presence guards for required explicit Option fields ----
    assert!(
        sql.contains("if not (_e0.payload ? E'altLabel') then"),
        "altLabel presence guard:\n{sql}"
    );
    assert!(
        sql.contains("raise exception 'DSL event workStarted requires payload key \"altLabel\" (an explicit null is allowed)' using errcode = '22023';"),
        "altLabel guard diagnostic:\n{sql}"
    );
    assert!(sql.contains("if not (_e0.payload ? E'maybe_ms') then"));
    assert!(sql.contains("if not (_e0.payload ? E'maybe_count') then"));
    assert!(sql.contains("if not (_e0.payload ? E'maybe_nums') then"));
    // R4: the new unfoldedProbe's required explicit `maybe` also gets a guard.
    assert!(sql.contains("if not (_e0.payload ? E'maybe') then"));

    // ---- R4 F3/F4 SQL: ShapeTable-driven recursive dsl_chk_tN validators ----
    // One validator per interned shape, with SQLSTATE 22023 on every failure.
    assert!(
        sql.contains(
            "create or replace function r1_wire_edge_dsl_chk_t0(v jsonb, field_name text)"
        ),
        "int leaf checker:\n{sql}"
    );
    assert!(
        sql.contains("n := (v #>> '{}')::numeric;"),
        "integer cast through numeric before bigint:\n{sql}"
    );
    assert!(
        sql.contains("if n <> trunc(n) or n < -9007199254740991 or n > 9007199254740991 then"),
        "safe-integer domain check:\n{sql}"
    );
    assert!(sql.contains("DSL shape check failed for field %"));
    assert!(sql.contains("using errcode = '22023'"));
    // Nested recursive shapes: List<List<Int>> (t10 → t4 → t0),
    // List<Option<Int>> (t11 → t7 → t0), List<WirePhase> (t13 → t12).
    assert!(
        sql.contains(
            "create or replace function r1_wire_edge_dsl_chk_t10(v jsonb, field_name text)"
        )
    );
    assert!(
        sql.contains(
            "create or replace function r1_wire_edge_dsl_chk_t11(v jsonb, field_name text)"
        )
    );
    assert!(
        sql.contains(
            "create or replace function r1_wire_edge_dsl_chk_t13(v jsonb, field_name text)"
        )
    );
    assert!(sql.contains("for elem in select jsonb_array_elements(v) loop"));
    assert!(sql.contains("field_name || '[]'"));
    assert!(
        sql.contains("(v #>> '{}') not in (E'idle', E'working', E'done')"),
        "enum label allow-list:\n{sql}"
    );
    // Validation is UNCONDITIONAL per event/field, including events with no
    // fold rule (keywordProbe/nestedProbe/unfoldedProbe) and fields that no
    // assignment reads.
    assert!(
        sql.contains("perform r1_wire_edge_dsl_chk_t0((_e0.payload -> E'taskId'), E'taskId');"),
        "workStarted taskId validated before fold:\n{sql}"
    );
    assert!(
        sql.contains("perform r1_wire_edge_dsl_chk_t0((_e0.payload -> E'self'), E'self');"),
        "keywordProbe.self validated with raw key:\n{sql}"
    );
    assert!(
        sql.contains("perform r1_wire_edge_dsl_chk_t1((_e0.payload -> E'gen'), E'gen');"),
        "keywordProbe.gen validated:\n{sql}"
    );
    assert!(
        sql.contains("perform r1_wire_edge_dsl_chk_t10((_e0.payload -> E'grid'), E'grid');"),
        "nestedProbe.grid recursively validated:\n{sql}"
    );
    assert!(
        sql.contains(
            "perform r1_wire_edge_dsl_chk_t11((_e0.payload -> E'opt_elems'), E'opt_elems');"
        ),
        "nestedProbe.opt_elems recursively validated:\n{sql}"
    );
    assert!(
        sql.contains("perform r1_wire_edge_dsl_chk_t13((_e0.payload -> E'phases'), E'phases');"),
        "nestedProbe.phases enum list validated:\n{sql}"
    );
    assert!(
        sql.contains("perform r1_wire_edge_dsl_chk_t0((_e0.payload -> E'task_id'), E'task_id');"),
        "unfoldedProbe.task_id validated despite no fold:\n{sql}"
    );
    // R4 F3: the replay chain ends with a fail-closed unknown-kind else that
    // mirrors the Rust serde tagged-enum rejection and the TS default-false.
    assert!(
        sql.contains("else\n            raise exception 'DSL event kind % is not declared in protocol r1_wire_edge'"),
        "unknown-kind else branch:\n{sql}"
    );
    // The old shallow safe-helper scheme is fully gone.
    assert!(
        !sql.contains("dsl_safe_i64"),
        "old SQL safe helper removed:\n{sql}"
    );
    assert!(
        !sql.contains("dsl_safe_int_list"),
        "old SQL list helper removed:\n{sql}"
    );

    // ---- F6 SQL: borrow-free NULL-safe comparison + snapshot reads ----
    assert!(sql.contains("if (optional_str is not distinct from required_str) then"));
    assert!(sql.contains("prev_echo := _p11;"));
    assert!(sql.contains("required_str := (_e0.payload ->> E'prev')::text;"));

    // List extraction normalizes JSON null to SQL NULL; comparisons are
    // NULL-safe. Note: plain `List<T>` null ELEMENTS are rejected by the chk
    // functions; the nullif here only normalizes an explicit JSON null for the
    // whole list value on nullable/Option shapes.
    assert!(sql.contains("tag_list := nullif((_e0.payload -> E'tags'), E'null'::jsonb);"));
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
    // R4: the union's last variant is now unfoldedProbe (was optListProbe).
    assert!(
        ts.contains("| { kind: \"unfoldedProbe\"; task_id: number; grid: Array<Array<number>>; maybe: number | null };"),
        "new union tail:\n{ts}"
    );
    // R4 TS recursive guards for the new probes and the fail-closed default.
    assert!(ts.contains("kind: \"keywordProbe\"; self: number; gen: string"));
    assert!(ts.contains("typeof rec.self === \"number\" && Number.isInteger(rec.self) && Number.isSafeInteger(rec.self)"));
    assert!(ts.contains("rec.grid.every((item) => Array.isArray(item) && item.every((item) => typeof item === \"number\""));
    assert!(ts.contains("rec.opt_elems.every((item) => (item === null || item === undefined"));
    assert!(ts.contains(
        "rec.phases.every((item) => typeof item === \"string\" && WIRE_PHASE_VALUES.includes(item))"
    ));
    assert!(ts.contains("default:\n      return false;"));
    // F9 literal preserved in the TS default.
    assert!(ts.contains(&format!("dollar_probe: \"{DOLLAR_PROBE_LITERAL}\",")));

    // ---- Rust: raw renames replace rename_all ----
    assert!(rust.contains("#[serde(rename = \"workStarted\")]"));
    assert!(rust.contains("#[serde(rename = \"taskId\")]"));
    assert!(rust.contains("#[serde(rename = \"altLabel\")]"));
    assert!(rust.contains("#[serde(rename = \"taskIdMirror\")]"));
    assert!(!rust.contains("rename_all = \"snake_case\""));

    // ---- R4 F4/F6 Rust: ShapeTable checkers + concrete serde wrappers ----
    // The Error trait import is now unconditional (every artifact has wrappers).
    assert!(rust.contains("use serde::de::Error as _;"));
    assert!(
        rust.contains("fn dsl_check_t0(value: i64) -> Result<(), String> {"),
        "typed int checker:\n{rust}"
    );
    assert!(
        rust.contains("(-9_007_199_254_740_991..=9_007_199_254_740_991).contains(&value)"),
        "Rust safe-integer domain:\n{rust}"
    );
    assert!(rust.contains("fn dsl_check_t10(value: &Vec<Vec<i64>>) -> Result<(), String> {"));
    assert!(rust.contains("fn dsl_check_t11(value: &Vec<Option<i64>>) -> Result<(), String> {"));
    assert!(rust.contains("fn dsl_check_t13(value: &Vec<WirePhase>) -> Result<(), String> {"));
    // R4 clippy scheme: nullable checkers take `Option<&T>` (never
    // `&Option<T>`), and infallible serde-delegating leaves carry the
    // targeted `unnecessary_wraps` allow on the uniform Result family.
    assert!(
        rust.contains("fn dsl_check_t2(value: Option<&String>) -> Result<(), String> {"),
        "Option checker uses Option<&T> signature:\n{rust}"
    );
    assert!(
        rust.contains("#[allow(clippy::unnecessary_wraps)]\nfn dsl_check_t1(value: &String) -> Result<(), String> {"),
        "infallible String leaf carries the wraps allow:\n{rust}"
    );
    // A `List<Option<Int>>` element is `&Option<i64>`; the nullable child
    // checker receives `item.as_ref()` (`Option<&i64>`).
    assert!(
        rust.contains("dsl_check_t7(item.as_ref())?"),
        "List<Option<T>> recursion re-borrows the element:\n{rust}"
    );
    // R5 F4 wrappers: integer leaves route through the shared f64-aware safe
    // decoder (accepts `1.0`/`1e2` via visit_f64); Option/List shapes install
    // recursive visitors/seeds calling the CHILD shape wrapper, so integer
    // routing reaches `Vec<Vec<i64>>` and `Vec<Option<i64>>` leaves.
    assert!(
        rust.contains(
            "fn dsl_deser_safe_integer_i64<'de, D>(deserializer: D) -> Result<i64, D::Error>"
        ),
        "shared f64-aware safe-int decoder emitted:\n{rust}"
    );
    assert!(
        rust.contains("deserializer.deserialize_any(DslSafeIntegerVisitor)"),
        "safe decoder uses deserialize_any to reach visit_f64:\n{rust}"
    );
    assert!(
        rust.contains("fn visit_f64<E>(self, value: f64) -> Result<i64, E>"),
        "safe visitor implements visit_f64:\n{rust}"
    );
    assert!(
        rust.contains(
            "an integral number within the safe-integer range [-9007199254740991, 9007199254740991]"
        ),
        "f64 rejection names the safe domain:\n{rust}"
    );
    assert!(
        rust.contains("let value = dsl_deser_safe_integer_i64(deserializer)?"),
        "t0 integer wrapper routes through the safe decoder:\n{rust}"
    );
    // t2 = Option<String>: custom Option visitor delegates Some to t1.
    assert!(
        rust.contains("let value = deserializer.deserialize_option(DslOptionVisitorT2)?"),
        "Option wrapper uses a recursive option visitor:\n{rust}"
    );
    assert!(rust.contains("struct DslOptionVisitorT2;"));
    assert!(
        rust.contains("dsl_deser_t1(deserializer).map(Some)"),
        "Option<String> Some delegates to the String child wrapper:\n{rust}"
    );
    // R5 null dispatch: internally-tagged enums buffer JSON null as
    // Content::Unit and ContentDeserializer routes it to visit_unit (serde's
    // own OptionVisitor overrides both visit_none and visit_unit). Every
    // generated Option visitor must map visit_unit to None or explicit null
    // Option fields fail before the checker runs.
    assert!(
        rust.contains("fn visit_unit<E>(self) -> Result<Option<String>, E>"),
        "t2 Option visitor maps Content::Unit (JSON null) to None:\n{rust}"
    );
    assert!(
        rust.contains("fn visit_unit<E>(self) -> Result<Option<i64>, E>"),
        "integer Option visitors (t6/t7) map JSON null to None:\n{rust}"
    );
    // t10 = Vec<Vec<i64>>: sequence visitor + seed delegating to t4
    // (Vec<i64>), whose own seed delegates to the t0 safe decoder.
    assert!(
        rust.contains("let value = deserializer.deserialize_seq(DslListVisitorT10)?"),
        "List<List<Int>> wrapper uses a recursive sequence visitor:\n{rust}"
    );
    assert!(rust.contains("struct DslListSeedT10;"));
    assert!(
        rust.contains("impl<'de> serde::de::DeserializeSeed<'de> for DslListSeedT10 {"),
        "list element seed implements DeserializeSeed:\n{rust}"
    );
    assert!(
        rust.contains("while let Some(item) = seq.next_element_seed(DslListSeedT10)?"),
        "sequence visitor pulls elements through the seed:\n{rust}"
    );
    assert!(
        rust.contains("dsl_deser_t4(deserializer)"),
        "t10 seed delegates each inner Vec<i64> to t4:\n{rust}"
    );
    assert!(
        rust.contains("dsl_deser_t0(deserializer)"),
        "nested integer leaf reaches the t0 wrapper from the t4 seed:\n{rust}"
    );
    // t11 = Vec<Option<i64>>: its seed calls t7 (Option<Int>), whose visitor
    // maps Some through t0 — the `[1.0, null, 2e0]` path.
    assert!(
        rust.contains("dsl_deser_t7(deserializer)"),
        "t11 seed delegates Option<i64> elements to t7:\n{rust}"
    );
    assert!(
        rust.contains("dsl_deser_t0(deserializer).map(Some)"),
        "Option<Int> visitor routes Some through the safe t0 decoder:\n{rust}"
    );
    assert!(rust.contains("dsl_check_t10(&value).map_err(D::Error::custom)?"));
    // Every event/state field carries a wrapper for its effective shape.
    assert!(
        rust.contains(
            "#[serde(deserialize_with = \"dsl_deser_t2\")]\n        alt_label: Option<String>,"
        ),
        "required explicit Option<String> gets t2 wrapper:\n{rust}"
    );
    assert!(
        rust.contains(
            "#[serde(deserialize_with = \"dsl_deser_t7\")]\n        maybe_extra: Option<i64>,"
        ),
        "optional Int effective Option<Int> gets t7 wrapper:\n{rust}"
    );
    assert!(
        rust.contains(
            "#[serde(deserialize_with = \"dsl_deser_t9\")]\n    pub num_list: Option<Vec<i64>>,"
        ),
        "state Option<List<Int>> gets t9 wrapper:\n{rust}"
    );
    assert!(
        rust.contains(
            "#[serde(deserialize_with = \"dsl_deser_t10\")]\n        grid: Vec<Vec<i64>>,"
        ),
        "nested grid gets t10 wrapper:\n{rust}"
    );

    // ---- R4 F7 Rust: keyword field mapping with raw wire renames ----
    assert!(
        rust.contains("#[serde(rename = \"self\")]\n        #[serde(deserialize_with = \"dsl_deser_t0\")]\n        self_: i64,"),
        "special keyword `self` → suffix ident `self_` + raw rename:\n{rust}"
    );
    assert!(
        rust.contains("#[serde(rename = \"gen\")]\n        #[serde(deserialize_with = \"dsl_deser_t1\")]\n        r#gen: String,"),
        "edition-2024 keyword `gen` → raw ident `r#gen` + raw rename:\n{rust}"
    );
    // The old five-helper scheme is gone.
    assert!(!rust.contains("dsl_deser_required_option"));
    assert!(!rust.contains("dsl_deser_safe_i64"));
    assert!(!rust.contains("dsl_deser_safe_opt_i64"));
    assert!(!rust.contains("dsl_deser_safe_vec_i64"));
    assert!(!rust.contains("dsl_deser_safe_opt_vec_i64"));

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
        rust.contains("#[allow(clippy::used_underscore_binding, clippy::too_many_lines, clippy::collapsible_match)]"),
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

// ===== R4 F7: keyword mapping through the include!d edition-2024 artifact =====

#[test]
fn r4_keyword_probe_decodes_special_and_edition2024_keywords() {
    let raw = r#"{"kind":"keywordProbe","self":7,"gen":"x"}"#;
    let event: R1WireEdgeEvent = serde_json::from_str(raw).expect("keywordProbe decodes");
    match &event {
        R1WireEdgeEvent::KeywordProbe { self_, r#gen } => {
            assert_eq!(*self_, 7);
            assert_eq!(r#gen.as_str(), "x");
        }
        other => panic!("expected KeywordProbe, got {other:?}"),
    }

    // Serialization emits the RAW wire spellings (`self`/`gen`), not the
    // Rust identifiers (`self_`/`r#gen`).
    let value = serde_json::to_value(&event).expect("serialize keywordProbe");
    assert_eq!(value["kind"], "keywordProbe");
    assert_eq!(value["self"], 7);
    assert_eq!(value["gen"], "x");

    // Missing raw wire key `self` is the derive missing-field diagnostic
    // (the wrapper decodes the concrete i64 first).
    let err = serde_json::from_str::<R1WireEdgeEvent>(r#"{"kind":"keywordProbe","gen":"x"}"#)
        .expect_err("missing `self` key must fail");
    assert!(err.to_string().contains("missing field `self`"), "{}", err);

    // The recursive checker still guards the mapped `self_` field.
    let err = serde_json::from_str::<R1WireEdgeEvent>(
        r#"{"kind":"keywordProbe","self":9007199254740992,"gen":"x"}"#,
    )
    .expect_err("2^53 `self` must be rejected");
    assert!(err.to_string().contains("safe-integer range"), "{}", err);
}

#[test]
fn r4_nested_probe_accepts_recursive_shapes_and_rejects_bad_values() {
    let ok = r#"{"kind":"nestedProbe","grid":[[1,2],[3]],"opt_elems":[1,null,2],"phases":["idle","working","done"]}"#;
    let ev: R1WireEdgeEvent = serde_json::from_str(ok).expect("nestedProbe valid shape decodes");
    match ev {
        R1WireEdgeEvent::NestedProbe {
            grid,
            opt_elems,
            phases,
        } => {
            assert_eq!(grid, vec![vec![1, 2], vec![3]]);
            assert_eq!(opt_elems, vec![Some(1), None, Some(2)]);
            assert_eq!(
                phases,
                vec![WirePhase::Idle, WirePhase::Working, WirePhase::Done]
            );
        }
        other => panic!("expected NestedProbe, got {other:?}"),
    }

    let bad_cases: &[(&str, &str)] = &[
        (
            "grid over safe bound",
            r#"{"kind":"nestedProbe","grid":[[1,9007199254740992]],"opt_elems":[],"phases":[]}"#,
        ),
        (
            "grid float",
            r#"{"kind":"nestedProbe","grid":[[1.5]],"opt_elems":[],"phases":[]}"#,
        ),
        (
            "grid not array",
            r#"{"kind":"nestedProbe","grid":5,"opt_elems":[],"phases":[]}"#,
        ),
        (
            "opt_elems float",
            r#"{"kind":"nestedProbe","grid":[],"opt_elems":[1.5],"phases":[]}"#,
        ),
        (
            "opt_elems over bound",
            r#"{"kind":"nestedProbe","grid":[],"opt_elems":[9007199254740992],"phases":[]}"#,
        ),
        (
            "bad phase label",
            r#"{"kind":"nestedProbe","grid":[],"opt_elems":[],"phases":["bogus"]}"#,
        ),
        (
            "phases not array",
            r#"{"kind":"nestedProbe","grid":[],"opt_elems":[],"phases":"idle"}"#,
        ),
        (
            "null element inside plain List<Int>",
            r#"{"kind":"nestedProbe","grid":[[null]],"opt_elems":[],"phases":[]}"#,
        ),
    ];
    for (label, raw) in bad_cases {
        let err = serde_json::from_str::<R1WireEdgeEvent>(raw)
            .expect_err(&format!("{label} must be rejected"));
        let msg = err.to_string();
        assert!(
            msg.contains("safe-integer range")
                || msg.contains("invalid type")
                || msg.contains("unknown variant")
                || msg.contains("expected"),
            "{label}: unexpected error: {msg}"
        );
    }
}

#[test]
fn r5_integral_float_tokens_accepted_at_every_depth() {
    // R5 F4: the unified safe-integer boundary accepts integral float tokens
    // (`1.0`, `1e2`) exactly at every nesting depth on the Rust serde path.
    let work = r#"{"kind":"workStarted","taskId":1.0,"workLabel":"w","altLabel":null,"tags":[]}"#;
    let ev: R1WireEdgeEvent = serde_json::from_str(work).expect("taskId 1.0 decodes as i64 1");
    match &ev {
        R1WireEdgeEvent::WorkStarted { task_id, .. } => assert_eq!(*task_id, 1),
        other => panic!("expected WorkStarted, got {other:?}"),
    }

    let work_exp =
        r#"{"kind":"workStarted","taskId":1e2,"workLabel":"w","altLabel":null,"tags":[]}"#;
    let ev: R1WireEdgeEvent =
        serde_json::from_str(work_exp).expect("taskId 1e2 decodes as i64 100");
    match &ev {
        R1WireEdgeEvent::WorkStarted { task_id, .. } => assert_eq!(*task_id, 100),
        other => panic!("expected WorkStarted, got {other:?}"),
    }

    // Recursive shapes: List<List<Int>> and List<Option<Int>> leaves must route
    // through the same f64-aware safe decoder via the child wrappers.
    let nested =
        r#"{"kind":"nestedProbe","grid":[[1.0],[2e0]],"opt_elems":[1.0,null,2e0],"phases":[]}"#;
    let ev: R1WireEdgeEvent =
        serde_json::from_str(nested).expect("integral floats decode through recursive shapes");
    match ev {
        R1WireEdgeEvent::NestedProbe {
            grid, opt_elems, ..
        } => {
            assert_eq!(grid, vec![vec![1], vec![2]]);
            assert_eq!(opt_elems, vec![Some(1), None, Some(2)]);
        }
        other => panic!("expected NestedProbe, got {other:?}"),
    }

    // Fold-less unfolded event with a plain scalar float token.
    let unfolded = r#"{"kind":"unfoldedProbe","task_id":1.0,"grid":[],"maybe":null}"#;
    let ev: R1WireEdgeEvent = serde_json::from_str(unfolded).expect("unfolded task_id 1.0 decodes");
    match ev {
        R1WireEdgeEvent::UnfoldedProbe { task_id, .. } => assert_eq!(task_id, 1),
        other => panic!("expected UnfoldedProbe, got {other:?}"),
    }

    // intListProbe exercises the remaining integer shape ids: concrete
    // List<Int>, TimestampMs, Option<TimestampMs>, Option<Int>, optional Int.
    let ints = r#"{"kind":"intListProbe","nums":[1.0,2e0],"when_ms":100.0,"maybe_ms":2e3,"maybe_count":3.0,"maybe_extra":4e0,"stamps":[5.0,6e1]}"#;
    let ev: R1WireEdgeEvent =
        serde_json::from_str(ints).expect("integral float tokens decode on every integer shape");
    match ev {
        R1WireEdgeEvent::IntListProbe {
            nums,
            when_ms,
            maybe_ms,
            maybe_count,
            maybe_extra,
            stamps,
        } => {
            assert_eq!(nums, vec![1, 2]);
            assert_eq!(when_ms, 100);
            assert_eq!(maybe_ms, Some(2000));
            assert_eq!(maybe_count, Some(3));
            assert_eq!(maybe_extra, Some(4));
            assert_eq!(stamps, vec![5, 60]);
        }
        other => panic!("expected IntListProbe, got {other:?}"),
    }
}

#[test]
fn r5_integral_float_tokens_rejected_at_every_depth() {
    // R5 F4 negatives: fractional tokens, over-2^53 float spellings, wrong
    // types and non-finite tokens are rejected at every nesting depth.
    let bad: &[(&str, &str)] = &[
        (
            "taskId fractional",
            r#"{"kind":"workStarted","taskId":1.5,"workLabel":"w","altLabel":null,"tags":[]}"#,
        ),
        (
            "taskId 2^53 float",
            r#"{"kind":"workStarted","taskId":9007199254740992.0,"workLabel":"w","altLabel":null,"tags":[]}"#,
        ),
        (
            "taskId string",
            r#"{"kind":"workStarted","taskId":"1","workLabel":"w","altLabel":null,"tags":[]}"#,
        ),
        (
            "taskId bool",
            r#"{"kind":"workStarted","taskId":true,"workLabel":"w","altLabel":null,"tags":[]}"#,
        ),
        (
            "grid fractional",
            r#"{"kind":"nestedProbe","grid":[[1.5]],"opt_elems":[],"phases":[]}"#,
        ),
        (
            "grid 2^53 float",
            r#"{"kind":"nestedProbe","grid":[[9007199254740992.0]],"opt_elems":[],"phases":[]}"#,
        ),
        (
            "opt_elems fractional",
            r#"{"kind":"nestedProbe","grid":[],"opt_elems":[1.5],"phases":[]}"#,
        ),
        (
            "opt_elems 2^53 float",
            r#"{"kind":"nestedProbe","grid":[],"opt_elems":[9007199254740992.0],"phases":[]}"#,
        ),
        (
            "nums fractional",
            r#"{"kind":"intListProbe","nums":[1.5],"when_ms":0,"maybe_ms":null,"maybe_count":null,"stamps":[]}"#,
        ),
        (
            "maybe_count string",
            r#"{"kind":"intListProbe","nums":[],"when_ms":0,"maybe_ms":null,"maybe_count":"3","stamps":[]}"#,
        ),
        (
            "NaN token",
            r#"{"kind":"workStarted","taskId":NaN,"workLabel":"w","altLabel":null,"tags":[]}"#,
        ),
        (
            "Infinity token",
            r#"{"kind":"workStarted","taskId":Infinity,"workLabel":"w","altLabel":null,"tags":[]}"#,
        ),
    ];
    for (label, raw) in bad {
        let err = serde_json::from_str::<R1WireEdgeEvent>(raw)
            .expect_err(&format!("{label} must be rejected"));
        let msg = err.to_string();
        assert!(
            msg.contains("safe-integer range")
                || msg.contains("invalid type")
                || msg.contains("expected")
                || msg.contains("number"),
            "{label}: {msg}"
        );
    }

    // The exact 2^53 float token must name the safe domain at scalar and
    // nested depths (the generic type-error arm is not enough for F4).
    for raw in [
        r#"{"kind":"workStarted","taskId":9007199254740992.0,"workLabel":"w","altLabel":null,"tags":[]}"#,
        r#"{"kind":"nestedProbe","grid":[[9007199254740992.0]],"opt_elems":[],"phases":[]}"#,
        r#"{"kind":"nestedProbe","grid":[],"opt_elems":[9007199254740992.0],"phases":[]}"#,
    ] {
        let err = serde_json::from_str::<R1WireEdgeEvent>(raw).expect_err("2^53 float rejected");
        assert!(err.to_string().contains("safe-integer range"), "{}", err);
    }
}

#[test]
fn r4_unfolded_probe_validates_without_any_fold_rule() {
    // The spec declares unfoldedProbe with NO fold; the ShapeTable wrappers
    // must still run (R4 F3/F4 unconditional validation).
    let ok = r#"{"kind":"unfoldedProbe","task_id":9007199254740991,"grid":[[-9007199254740991]],"maybe":null}"#;
    let ev: R1WireEdgeEvent = serde_json::from_str(ok).expect("boundary values decode");
    match ev {
        R1WireEdgeEvent::UnfoldedProbe {
            task_id,
            grid,
            maybe,
        } => {
            assert_eq!(task_id, 9_007_199_254_740_991);
            assert_eq!(grid, vec![vec![-9_007_199_254_740_991]]);
            assert_eq!(maybe, None);
        }
        other => panic!("expected UnfoldedProbe, got {other:?}"),
    }

    let over = r#"{"kind":"unfoldedProbe","task_id":9007199254740992,"grid":[],"maybe":null}"#;
    let err = serde_json::from_str::<R1WireEdgeEvent>(over)
        .expect_err("over-bound task_id on a fold-less event must reject");
    assert!(err.to_string().contains("safe-integer range"), "{}", err);

    let missing_maybe = r#"{"kind":"unfoldedProbe","task_id":1,"grid":[]}"#;
    let err = serde_json::from_str::<R1WireEdgeEvent>(missing_maybe)
        .expect_err("required explicit Option `maybe` key must be present");
    assert!(err.to_string().contains("missing field `maybe`"), "{}", err);
}

#[test]
fn r4_keyword_self_and_explicit_self_are_post_mapping_collision() {
    // F7: `self` maps to `self_` (suffix, because `r#self` is rejected by
    // rustc) and an explicit DSL field `self_` maps to the same ident; the
    // post-mapping collision audit must reject the spec.
    let src = r"
protocol KwCollisionProbe version 1 {
    event kwPair {
        self: Int;
        self_: Int;
    }
    state KwBoard { n: Int = 0; }
}
";
    let err = compile_fold_spec(src).expect_err("self/self_ map to the same Rust ident");
    let msg = err.to_string();
    assert!(msg.contains("collides") && msg.contains("self_"), "{}", msg);
}

#[test]
fn r4_postgres_identifier_byte_limit_rejects_overlong_names() {
    // Over-long protocol name → the `{proto}_events` identifier exceeds 63.
    let long_proto = "a".repeat(70);
    let src = format!(
        "protocol {long_proto} version 1 {{\n event e {{ }}\n state S {{ n: Int = 0; }}\n}}"
    );
    let err = compile_fold_spec(&src).expect_err("70-byte proto must fail PG ident limit");
    assert!(err.to_string().contains("63"), "{}", err);
    assert!(err.to_string().contains("events table"), "{}", err);

    // Over-long raw state column (a real quoted SQL OUT column).
    let long_col = "c".repeat(64);
    let src = format!("protocol F5ColProbe version 1 {{\n state S {{ {long_col}: Int = 0; }}\n}}");
    let err = compile_fold_spec(&src).expect_err("64-byte state column must fail");
    assert!(err.to_string().contains("state column"), "{}", err);

    // Over-long enum type name → `{proto}_{enum}`.
    let long_enum = "e".repeat(60);
    let src = format!(
        "protocol F5EnumProbe version 1 {{\n enum {long_enum} {{ A, B }}\n event e {{ x: {long_enum}; }}\n state S {{ n: Int = 0; }}\n}}"
    );
    let err = compile_fold_spec(&src).expect_err("long enum type must fail");
    assert!(err.to_string().contains("enum type"), "{}", err);

    // Exactly 63 bytes is the NAMEDATALEN-1 boundary and must be accepted.
    let boundary_col = "b".repeat(63);
    let src = format!(
        "protocol F5BoundaryProbe version 1 {{\n state S {{ {boundary_col}: Int = 0; }}\n}}"
    );
    compile_fold_spec(&src).expect("63-byte identifier is within the PostgreSQL limit");
}

#[test]
fn r4_rustc_edition2024_compiles_mapped_keyword_ident_shapes() {
    // F7: compile the exact mapped identifier shapes the generator emits with
    // the pinned toolchain's `rustc --edition 2024` in a unique writable temp
    // directory (output MUST live in a real directory — `-o /dev/null` makes
    // rustc stage temp artifacts under /dev and fail with EACCES). The
    // serde rename/decode path for these shapes is proven by
    // `r4_keyword_probe_decodes_special_and_edition2024_keywords` through the
    // include!d artifact, which this test crate compiles as edition 2024.
    use std::process::Command;

    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("n252-r4-kw-rustc-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create probe dir");
    let probe = dir.join("kw_probe.rs");
    let bin = dir.join("kw_probe_bin");
    std::fs::write(
        &probe,
        r#"fn main() {
    let self_: i64 = 7;
    let super_: i64 = 1;
    let crate_: i64 = 2;
    let r#gen: &str = "x";
    let r#union: i32 = 3;
    let r#async: i32 = 4;
    let r#try: i32 = 5;
    assert_eq!(self_, 7);
    assert_eq!(super_, 1);
    assert_eq!(crate_, 2);
    assert_eq!(r#gen, "x");
    assert_eq!(r#union, 3);
    assert_eq!(r#async, 4);
    assert_eq!(r#try, 5);
    println!("kw-probe-ok");
}
"#,
    )
    .expect("write probe source");

    // The gate environment puts the pinned toolchain's `rustc` on PATH (the
    // rustup shim honors RUSTUP_TOOLCHAIN); reading RUSTC via
    // `std::env::var` is banned by the workspace disallowed-methods lint.
    let compiled = Command::new("rustc")
        .args([
            "--edition",
            "2024",
            "-O",
            probe.to_str().expect("probe path utf8"),
            "-o",
            bin.to_str().expect("bin path utf8"),
        ])
        .env("TMPDIR", &dir)
        .output()
        .expect("invoke rustc");
    assert!(
        compiled.status.success(),
        "rustc edition-2024 keyword probe failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&compiled.stdout),
        String::from_utf8_lossy(&compiled.stderr)
    );

    let ran = Command::new(&bin).output().expect("run probe binary");
    assert!(
        ran.status.success(),
        "probe binary failed: {}",
        String::from_utf8_lossy(&ran.stderr)
    );
    assert!(
        String::from_utf8_lossy(&ran.stdout).contains("kw-probe-ok"),
        "probe output: {}",
        String::from_utf8_lossy(&ran.stdout)
    );
    let _ = std::fs::remove_dir_all(&dir);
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

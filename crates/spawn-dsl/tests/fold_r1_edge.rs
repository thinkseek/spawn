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
    // Rust/serde maps both an absent key and an explicit null to `None` for
    // an `Option<T>` field (the `optional` keyword additionally carries an
    // explicit `#[serde(default)]`). The stricter three-way WIRE presence
    // distinction — required explicit `Option<T>` keys MUST exist — is
    // enforced by the generated TypeScript validator's
    // `hasOwnProperty` check and covered in web/test/foldR1WireEdge.test.ts.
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

    // `altLabel: Option<String>` (required explicit Option): null and string
    // decode; a missing key also lands on None under serde's Option rule.
    let null_alt = r#"{"kind":"workStarted","taskId":1,"workLabel":"w","altLabel":null,"tags":[]}"#;
    let ev: R1WireEdgeEvent = serde_json::from_str(null_alt).unwrap();
    match ev {
        R1WireEdgeEvent::WorkStarted { alt_label, .. } => assert_eq!(alt_label, None),
        _ => panic!("wrong variant"),
    }
    let missing_alt = r#"{"kind":"workStarted","taskId":1,"workLabel":"w","note":null,"tags":[]}"#;
    let ev: R1WireEdgeEvent =
        serde_json::from_str(missing_alt).expect("serde maps a missing Option key to None");
    match ev {
        R1WireEdgeEvent::WorkStarted { alt_label, .. } => assert_eq!(alt_label, None),
        _ => panic!("wrong variant"),
    }

    // Unknown kind and wrong integer type are rejected.
    assert!(serde_json::from_str::<R1WireEdgeEvent>(r#"{"kind":"bogus"}"#).is_err());
    assert!(
        serde_json::from_str::<R1WireEdgeEvent>(
            r#"{"kind":"workStarted","taskId":"42","workLabel":"w","altLabel":null,"tags":[]}"#
        )
        .is_err()
    );
    // 2^53 is outside the shared safe domain and the DSL compiler rejects it;
    // the generated Rust field is i64 so the wire layer itself would accept
    // the bit pattern, but the DSL gate prevents the spec from emitting it.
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
    assert_eq!(board.dollar_probe, "$spawn_dsl_0$");
    assert_eq!(board.count, 0);
    assert_eq!(board.order, 0);

    // State wire names are the raw DSL snake spellings and round-trip.
    let value = serde_json::to_value(&board).unwrap();
    assert_eq!(value["label"], "ready");
    assert_eq!(value["dollar_probe"], "$spawn_dsl_0$");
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
fn edge_spec_codegen_markers_cover_sql_ts_r1_fixes() {
    let src = edge_spec_src();
    let compiled = compile_fold_spec(&src).expect("r1_wire_edge.fold compiles");
    let sql = &compiled.sql;
    let ts = &compiled.typescript;
    let rust = &compiled.rust;

    // Finding #11: dynamic dollar tag shifts because the spec's data contains
    // `$spawn_dsl_0$`; the placeholder must be fully replaced and no `$$`
    // generic tag remains.
    assert!(sql.contains("do $spawn_dsl_1$"), "SQL:\n{sql}");
    assert!(sql.contains("as $spawn_dsl_1$"), "SQL:\n{sql}");
    assert!(!sql.contains("@@SPAWN_DSL_DOLLAR_TAG@@"));
    assert!(!sql.contains("do $$"));
    assert!(sql.contains("(E'$spawn_dsl_0$')::text"));

    // Collision-free internal names against the state column `ev` and the
    // reserved word `order` quoted as an identifier.
    assert!(sql.contains("    _dsl_ev record;"));
    assert!(sql.contains("for _dsl_ev in select"));
    assert!(sql.contains("_dsl_prev_ev := ev;"));
    assert!(sql.contains("\"order\" bigint"));
    assert!(sql.contains("\"order\" := (0)::bigint;"));
    assert!(sql.contains("\"order\" := (_dsl_ev.payload ->> E'taskId')::bigint;"));

    // Safe string literals are PostgreSQL E-strings with raw DSL keys.
    assert!(sql.contains("if _dsl_ev.kind = E'workStarted' then"));
    assert!(sql.contains("(_dsl_ev.payload ->> E'workLabel')::text"));
    assert!(sql.contains("(_dsl_ev.payload ->> E'taskId')::bigint"));

    // Finding #10: List extraction normalizes JSON null to SQL NULL and
    // comparisons are NULL-safe.
    assert!(sql.contains("tag_list := nullif((_dsl_ev.payload -> E'tags'), E'null'::jsonb);"));
    assert!(sql.contains("is not distinct from tag_list"));
    assert!(sql.contains("label is not distinct from null"));

    // Finding #10/#12 TS: deep structural equality for lists, explicit
    // hasOwnProperty for required Option, safe-integer checks, `?? null`.
    assert!(ts.contains("export function dslDeepEq(a: unknown, b: unknown): boolean"));
    assert!(ts.contains("Object.prototype.hasOwnProperty.call(rec, \"altLabel\")"));
    assert!(ts.contains("Number.isSafeInteger(rec.taskId)"));
    assert!(ts.contains("event.note ?? null"));
    assert!(ts.contains("dslDeepEq(event.tags, state.tag_list)"));
    // The optional field keeps the `?` marker; the required Option does not.
    assert!(ts.contains("altLabel: string | null;"));
    assert!(ts.contains("note?: string | null;"));

    // Finding #12 Rust: per-variant/per-field raw renames replace
    // rename_all; optional field gets serde default for absent keys.
    assert!(rust.contains("#[serde(rename = \"workStarted\")]"));
    assert!(rust.contains("#[serde(rename = \"taskId\")]"));
    assert!(rust.contains("#[serde(rename = \"altLabel\")]"));
    assert!(rust.contains("#[serde(default)]"));
    assert!(!rust.contains("rename_all = \"snake_case\""));

    // Finding #9 R2 clippy-clean codegen: direct non-Copy clone assignments
    // use `clone_from` (the pattern binding is already a reference), the
    // prev-snapshot cross-field copy uses `clone_from(&prev.<field>)`, and a
    // null Option guard renders as `is_none()` rather than `== None::<T>`.
    assert!(
        rust.contains("self.ev.clone_from(note);"),
        "optional event Option passthrough must use clone_from:\n{rust}"
    );
    assert!(
        rust.contains("self.label.clone_from(&prev.ev);"),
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

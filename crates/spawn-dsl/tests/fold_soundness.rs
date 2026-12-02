#![allow(missing_docs)]

//! Focused tests for the #387 P0/P1 upgrades: duplicate-fold rejection, the
//! strengthened causal-invariant write proof, and the SQL/Rust/TS codegen
//! parity markers (simultaneous snapshots, NULL-safe equality, `Option`
//! wrapping, strict gate helpers, control-char rejection).

use spawn_dsl::fold::compile_fold_spec;
use spawn_dsl::gate_spec::compile_gate_spec;

/// Synthetic protocol exercising every upgraded codegen path: an
/// `Option<String>` state compared with a concrete string literal, a concrete
/// event string flowing into an `Option<String>` state, an explicit
/// `optional` event field passed through to a nullable state, and an
/// assignment RHS that reads `state.*` (requiring the `prev` snapshot).
const CODEGEN_PARITY_SPEC: &str = r#"
protocol CodegenParity version 1 {
    enum Mode { Auto, Manual }

    event note_added {
        note: String;
        mode: Mode;
        maybe: String optional;
        tags: List<String>;
    }

    event mirror {
        on: Bool;
    }

    state Board {
        label: Option<String> = null;
        mode: Mode = Mode.Auto;
        last_note: Option<String> = null;
        mirrored: Bool = false;
        tag_list: Option<List<String>> = null;
    }

    fold on note_added {
        when state.label == "x";
        set last_note = event.note;
        set mode = event.mode;
        set label = event.maybe;
        set tag_list = event.tags;
    }

    fold on mirror {
        set mirrored = state.mirrored and event.on;
    }
}
"#;

#[test]
fn duplicate_fold_block_for_one_event_is_rejected() {
    let spec = r"
protocol DupFold version 1 {
    enum P { A, B }
    event e1 { x: Int; }
    state S { p: P = P.A; n: Int = 0; }
    fold on e1 { set n = event.x; }
    fold on e1 { set p = P.B; }
}
";
    let err = compile_fold_spec(spec).expect_err("two fold blocks on one event must fail");
    let msg = err.to_string();
    assert!(
        msg.contains("duplicate `fold on e1`"),
        "expected duplicate-fold diagnostic, got: {msg}"
    );
}

#[test]
fn dynamic_write_to_guarded_field_is_rejected_conservatively() {
    let spec = r"
protocol DynamicWrite version 1 {
    enum Verdict { Pending, Accepted, Rejected }
    event gated { v: Verdict; }
    event landed { }
    state S { last: Verdict = Verdict.Pending; }
    fold on gated { set last = event.v; }
    fold on landed { set last = Verdict.Accepted; }
    invariant no_phantom_land {
        forbid_unrecorded_transition last == Verdict.Accepted without landed;
    }
}
";
    let err = compile_fold_spec(spec).expect_err("dynamic guarded-field write must fail");
    let msg = err.to_string();
    assert!(
        msg.contains("causal invariant `no_phantom_land` violated"),
        "missing invariant prefix: {msg}"
    );
    assert!(
        msg.contains("dynamic or non-disjoint"),
        "expected the conservative dynamic-write diagnostic, got: {msg}"
    );
    assert!(
        msg.contains("fold on gated"),
        "diagnostic must name the fold: {msg}"
    );
}

#[test]
fn provably_disjoint_constant_writes_pass_the_causal_check() {
    let spec = r"
protocol DisjointPhases version 1 {
    enum Phase { Idle, Working, Stopping, Stopped }
    event start { }
    event request_stop { }
    event confirm { ok: Bool; }
    state S { phase: Phase = Phase.Idle; }
    fold on start { set phase = Phase.Working; }
    fold on request_stop { set phase = Phase.Stopping; }
    fold on confirm {
        when event.ok == true;
        set phase = Phase.Stopped;
    }
    invariant no_phantom_stop {
        forbid_unrecorded_transition phase == Phase.Stopped without confirm;
    }
}
";
    let compiled = compile_fold_spec(spec).expect("disjoint phase constants must be accepted");
    assert!(compiled.sql.contains("is not distinct from"));
    assert!(compiled.rust.contains("if *ok {"));
}

#[test]
fn equal_enum_constant_write_keeps_the_original_invariant_message() {
    let spec = r"
protocol EnumViolation version 1 {
    enum Phase { Idle, Working, Stopped }
    event gate { }
    event land { }
    state S { phase: Phase = Phase.Idle; }
    fold on gate { set phase = Phase.Stopped; }
    fold on land { set phase = Phase.Stopped; }
    invariant no_phantom {
        forbid_unrecorded_transition phase == Phase.Stopped without land;
    }
}
";
    let err =
        compile_fold_spec(spec).expect_err("equal constant write in a non-required fold must fail");
    let msg = err.to_string();
    assert!(
        msg.contains("causal invariant `no_phantom` violated"),
        "{msg}"
    );
    // The exact substring asserted by tests/dsl_pipeline.rs for the Bool case.
    assert!(
        msg.contains("`fold on gate` transitions `phase` without recording `land`"),
        "original Matches-path message must be preserved: {msg}"
    );
}

#[test]
fn rust_codegen_emits_prev_snapshot_and_option_some_wrapping() {
    let compiled = compile_fold_spec(CODEGEN_PARITY_SPEC).expect("parity spec compiles");
    let rust = &compiled.rust;

    // The mirror assignment RHS reads state.*, so the arm snapshots self.
    // R3 F6: the snapshot uses the collision-free `_dsl_prev` name (the
    // allocator avoids every event-field Rust ident).
    assert!(
        rust.contains("let _dsl_prev = self.clone();"),
        "state-reading assignment must emit a prev snapshot:\n{rust}"
    );
    assert!(
        rust.contains("self.mirrored = _dsl_prev.mirrored && *on;"),
        "state reads in assignment RHS must reference the snapshot:\n{rust}"
    );

    // Option<T> state compared with a concrete string literal renders as a
    // pure borrow pair: `label.as_deref() == Some("x")` (no move out of
    // `&mut self`, no `Some("x".to_string())` allocation on the literal side).
    assert!(
        rust.contains("if self.label.as_deref() == Some(\"x\") {"),
        "Option-vs-concrete guard must use as_deref/Some(&lit):\n{rust}"
    );

    // Concrete event string into Option<String> state is wrapped; an explicit
    // optional event field (already Option) is passed through unchanged.
    assert!(
        rust.contains("self.last_note = Some(note.clone());"),
        "concrete event field into Option state must be Some-wrapped:\n{rust}"
    );
    assert!(
        rust.contains("self.label.clone_from(maybe);"),
        "optional event field must pass through as Option via clone_from:\n{rust}"
    );
    assert!(
        rust.contains("self.mode = *mode;"),
        "Copy enum event field must be dereferenced:\n{rust}"
    );
    assert!(
        rust.contains("self.tag_list = Some(tags.clone());"),
        "List event field into Option<List> state must be Some-wrapped:\n{rust}"
    );

    // The shipped specs keep their historical non-wrapped comparisons.
    let shipped = compile_fold_spec(
        &std::fs::read_to_string(
            std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("../../specs/folds/session_lifecycle.fold"),
        )
        .expect("read session_lifecycle.fold"),
    )
    .expect("shipped spec compiles");
    assert!(
        shipped
            .rust
            .contains("if self.phase == SessionPhase::Working {")
    );
    assert!(
        shipped
            .rust
            .contains("if *outcome == StopOutcome::Succeeded {")
    );
    assert!(
        shipped
            .rust
            .contains("self.last_stop_outcome = Some(*outcome);")
    );
}

#[test]
fn ts_codegen_emits_optional_fields_validators_and_null_coalescing() {
    let compiled = compile_fold_spec(CODEGEN_PARITY_SPEC).expect("parity spec compiles");
    let ts = &compiled.typescript;

    // Optional keyword field becomes `name?: T | null`.
    assert!(
        ts.contains("maybe?: string | null;"),
        "optional field must be optional-and-nullable in the union:\n{ts}"
    );
    // Full per-variant validator with nullable acceptance. R7 P1#2 routes
    // every string leaf through `wireStringOk` (a `typeof === "string"` guard
    // plus NUL / lone-surrogate hygiene) and R7 P1#6 reads wire fields via
    // bracket indexing.
    assert!(
        ts.contains("wireStringOk(rec[\"maybe\"])"),
        "optional string field still gets a string/hygiene check:\n{ts}"
    );
    assert!(
        ts.contains(
            "(rec[\"maybe\"] === undefined || rec[\"maybe\"] === null || wireStringOk(rec[\"maybe\"]))"
        ),
        "optional field validator must accept undefined/null:\n{ts}"
    );
    // Nullable source flowing into nullable state gets `?? null`.
    assert!(
        ts.contains("label: event[\"maybe\"] ?? null,"),
        "nullable assignment must coalesce undefined to null:\n{ts}"
    );
    // Enum value-set constant (exported so state-only enums stay used under
    // the web tsconfig `noUnusedLocals`) and includes check.
    assert!(ts.contains("export const MODE_VALUES: readonly string[] = [\"auto\", \"manual\"];"));
    assert!(ts.contains("MODE_VALUES.includes(rec[\"mode\"])"));
    // Boolean check and full List element validation.
    assert!(ts.contains("typeof rec[\"on\"] === \"boolean\""));
    assert!(ts.contains("tags: globalThis.Array<string> }"));
    assert!(ts.contains(
        "globalThis.Array.isArray(rec[\"tags\"]) && rec[\"tags\"].every((item) => wireStringOk(item))"
    ));
    // List event field into nullable List state passes through (no coalesce:
    // the source is a required array).
    assert!(ts.contains("tag_list: event[\"tags\"],"));
}

#[test]
fn sql_codegen_emits_idempotent_enum_snapshots_and_null_safe_guards() {
    let compiled = compile_fold_spec(CODEGEN_PARITY_SPEC).expect("parity spec compiles");
    let sql = &compiled.sql;

    // Idempotent enum creation with E-string literals and a collision-free
    // per-body dollar tag (the parity body contains no user dollar literals
    // → the first candidate `$dsl_0$` is selected for every block).
    assert!(sql.contains("do $dsl_0$"));
    assert!(sql.contains("create type codegen_parity_mode as enum (E'auto', E'manual')"));
    assert!(sql.contains("when duplicate_object then"));
    assert!(sql.contains("$dsl_0$;"));
    // Event log table with the prescribed shape.
    assert!(sql.contains("create table if not exists codegen_parity_events ("));
    assert!(sql.contains("seq bigserial primary key"));
    assert!(sql.contains("payload jsonb not null"));
    // All OUT columns initialized from defaults.
    assert!(sql.contains("label := (null)::text;"));
    assert!(sql.contains("tag_list := (null)::jsonb;"));
    assert!(sql.contains("mode := (E'auto'::codegen_parity_mode)::codegen_parity_mode;"));
    // The replay loop row uses the indexed collision-free `_e0` record
    // variable (R4 F5/F6 allocator: never collides with raw state columns).
    assert!(sql.contains("    _e0 record;"));
    assert!(sql.contains(
        "for _e0 in select e.kind as kind, e.payload as payload from codegen_parity_events as e order by e.seq asc loop"
    ));
    // Per-branch whole-state snapshots under deterministic `_p<index>` vars
    // following the state declaration order (label=0, mode=1, last_note=2,
    // mirrored=3, tag_list=4).
    assert!(sql.contains("_p0 := label;"));
    assert!(sql.contains("_p4 := tag_list;"));
    assert!(sql.contains("_p3 := mirrored;"));
    // NULL-safe guard with E-string literal and snapshot reads in assignment RHS.
    assert!(sql.contains("(label is not distinct from E'x')"));
    assert!(sql.contains("mirrored := (_p3 and (_e0.payload ->> E'on')::boolean);"));
    // Typed JSONB extraction preserving NULL, raw snake key as E-literal.
    assert!(sql.contains("(_e0.payload ->> E'note')::text"));
    assert!(sql.contains("(_e0.payload ->> E'mode')::codegen_parity_mode"));
    // List fields stay JSONB via `->` and normalize JSON null to SQL NULL with
    // nullif so list comparisons are NULL-safe.
    assert!(sql.contains("tag_list := nullif((_e0.payload -> E'tags'), E'null'::jsonb);"));
    // Single return next and the view.
    assert!(sql.contains("return next;"));
    assert!(sql.contains("create or replace view codegen_parity_state as"));
}

#[test]
fn gate_check_rejects_control_characters_in_name_and_step_labels() {
    let bad_name = r#"scenario "bad\nname" {
    step "ok" {
        run "true";
        assert_exit 0;
    }
}
"#;
    let err = compile_gate_spec(bad_name).expect_err("newline in scenario name must fail");
    assert!(
        err.to_string()
            .contains("scenario name must not contain newlines or control characters"),
        "{}",
        err
    );

    let bad_label = r#"scenario "ok-name" {
    step "bad\tlabel" {
        run "true";
        assert_exit 0;
    }
}
"#;
    let err = compile_gate_spec(bad_label).expect_err("tab in step label must fail");
    assert!(err.to_string().contains("step label"), "{}", err);
    assert!(err.to_string().contains("control characters"), "{}", err);
}

#[test]
fn gate_compiler_emits_real_json_metric_and_tick_helpers() {
    let json_gate = r#"
scenario "json-probe" {
    step "json" {
        run "python3" "-c" "print('{}')";
        assert_exit 0;
        assert_json_eq "$.a.b[0].c" "7";
        metric "probe" from_json "$.a.b[0].c";
    }
}
"#;
    let bundle = compile_gate_spec(json_gate).expect("json gate compiles");
    let sh = &bundle.posix_sh;
    assert!(sh.contains("DSL_JSON_ASSERT_PY="));
    assert!(sh.contains("DSL_JSON_METRIC_PY="));
    // Shared strict path grammar + typed equality (NaN rejected, exact types).
    assert!(sh.contains("def parse_path(path):"));
    assert!(sh.contains("def typed_eq(a, b):"));
    assert!(sh.contains("parse_constant=reject_constant"));
    assert!(sh.contains("METRIC %s %s=%s"));
    assert!(sh.contains("dsl_json_assert '$.a.b[0].c' '7'"));
    assert!(sh.contains("dsl_json_metric 'probe' '$.a.b[0].c'"));
    // A python-only gate must not require SPAWN_BIN.
    assert!(!sh.contains("SPAWN_BIN"));
    // The IR keeps the statements.
    assert_eq!(bundle.ir.steps.len(), 1);
    assert!(bundle.ir.steps[0].stmts.len() >= 4);

    let tick_gate = r#"
scenario "tick-probe" {
    step "wait" {
        tick_until state="completed" timeout_s=2;
        run "true";
        assert_exit 0;
    }
}
"#;
    let tick = compile_gate_spec(tick_gate).expect("tick gate compiles");
    let tsh = &tick.posix_sh;
    assert!(tsh.contains("[ -x \"${SPAWN_BIN:-}\" ] || exit 2"));
    assert!(tsh.contains("dsl_tick_until()"));
    // Monotonic deadline with per-call clamped subprocess timeouts (the R1
    // Seed timing observation: wall clock, not `date +%s` arithmetic).
    assert!(tsh.contains("time.monotonic()"));
    assert!(tsh.contains("deadline = time.monotonic() + timeout_s"));
    assert!(tsh.contains("timed out after"));
    // New 3-arg helper form carries the optional session (empty here).
    assert!(tsh.contains("dsl_tick_until 'completed' 2 '' || exit 1"));
}

#[test]
fn repo_json_metric_gate_is_present_and_compiles() {
    let root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let src = std::fs::read_to_string(root.join("specs/gates/check-json-metric.gate"))
        .expect("check-json-metric.gate exists");
    let bundle = compile_gate_spec(&src).expect("repo check-json-metric.gate compiles");
    // The metric names/paths are wired through the helper calls (the
    // `METRIC <name> <key>=<value>` line is produced at runtime by Python).
    assert!(
        bundle
            .posix_sh
            .contains("dsl_json_metric 'json_score' '$.score'")
    );
    assert!(
        bundle
            .posix_sh
            .contains("dsl_json_metric 'json_item_id' '$.items[0].id'")
    );
    assert!(
        bundle
            .posix_sh
            .contains("dsl_json_assert '$.items[0].name' 'alpha'")
    );
}

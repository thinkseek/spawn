#![allow(missing_docs)]

use spawn_dsl::fold::compile_fold_spec;
use spawn_dsl::gate_spec::compile_gate_spec;

#[test]
fn fold_spec_compiles_sql_rust_ts_and_rejects_unrecorded_intent() {
    let spec = r"
protocol TaskLanding version 1 {
    enum Verdict { Pending, Accepted, Rejected }

    event task_gated effect {
        task_id: Int;
        revision: Int;
        verdict: Verdict;
    }

    event task_landed outcome_of(task_gated) {
        task_id: Int;
        main_commit: CommitId;
    }

    state LandingView {
        landed: Bool = false;
        main_commit: Option<CommitId> = null;
        last_verdict: Verdict = Verdict.Pending;
    }

    fold on task_gated {
        set last_verdict = event.verdict;
    }

    fold on task_landed {
        when state.landed == false;
        set landed = true;
        set main_commit = event.main_commit;
    }

    invariant gate_before_land {
        require_outcome task_gated -> task_landed;
    }

    invariant no_phantom_land {
        forbid_unrecorded_transition landed == true without task_landed;
    }
}
";

    let compiled = compile_fold_spec(spec).expect("valid FoldSpec");
    assert!(
        compiled
            .sql
            .contains("create type task_landing_verdict as enum")
    );
    assert!(
        compiled
            .sql
            .contains("create or replace view task_landing_state as")
    );
    assert!(compiled.rust.contains("pub enum TaskLandingEvent"));
    assert!(
        compiled
            .rust
            .contains("pub fn apply(&mut self, event: &TaskLandingEvent)")
    );
    assert!(
        compiled
            .typescript
            .contains("export type TaskLandingEvent =")
    );
    assert!(
        compiled
            .typescript
            .contains("export function isTaskLandingEvent(")
    );

    // Buggy FoldSpec: `fold on task_gated` sets `landed = true` before `task_landed`!
    let buggy = spec.replace(
        "set last_verdict = event.verdict;",
        "set last_verdict = event.verdict;\n        set landed = true;",
    );
    let err = compile_fold_spec(&buggy).expect_err("must reject unrecorded transition");
    assert!(
        err.to_string()
            .contains("causal invariant `no_phantom_land` violated"),
        "{err}"
    );
}

#[test]
fn gate_spec_compiles_to_ir_and_posix_sh_and_checks_semantics() {
    let src = r#"
scenario "check-version" ratchet {
    env SPAWN_LOG = "off";

    step "version output" {
        run "$SPAWN_BIN" "version";
        assert_exit 0;
        assert_stdout_contains "spawn ";
        metric "version_check" from_json "$.ms";
    }
}
"#;
    let bundle = compile_gate_spec(src).expect("valid GateSpec");
    assert!(bundle.ir.flags.ratchet);
    assert!(!bundle.ir.flags.task_only);
    assert_eq!(bundle.ir.steps.len(), 1);
    assert!(bundle.posix_sh.contains("#!/bin/sh"));
    assert!(bundle.posix_sh.contains("# rsi: ratchet"));
    assert!(bundle.posix_sh.contains("export SPAWN_LOG='off'"));
    assert!(bundle.posix_sh.contains("grep -Fq 'spawn '"));

    // Conflicting ratchet + task_only must fail static check.
    let conflict = src.replace("ratchet", "ratchet task_only");
    let err = compile_gate_spec(&conflict).expect_err("must reject conflicting flags");
    assert!(err.to_string().contains("cannot declare both"), "{err}");

    // Missing assertion must fail static check.
    let no_assert = r#"
scenario "empty-asserts" {
    step "only run" {
        run "echo" "hi";
    }
}
"#;
    let err = compile_gate_spec(no_assert).expect_err("must require assertion");
    assert!(err.to_string().contains("assert_*"), "{err}");
}

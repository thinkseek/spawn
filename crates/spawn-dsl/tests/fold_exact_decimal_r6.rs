//! R6 Codex R5 P1 regression for PR #449 (FoldSpec exact decimal boundary).
#![allow(dead_code)] // the two include! copies exercise decoding only; board/apply items are unused here
//!
//! Covers the three R6 fixes end-to-end against the committed generated
//! `r1_wire_edge` artifact:
//!
//! 1. **P1 #1 (Rust exact decimals):** every integer shape site — scalar
//!    `Int`, required explicit `Option<Int>`, `List<Int>`,
//!    `List<Option<Int>>`, `List<List<Int>>`, `Option<List<Int>>` — decodes
//!    the exact RFC 8259 token through the function-local RawValue proof.
//!    Boundary spellings (`9007199254740991.0`, `-9007199254740991.0`,
//!    `100e-2`, `1.5e1`, `-0.0`, `0e999999999`) normalize exactly; the four
//!    bad tokens (`1.00000000000000001`, `9007199254740992.0`, `1e10000`,
//!    `1e-10000`) are rejected at every shape with a `safe-integer range`
//!    diagnostic.
//! 2. **P1 #3 (local scope):** the generated artifact declares no column-0
//!    decoder/visitor items; a same-crate module declares the old top-level
//!    visitor names (`DslListVisitorT3`, `EventMapVisitor`, …) next to an
//!    `include!` of the artifact and compiles (no E0428). A bare
//!    `rustc --edition 2024` invocation linking the warm serde/serde_json
//!    rlibs repeats the collision proof at crate root and runs the decoder.
//! 3. Root arrays/scalars are rejected with the visitor `expecting` text
//!    (`expected a JSON object`), duplicate keys are last-wins, and the
//!    pinned `missing field \`…\`` diagnostics survive.

use std::path::{Path, PathBuf};
use std::process::Command;

/// The committed generated r1 artifact, included as a normal test module.
mod r1 {
    include!("../../../specs/generated/folds/r1_wire_edge.rs");
}

/// R7: the second committed FoldSpec artifact (two spec enums + the
/// `SessionView` state with an `Option<StopOutcome>` field).
mod session {
    include!("../../../specs/generated/folds/session_lifecycle.rs");
}

/// R7: the third committed FoldSpec artifact (`CommitId` built-in + the
/// `LandingView` state with `Option<CommitId>`).
mod landing {
    include!("../../../specs/generated/folds/task_landing.rs");
}

/// Same-scope collision proof inside the cargo test crate: these are the
/// user-owned visitor/helper names that the pre-R6 emitter used to declare
/// at the generated file's top level (and that produced E0428 when a user
/// module defined its own `DslListVisitorT3` / `EventMapVisitor`). The R6
/// emitter nests every decoder/visitor inside the Event `deserialize` fn, so
/// the include coexists with all of these.
mod collision_scope {
    #[allow(dead_code)]
    struct DslListVisitorT3;
    #[allow(dead_code)]
    struct EventMapVisitor;
    #[allow(dead_code)]
    struct DslSafeIntegerVisitor;
    #[allow(dead_code)]
    struct DslOptionVisitorT2;
    #[allow(dead_code)]
    struct DslListSeedT10;
    #[allow(dead_code)]
    fn dsl_check_t0() {}
    #[allow(dead_code)]
    fn dsl_deser_t0() {}

    include!("../../../specs/generated/folds/r1_wire_edge.rs");

    #[test]
    fn old_top_level_visitor_names_coexist_with_r6_artifact() {
        // Instantiate every user-owned collision name. The compile itself is
        // the P1 #3 proof (these top-level names coexist with the included
        // artifact whose visitors are now function-local); the ZST size check
        // keeps the bindings live for clippy's no-effect-underscore lint.
        let collisions = (
            DslListVisitorT3,
            EventMapVisitor,
            DslSafeIntegerVisitor,
            DslOptionVisitorT2,
            DslListSeedT10,
        );
        assert_eq!(std::mem::size_of_val(&collisions), 0);
        dsl_check_t0();
        dsl_deser_t0();
        // The included generated protocol still decodes its unit event.
        let ev: R1WireEdgeEvent =
            serde_json::from_str(r#"{"kind":"clearLabel"}"#).expect("clearLabel decodes");
        assert!(matches!(ev, R1WireEdgeEvent::ClearLabel));
    }
}

/// The four tokens the R6 brief requires to be rejected at every integer
/// shape, each with a diagnostic naming the safe-integer domain.
const BAD_TOKENS: &[&str] = &[
    "1.00000000000000001", // 17 fractional digits: non-integral exact value
    "9007199254740992.0",  // 2^53: one past the maximum safe integer
    "1e10000",             // exponent far beyond the 16-digit scale budget
    "1e-10000",            // negative exponent => fractional exact value
];

/// Acceptable exact spellings and their canonical i64 value.
const GOOD_TOKENS: &[(&str, i64)] = &[
    ("9007199254740991.0", 9_007_199_254_740_991),
    ("-9007199254740991.0", -9_007_199_254_740_991),
    ("100e-2", 1),
    ("1.5e1", 15),
    ("-0.0", 0),
    ("0e999999999", 0),
    ("0e0", 0),
];

fn parse_event(json: &str) -> Result<r1::R1WireEdgeEvent, String> {
    serde_json::from_str::<r1::R1WireEdgeEvent>(json).map_err(|err| err.to_string())
}

/// Assert that every bad token is rejected and the error names the domain.
fn assert_bad_tokens_rejected(payload: impl Fn(&str) -> String, site: &str) {
    for token in BAD_TOKENS {
        let json = payload(token);
        let err = parse_event(&json).err().unwrap_or_else(|| {
            panic!("{site}: bad token `{token}` must be rejected; payload {json}")
        });
        assert!(
            err.contains("safe-integer range"),
            "{site}: bad token `{token}` error must name safe-integer range, got: {err}"
        );
    }
}

#[test]
fn r6_scalar_int_exact_tokens_at_work_start_task_id() {
    for (token, want) in GOOD_TOKENS {
        let json = format!(
            r#"{{"kind":"workStarted","taskId":{token},"workLabel":"w","altLabel":null,"tags":[]}}"#
        );
        let ev = parse_event(&json)
            .unwrap_or_else(|err| panic!("good token `{token}` must decode: {err}"));
        match ev {
            r1::R1WireEdgeEvent::WorkStarted { task_id, .. } => {
                assert_eq!(task_id, *want, "token `{token}` canonical value");
                if *token == "-0.0" {
                    assert!(task_id >= 0, "-0.0 must canonicalize to +0");
                }
            }
            other => panic!("expected WorkStarted, got {other:?}"),
        }
    }
    assert_bad_tokens_rejected(
        |token| {
            format!(
                r#"{{"kind":"workStarted","taskId":{token},"workLabel":"w","altLabel":null,"tags":[]}}"#
            )
        },
        "scalar Int (workStarted.taskId)",
    );
}

#[test]
fn r6_scalar_int_exact_tokens_at_keyword_self() {
    // The keyword-mapped `self_: i64` site must route through the same proof.
    let json = r#"{"kind":"keywordProbe","self":9007199254740991.0,"gen":"g"}"#;
    match parse_event(json).expect("keywordProbe MAX decodes") {
        r1::R1WireEdgeEvent::KeywordProbe { self_, r#gen } => {
            assert_eq!(self_, 9_007_199_254_740_991);
            assert_eq!(r#gen, "g");
        }
        other => panic!("expected KeywordProbe, got {other:?}"),
    }
    assert_bad_tokens_rejected(
        |token| format!(r#"{{"kind":"keywordProbe","self":{token},"gen":"g"}}"#),
        "scalar Int keyword (keywordProbe.self)",
    );
}

#[test]
fn r6_option_int_exact_tokens_at_maybe_count_and_maybe() {
    for (token, want) in GOOD_TOKENS {
        let json = format!(
            r#"{{"kind":"intListProbe","nums":[1],"when_ms":1,"maybe_ms":null,"maybe_count":{token},"stamps":[]}}"#
        );
        match parse_event(&json).unwrap_or_else(|err| panic!("good token `{token}`: {err}")) {
            r1::R1WireEdgeEvent::IntListProbe { maybe_count, .. } => {
                assert_eq!(maybe_count, Some(*want), "maybe_count token `{token}`");
            }
            other => panic!("expected IntListProbe, got {other:?}"),
        }
    }
    // Explicit JSON null is the Option::None spelling.
    let json = r#"{"kind":"intListProbe","nums":[1],"when_ms":1,"maybe_ms":null,"maybe_count":null,"stamps":[]}"#;
    match parse_event(json).expect("null maybe_count decodes") {
        r1::R1WireEdgeEvent::IntListProbe { maybe_count, .. } => assert_eq!(maybe_count, None),
        other => panic!("expected IntListProbe, got {other:?}"),
    }
    assert_bad_tokens_rejected(
        |token| {
            format!(
                r#"{{"kind":"intListProbe","nums":[1],"when_ms":1,"maybe_ms":null,"maybe_count":{token},"stamps":[]}}"#
            )
        },
        "Option<Int> (intListProbe.maybe_count)",
    );

    // The second required explicit Option<Int> site (unfoldedProbe.maybe).
    let json = r#"{"kind":"unfoldedProbe","task_id":1,"grid":[],"maybe":9007199254740991.0}"#;
    match parse_event(json).expect("unfolded maybe MAX decodes") {
        r1::R1WireEdgeEvent::UnfoldedProbe { maybe, .. } => {
            assert_eq!(maybe, Some(9_007_199_254_740_991));
        }
        other => panic!("expected UnfoldedProbe, got {other:?}"),
    }
    assert_bad_tokens_rejected(
        |token| format!(r#"{{"kind":"unfoldedProbe","task_id":1,"grid":[],"maybe":{token}}}"#),
        "Option<Int> (unfoldedProbe.maybe)",
    );
}

#[test]
fn r6_list_int_exact_tokens_at_nums() {
    for (token, want) in GOOD_TOKENS {
        let json = format!(
            r#"{{"kind":"intListProbe","nums":[{token}],"when_ms":1,"maybe_ms":null,"maybe_count":0,"stamps":[]}}"#
        );
        match parse_event(&json).unwrap_or_else(|err| panic!("good list token `{token}`: {err}")) {
            r1::R1WireEdgeEvent::IntListProbe { nums, .. } => {
                assert_eq!(nums, vec![*want], "nums token `{token}`");
            }
            other => panic!("expected IntListProbe, got {other:?}"),
        }
    }
    let mixed = r#"{"kind":"intListProbe","nums":[9007199254740991.0,100e-2,1.5e1,-0.0,0e999999999],"when_ms":1,"maybe_ms":null,"maybe_count":0,"stamps":[]}"#;
    match parse_event(mixed).expect("mixed exact list decodes") {
        r1::R1WireEdgeEvent::IntListProbe { nums, .. } => {
            assert_eq!(nums, vec![9_007_199_254_740_991, 1, 15, 0, 0]);
        }
        other => panic!("expected IntListProbe, got {other:?}"),
    }
    assert_bad_tokens_rejected(
        |token| {
            format!(
                r#"{{"kind":"intListProbe","nums":[{token}],"when_ms":1,"maybe_ms":null,"maybe_count":0,"stamps":[]}}"#
            )
        },
        "List<Int> (intListProbe.nums)",
    );
}

#[test]
fn r6_list_option_int_exact_tokens_at_opt_elems() {
    for (token, want) in GOOD_TOKENS {
        let json =
            format!(r#"{{"kind":"nestedProbe","grid":[],"opt_elems":[{token}],"phases":[]}}"#);
        match parse_event(&json).unwrap_or_else(|err| panic!("good opt-elem `{token}`: {err}")) {
            r1::R1WireEdgeEvent::NestedProbe { opt_elems, .. } => {
                assert_eq!(opt_elems, vec![Some(*want)], "opt_elems token `{token}`");
            }
            other => panic!("expected NestedProbe, got {other:?}"),
        }
    }
    let json = r#"{"kind":"nestedProbe","grid":[],"opt_elems":[null,-0.0,100e-2],"phases":[]}"#;
    match parse_event(json).expect("mixed List<Option<Int>> decodes") {
        r1::R1WireEdgeEvent::NestedProbe { opt_elems, .. } => {
            assert_eq!(opt_elems, vec![None, Some(0), Some(1)]);
        }
        other => panic!("expected NestedProbe, got {other:?}"),
    }
    assert_bad_tokens_rejected(
        |token| format!(r#"{{"kind":"nestedProbe","grid":[],"opt_elems":[{token}],"phases":[]}}"#),
        "List<Option<Int>> (nestedProbe.opt_elems)",
    );
}

#[test]
fn r6_list_list_int_exact_tokens_at_grid() {
    for (token, want) in GOOD_TOKENS {
        let json =
            format!(r#"{{"kind":"nestedProbe","grid":[[{token}]],"opt_elems":[],"phases":[]}}"#);
        match parse_event(&json).unwrap_or_else(|err| panic!("good grid token `{token}`: {err}")) {
            r1::R1WireEdgeEvent::NestedProbe { grid, .. } => {
                assert_eq!(grid, vec![vec![*want]], "grid token `{token}`");
            }
            other => panic!("expected NestedProbe, got {other:?}"),
        }
    }
    let json =
        r#"{"kind":"nestedProbe","grid":[[100e-2,1.5e1],[-0.0,0e0]],"opt_elems":[],"phases":[]}"#;
    match parse_event(json).expect("nested grid decodes") {
        r1::R1WireEdgeEvent::NestedProbe { grid, .. } => {
            assert_eq!(grid, vec![vec![1, 15], vec![0, 0]]);
        }
        other => panic!("expected NestedProbe, got {other:?}"),
    }
    assert_bad_tokens_rejected(
        |token| {
            format!(r#"{{"kind":"nestedProbe","grid":[[{token}]],"opt_elems":[],"phases":[]}}"#)
        },
        "List<List<Int>> (nestedProbe.grid)",
    );
    // The same shape on unfoldedProbe.grid with its required companions.
    assert_bad_tokens_rejected(
        |token| format!(r#"{{"kind":"unfoldedProbe","task_id":1,"grid":[[{token}]],"maybe":0}}"#),
        "List<List<Int>> (unfoldedProbe.grid)",
    );
}

#[test]
fn r6_option_list_int_exact_tokens_at_maybe_nums() {
    for (token, want) in GOOD_TOKENS {
        let json = format!(r#"{{"kind":"optListProbe","maybe_nums":[{token}]}}"#);
        match parse_event(&json).unwrap_or_else(|err| panic!("good maybe_nums `{token}`: {err}")) {
            r1::R1WireEdgeEvent::OptListProbe { maybe_nums } => {
                assert_eq!(maybe_nums, Some(vec![*want]), "maybe_nums token `{token}`");
            }
            other => panic!("expected OptListProbe, got {other:?}"),
        }
    }
    let json = r#"{"kind":"optListProbe","maybe_nums":null}"#;
    match parse_event(json).expect("null maybe_nums decodes") {
        r1::R1WireEdgeEvent::OptListProbe { maybe_nums } => assert_eq!(maybe_nums, None),
        other => panic!("expected OptListProbe, got {other:?}"),
    }
    assert_bad_tokens_rejected(
        |token| format!(r#"{{"kind":"optListProbe","maybe_nums":[{token}]}}"#),
        "Option<List<Int>> (optListProbe.maybe_nums)",
    );
}

#[test]
fn r6_non_object_roots_rejected_with_expecting_text() {
    // The exact root arrays from the R6 brief.
    for root in [r#"["clearLabel"]"#, r#"["unfoldedProbe",1,[],null]"#] {
        let err = parse_event(root)
            .err()
            .unwrap_or_else(|| panic!("array root `{root}` must be rejected"));
        assert!(
            err.contains("expected a JSON object"),
            "array root `{root}` error must carry the visitor expecting text, got: {err}"
        );
    }
    // Scalar/null roots hit the same expecting message via the default Visitor
    // methods (the generated visitor only overrides visit_map).
    for root in ["123", "1.5", "\"a string\"", "true", "false", "null"] {
        let err = parse_event(root)
            .err()
            .unwrap_or_else(|| panic!("scalar root `{root}` must be rejected"));
        assert!(
            err.contains("expected a JSON object"),
            "scalar root `{root}` error must carry expecting text, got: {err}"
        );
    }
}

#[test]
fn r6_duplicate_keys_last_value_wins() {
    // Duplicate `kind`: the BTreeMap buffer inserts each RawValue and the
    // last occurrence wins, matching serde's own map iteration order.
    let json = r#"{"kind":"workStarted","kind":"retagged","tags":[]}"#;
    match parse_event(json).expect("duplicate kind decodes") {
        r1::R1WireEdgeEvent::Retagged { tags } => assert!(tags.is_empty()),
        other => panic!("last kind must win (retagged), got {other:?}"),
    }
    // Duplicate integer field: the last exact token is the boundary value.
    let json = r#"{"kind":"workStarted","taskId":1,"taskId":9007199254740991.0,"workLabel":"w","altLabel":null,"tags":[]}"#;
    match parse_event(json).expect("duplicate taskId decodes") {
        r1::R1WireEdgeEvent::WorkStarted { task_id, .. } => {
            assert_eq!(task_id, 9_007_199_254_740_991);
        }
        other => panic!("expected WorkStarted, got {other:?}"),
    }
}

#[test]
fn r6_pinned_missing_field_diagnostics() {
    let cases: &[(&str, &str)] = &[
        (
            r#"{"kind":"workStarted","taskId":1,"workLabel":"w","tags":[]}"#,
            "altLabel",
        ),
        (r#"{"kind":"optListProbe"}"#, "maybe_nums"),
        (r#"{"kind":"unfoldedProbe","task_id":1,"grid":[]}"#, "maybe"),
        (r#"{"kind":"keywordProbe","gen":"g"}"#, "self"),
        (
            r#"{"kind":"workStarted","workLabel":"w","altLabel":null,"tags":[]}"#,
            "taskId",
        ),
        (r#"{"kind":"intListProbe","nums":[]}"#, "when_ms"),
    ];
    for (json, field) in cases {
        let err = parse_event(json)
            .err()
            .unwrap_or_else(|| panic!("missing `{field}` must fail for {json}"));
        let needle = format!("missing field `{field}`");
        assert!(
            err.contains(&needle),
            "expected {needle:?} in error for {json}, got: {err}"
        );
    }
}

#[test]
fn r7_generated_artifacts_have_r7_markers_and_zero_top_level_use() {
    // Every committed FoldSpec artifact must carry the R7 kit scheme and the
    // P1#4 zero-top-level-`use` / fully-qualified-path hygiene.
    let artifacts: &[(&str, &str, &[&str])] = &[
        (
            "../../specs/generated/folds/r1_wire_edge.rs",
            "r1_wire_edge",
            &["struct R1WireEdgeEventVisitor;", "struct WireBoardVisitor;"],
        ),
        (
            "../../specs/generated/folds/session_lifecycle.rs",
            "session_lifecycle",
            &[
                "struct SessionLifecycleEventVisitor;",
                "struct SessionViewVisitor;",
            ],
        ),
        (
            "../../specs/generated/folds/task_landing.rs",
            "task_landing",
            &[
                "struct TaskLandingEventVisitor;",
                "struct LandingViewVisitor;",
            ],
        ),
    ];
    for (rel, label, visitors) in artifacts {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(rel);
        let src = std::fs::read_to_string(&path)
            .unwrap_or_else(|err| panic!("read {}: {err}", path.display()));

        // P1#4: no column-0 `use` item. Function-local
        // `use ::serde::de::Error as _;` lines are indented and allowed.
        assert!(
            !src.lines().any(|line| line.starts_with("use ")),
            "{label}: a column-0 `use` item leaked into the artifact"
        );

        // R7 kits/visitors are nested inside the hand-written Deserialize
        // impls, so no column-0 helper items may appear.
        let offenders: Vec<&str> = src
            .lines()
            .filter(|line| {
                line.starts_with("fn dsl_")
                    || line.starts_with("struct Dsl")
                    || line.starts_with("enum Dsl")
                    || line.starts_with("trait Dsl")
            })
            .collect();
        assert!(
            offenders.is_empty(),
            "{label}: column-0 generated items: {offenders:?}"
        );

        // R7 canonical kit markers (event kit unsuffixed; the per-state kit
        // is an allocator-suffixed duplicate such as `dsl_r7_pg_number_ok_0`).
        assert!(
            src.contains("fn dsl_r7_pg_number_ok("),
            "{label}: missing R7 PG admission predicate"
        );
        assert!(
            src.contains("fn dsl_r7_wire_scan("),
            "{label}: missing R7 whole-document wire scan"
        );
        assert!(
            src.contains("fn dsl_r7_exact_int("),
            "{label}: missing R7 exact-int decoder (int family present)"
        );
        assert!(
            src.contains("::serde_json::value::RawValue"),
            "{label}: missing RawValue buffer kit"
        );
        assert!(
            src.contains(
                "::std::collections::BTreeMap<::std::string::String, \
                 ::std::boxed::Box<::serde_json::value::RawValue>>"
            ),
            "{label}: missing fully-qualified field buffer map"
        );
        for visitor in *visitors {
            assert!(src.contains(visitor), "{label}: missing {visitor}");
        }

        // The R6 marker scheme and the old top-level visitor families are
        // gone.
        for gone in [
            "dsl_r6_exact_int",
            "dsl_r6_decode_t",
            "DslListVisitor",
            "DslOptionVisitor",
            "DslListSeed",
            "DslSafeIntegerVisitor",
            "dsl_deser_t",
            "dsl_check_t",
            "visit_f64",
            "deserialize_with",
        ] {
            assert!(!src.contains(gone), "{label}: old marker `{gone}` survives");
        }
    }
}

/// Locate the committed r1 artifact relative to this test crate's manifest.
fn artifact_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../specs/generated/folds/r1_wire_edge.rs")
}

/// List `deps_dir` entries whose file name starts with `prefix` and ends
/// with `.rlib`.
fn glob_rlibs(deps_dir: &Path, prefix: &str) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(deps_dir) else {
        return out;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        let is_rlib = Path::new(name)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("rlib"));
        if name.starts_with(prefix) && is_rlib {
            out.push(path);
        }
    }
    out
}

/// Sort rlib candidates newest-mtime-first so the build graph's current
/// fingerprint pair is tried before stale hashes accumulated in a warm slot.
fn sort_newest_first(paths: &mut [PathBuf]) {
    paths.sort_by(|a, b| {
        let ma = std::fs::metadata(a).and_then(|m| m.modified()).ok();
        let mb = std::fs::metadata(b).and_then(|m| m.modified()).ok();
        mb.cmp(&ma)
    });
}

#[test]
#[allow(clippy::too_many_lines)] // candidate-rlib trial loop plus embedded probe source
fn r6_bare_rustc_edition2024_compiles_artifact_with_colliding_user_visitors() {
    // The test executable lives in `<target>/debug/deps`; that directory is
    // the warm dependency dir containing the exact serde/serde_json rlibs
    // this crate was built against (works for both the per-slot
    // CARGO_TARGET_DIR and the default workspace target).
    let deps_dir = std::env::current_exe()
        .expect("current test executable path")
        .parent()
        .expect("test executable has a parent deps directory")
        .to_path_buf();

    let artifact = artifact_path()
        .canonicalize()
        .expect("generated r1 artifact exists");

    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("system clock")
        .as_nanos();
    let dir =
        std::env::temp_dir().join(format!("n252-r6-rustc-coll-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create rustc probe dir");
    let probe = dir.join("collision_probe.rs");
    let bin = dir.join("collision_probe_bin");

    // Crate-root include of the REAL generated artifact with user collision
    // names declared in the same scope first. This is the P1 #3 E0428
    // scenario under the pinned toolchain's `rustc --edition 2024`. The
    // outer template uses `r##"` because the generated probe itself contains
    // `r#"..."#` JSON raw strings.
    let source = format!(
        r##"
struct DslListVisitorT3;
struct EventMapVisitor;
struct DslSafeIntegerVisitor;
struct DslOptionVisitorT2;
struct DslListSeedT10;
fn dsl_check_t0() {{}}
fn dsl_deser_t0() {{}}

include!("{artifact}");

fn main() {{
    let ok: R1WireEdgeEvent = serde_json::from_str(
        r#"{{"kind":"workStarted","taskId":9007199254740991.0,"workLabel":"w","altLabel":null,"tags":[]}}"#,
    )
    .expect("boundary MAX decodes under bare rustc");
    match ok {{
        R1WireEdgeEvent::WorkStarted {{ task_id, .. }} => {{
            assert_eq!(task_id, 9007199254740991);
        }}
        _ => panic!("wrong variant"),
    }}
    let bad = serde_json::from_str::<R1WireEdgeEvent>(
        r#"{{"kind":"workStarted","taskId":1.00000000000000001,"workLabel":"w","altLabel":null,"tags":[]}}"#,
    );
    assert!(bad.is_err());
    assert!(bad.unwrap_err().to_string().contains("safe-integer range"));
    let arr = serde_json::from_str::<R1WireEdgeEvent>(r#"["clearLabel"]"#);
    assert!(arr.is_err());
    assert!(arr.unwrap_err().to_string().contains("expected a JSON object"));
    println!("r6-collision-rustc-ok");
}}
"##,
        artifact = artifact.display()
    );
    std::fs::write(&probe, source).expect("write collision probe source");

    let mut serde_json_candidates = glob_rlibs(&deps_dir, "libserde_json-");
    let mut serde_candidates = glob_rlibs(&deps_dir, "libserde-");
    sort_newest_first(&mut serde_json_candidates);
    sort_newest_first(&mut serde_candidates);
    assert!(
        !serde_json_candidates.is_empty(),
        "no libserde_json-*.rlib under {}",
        deps_dir.display()
    );
    assert!(
        !serde_candidates.is_empty(),
        "no libserde-*.rlib under {}",
        deps_dir.display()
    );

    let mut last_diagnostic = String::new();
    let mut verified = false;
    'combos: for serde_json_rlib in &serde_json_candidates {
        for serde_rlib in &serde_candidates {
            let compiled = Command::new("rustc")
                .args([
                    "--edition",
                    "2024",
                    probe.to_str().expect("probe path utf8"),
                    "-o",
                    bin.to_str().expect("bin path utf8"),
                    "-L",
                    &format!("dependency={}", deps_dir.display()),
                    "--extern",
                    &format!("serde={}", serde_rlib.display()),
                    "--extern",
                    &format!("serde_json={}", serde_json_rlib.display()),
                ])
                .env("TMPDIR", &dir)
                .output()
                .expect("invoke rustc edition-2024");
            if !compiled.status.success() {
                last_diagnostic = String::from_utf8_lossy(&compiled.stderr).into_owned();
                continue;
            }
            let ran = Command::new(&bin)
                .output()
                .expect("run bare-rustc collision probe");
            let stdout = String::from_utf8_lossy(&ran.stdout);
            if ran.status.success() && stdout.contains("r6-collision-rustc-ok") {
                verified = true;
                break 'combos;
            }
            last_diagnostic = format!(
                "probe binary run failed (status {:?}): {}",
                ran.status.code(),
                String::from_utf8_lossy(&ran.stderr)
            );
        }
    }

    let _ = std::fs::remove_dir_all(&dir);
    assert!(
        verified,
        "bare rustc --edition 2024 collision probe failed for every rlib combo; last diagnostic:\n{last_diagnostic}"
    );
}

// ===========================================================================
// R7 Codex R6 P1/P2 regressions (PR #449 R7): PG-first numeric admission,
// whole-wire string hygiene, hand-written state Deserialize matrix, and the
// three `rustc --edition 2024 -D warnings` artifact proofs.
// ===========================================================================

/// A workStarted payload with a raw number token embedded verbatim (the
/// decoder never sees a JS/Number coercion).
fn work_started_raw(token: &str) -> String {
    format!(
        r#"{{"kind":"workStarted","taskId":{token},"workLabel":"w","altLabel":null,"tags":[]}}"#
    )
}

/// Create a unique scratch directory under the system temp dir.
fn r7_temp_dir(tag: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("system clock")
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("{tag}-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create r7 temp dir");
    dir
}

/// Resolve the spawn-dsl CLI binary. Cargo provides `CARGO_BIN_EXE_spawn-dsl`
/// at compile time for this crate's integration tests; the workspace clippy
/// config bans runtime `std::env::var` outside the config boundary.
fn spawn_dsl_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_spawn-dsl"))
}

#[test]
fn r7_pg_numeric_limits_predicate_runs_before_safe_integer() {
    // P1#1: the exact PG17 numeric admission predicate is the FIRST stage
    // on every number token. The three diagnostic suffixes mirror
    // numeric.c's exponent/scale/weight limits.
    for (token, suffix) in [
        ("0e-16384", "(scale)"),
        ("0.0e-16383", "(scale)"),
        ("1e131072", "(weight)"),
    ] {
        let err = parse_event(&work_started_raw(token))
            .err()
            .unwrap_or_else(|| panic!("PG-reject token `{token}` must fail"));
        assert!(
            err.contains("exceeds the PostgreSQL numeric limits"),
            "token `{token}`: {err}"
        );
        assert!(
            err.contains(suffix),
            "token `{token}` expected suffix {suffix:?} in: {err}"
        );
    }

    // A million-digit significand with a huge negative exponent must be
    // rejected by the saturating-cap predicate without quadratic growth.
    let big = format!("1{}e-1000001", "0".repeat(1_000_000));
    let err = parse_event(&work_started_raw(&big)).unwrap_err();
    assert!(
        err.contains("PostgreSQL numeric limits"),
        "big1m token: {err}"
    );

    // The PG boundary zero (`dscale == 16383`) is accepted and canonical.
    let ev = parse_event(&work_started_raw("0e-16383")).expect("0e-16383 is the PG boundary");
    match ev {
        r1::R1WireEdgeEvent::WorkStarted { task_id, .. } => assert_eq!(task_id, 0),
        other => panic!("expected WorkStarted, got {other:?}"),
    }

    // `1e131071` passes the PG weight gate (weight 32767) but must die at the
    // second-stage safe-integer proof.
    let err = parse_event(&work_started_raw("1e131071")).unwrap_err();
    assert!(
        err.contains("safe-integer range"),
        "1e131071 should reach stage two: {err}"
    );

    // The four R6 BAD_TOKENS are PG-admissible and still rejected by the
    // exact safe-integer proof at every scalar site (helper covers all).
    assert_bad_tokens_rejected(work_started_raw, "R7 PG-first ordering");

    // Whole-document scan: an extreme number inside an ignored value of a
    // fieldless event is still caught (the RawValue scan runs per buffer).
    let err = parse_event(r#"{"kind":"clearLabel","ignored":0e-16384}"#).unwrap_err();
    assert!(
        err.contains("PostgreSQL numeric limits"),
        "ignored-value scan: {err}"
    );
}

#[test]
fn r8_giant_leading_zeros_exponent_1000001_decodes_to_ten() {
    // R8 P1#1 (Rust side locks the same boundary the TS clamp bug broke):
    // `0.` + 999,999 fraction zeros + `1e1000001` has fracLen=1,000,000 and
    // exp=1,000,001 -> net scale 1 after leading-zero trimming, so the exact
    // i128 decoder yields 10. The R7 PG predicate admits it (dscale clamps to
    // 0, base-10^4 weight 0, exponent 1,000,001 <= 1_073_741_823).
    let token = format!("0.{}1e1000001", "0".repeat(999_999));
    let ev = parse_event(&work_started_raw(&token))
        .unwrap_or_else(|err| panic!("giant token must decode to 10: {err}"));
    match ev {
        r1::R1WireEdgeEvent::WorkStarted { task_id, .. } => {
            assert_eq!(task_id, 10, "scale 1 normalization must produce 10");
        }
        other => panic!("expected WorkStarted, got {other:?}"),
    }
}

#[test]
fn r7_wire_string_hygiene_surrogates_and_nul() {
    // P1#2: escaped NUL inside a string literal gets the R7 diagnostic.
    let err = parse_event(r#"{"kind":"relabel","newLabel":"a\u0000b"}"#).unwrap_err();
    assert!(err.contains("NUL character"), "escaped NUL string: {err}");

    // Escaped NUL in an object key is checked explicitly.
    let err = parse_event(r#"{"kind":"clearLabel","a\u0000b":1}"#).unwrap_err();
    assert!(
        err.contains("NUL character in JSON object key"),
        "escaped NUL key: {err}"
    );

    // A literal NUL byte is fail-closed via serde_json's control-char check
    // or the R7 scanner.
    let literal_nul = "{\"kind\":\"relabel\",\"newLabel\":\"a\0b\"}";
    let err = parse_event(literal_nul).unwrap_err();
    assert!(
        err.contains("NUL") || err.contains("control character"),
        "literal NUL: {err}"
    );

    // Lone high/low surrogates and a high followed by a non-low escape can
    // never decode into a Rust String.
    for json in [
        r#"{"kind":"relabel","newLabel":"\ud800"}"#,
        r#"{"kind":"relabel","newLabel":"\udc00"}"#,
        r#"{"kind":"relabel","newLabel":"\ud800A"}"#,
    ] {
        assert!(
            parse_event(json).is_err(),
            "lone surrogate must reject: {json}"
        );
    }

    // A properly paired emoji surrogate decodes to the real Unicode char.
    let ev = parse_event(r#"{"kind":"relabel","newLabel":"😀"}"#)
        .expect("paired emoji surrogate must be accepted");
    match ev {
        r1::R1WireEdgeEvent::Relabel { new_label } => assert_eq!(new_label, "😀"),
        other => panic!("expected Relabel, got {other:?}"),
    }
}

#[test]
#[allow(clippy::too_many_lines)] // three-state matrix with many mutation cases
fn r7_three_state_structs_manual_deserialize_matrix() {
    // P1#3: all three state structs lost `#[derive(Deserialize)]` and use
    // hand-written visitors with the same buffer/key/value scan kit.

    // --- WireBoard (r1) -------------------------------------------------
    let board = r1::WireBoard::default();
    let json = serde_json::to_string(&board).expect("WireBoard serialize");
    let back: r1::WireBoard = serde_json::from_str(&json).expect("WireBoard default round trip");
    assert_eq!(board, back);

    let bad_scale = json.replacen("\"count\":0", "\"count\":0e-16384", 1);
    assert_ne!(bad_scale, json, "mutation must apply");
    let err = serde_json::from_str::<r1::WireBoard>(&bad_scale).unwrap_err();
    assert!(
        err.to_string().contains("PostgreSQL numeric limits"),
        "WireBoard PG: {err}"
    );

    let boundary: r1::WireBoard =
        serde_json::from_str(&json.replacen("\"count\":0", "\"count\":0e-16383", 1))
            .expect("WireBoard count 0e-16383");
    assert_eq!(boundary.count, 0);

    let exact_one: r1::WireBoard =
        serde_json::from_str(&json.replacen("\"count\":0", "\"count\":1.0", 1))
            .expect("WireBoard count 1.0 -> 1");
    assert_eq!(exact_one.count, 1);

    let over_safe = serde_json::from_str::<r1::WireBoard>(&json.replacen(
        "\"count\":0",
        "\"count\":9007199254740992",
        1,
    ))
    .unwrap_err();
    assert!(
        over_safe.to_string().contains("safe-integer range"),
        "WireBoard safe-int: {over_safe}"
    );

    // Every state field is required: removing `count` yields the pinned
    // missing-field diagnostic.
    let count_pair = "\"count\":0,";
    let mut stripped = json.clone();
    let start = stripped
        .find(count_pair)
        .expect("default JSON contains the count pair");
    stripped.replace_range(start..start + count_pair.len(), "");
    let err = serde_json::from_str::<r1::WireBoard>(&stripped).unwrap_err();
    assert!(
        err.to_string().contains("missing field `count`"),
        "WireBoard missing: {err}"
    );

    // A state deserialized through the manual visitor still drives apply.
    let mut parsed_board: r1::WireBoard =
        serde_json::from_str(&json).expect("reparse default board");
    let started = parse_event(&work_started_raw("7")).expect("workStarted 7");
    parsed_board.apply(&started);
    assert_eq!(parsed_board.count, 7);
    assert_eq!(parsed_board.p_count, 7);

    // --- SessionView (session_lifecycle) -------------------------------
    let view = session::SessionView::default();
    let sj = serde_json::to_string(&view).expect("SessionView serialize");
    let view_back: session::SessionView =
        serde_json::from_str(&sj).expect("SessionView round trip");
    assert_eq!(view, view_back);

    let session_pg = sj.replacen("\"active_turn\":0", "\"active_turn\":0e-16384", 1);
    assert!(
        serde_json::from_str::<session::SessionView>(&session_pg).is_err(),
        "SessionView active_turn PG gate"
    );
    let session_exact: session::SessionView =
        serde_json::from_str(&sj.replacen("\"active_turn\":0", "\"active_turn\":1.0", 1))
            .expect("SessionView active_turn 1.0");
    assert_eq!(session_exact.active_turn, 1);

    let phase_pair = "\"phase\":\"idle\",";
    let mut session_stripped = sj.clone();
    let pstart = session_stripped
        .find(phase_pair)
        .expect("default SessionView JSON contains phase idle");
    session_stripped.replace_range(pstart..pstart + phase_pair.len(), "");
    let err = serde_json::from_str::<session::SessionView>(&session_stripped).unwrap_err();
    assert!(
        err.to_string().contains("missing field `phase`"),
        "SessionView missing phase: {err}"
    );

    let turn: session::SessionLifecycleEvent =
        serde_json::from_str(r#"{"kind":"turn_started","session_id":"s1","turn":3,"at_ms":123}"#)
            .expect("turn_started decodes");
    let mut live_view = session::SessionView::default();
    live_view.apply(&turn);
    assert_eq!(live_view.active_turn, 3);
    assert_eq!(live_view.updated_at_ms, 123);
    assert!(matches!(live_view.phase, session::SessionPhase::Working));

    // --- LandingView (task_landing) ------------------------------------
    let landing = landing::LandingView::default();
    let lj = serde_json::to_string(&landing).expect("LandingView serialize");
    let landing_back: landing::LandingView =
        serde_json::from_str(&lj).expect("LandingView round trip");
    assert_eq!(landing, landing_back);

    // Option<CommitId> accepts a real 40-hex SHA through the String hygiene
    // decoder and round-trips as Some.
    let sha = "0123456789abcdef0123456789abcdef01234567";
    let with_commit = lj.replacen(
        "\"main_commit\":null",
        &format!("\"main_commit\":\"{sha}\""),
        1,
    );
    let landed_view: landing::LandingView =
        serde_json::from_str(&with_commit).expect("LandingView with commit");
    assert_eq!(landed_view.main_commit.as_deref(), Some(sha));

    let landing_pg = lj.replacen("\"updated_at_ms\":0", "\"updated_at_ms\":1e131072", 1);
    assert!(
        serde_json::from_str::<landing::LandingView>(&landing_pg).is_err(),
        "LandingView updated_at_ms PG gate"
    );

    let landed_event: landing::TaskLandingEvent = serde_json::from_str(
        r#"{"kind":"checkpoint_recorded","task_id":1,"checkpoint_seq":5,"at_ms":99}"#,
    )
    .expect("checkpoint_recorded decodes");
    let mut live_landing = landing::LandingView::default();
    live_landing.apply(&landed_event);
    assert_eq!(live_landing.latest_checkpoint_seq, 5);
    assert_eq!(live_landing.updated_at_ms, 99);
}

/// Compile a generated artifact directly as a bare
/// `rustc --edition 2024 -D warnings` library, trying newest-first warm
/// serde/serde_json rlib pairs. Returns the last diagnostic on failure.
fn bare_rustc_lib_deny_warnings(artifact: &Path, dir: &Path) -> Result<(), String> {
    let deps_dir = std::env::current_exe()
        .expect("current test executable")
        .parent()
        .expect("test executable has a parent deps directory")
        .to_path_buf();
    let out = dir.join("r7_probe_lib.rlib");
    let mut serde_json_candidates = glob_rlibs(&deps_dir, "libserde_json-");
    let mut serde_candidates = glob_rlibs(&deps_dir, "libserde-");
    sort_newest_first(&mut serde_json_candidates);
    sort_newest_first(&mut serde_candidates);
    if serde_json_candidates.is_empty() || serde_candidates.is_empty() {
        return Err(format!("no serde rlibs under {}", deps_dir.display()));
    }
    let mut last_diagnostic = String::new();
    for serde_json_rlib in &serde_json_candidates {
        for serde_rlib in &serde_candidates {
            let compiled = Command::new("rustc")
                .args([
                    "--edition",
                    "2024",
                    "-D",
                    "warnings",
                    "--crate-type",
                    "lib",
                    artifact.to_str().expect("artifact path utf8"),
                    "-o",
                    out.to_str().expect("lib output path utf8"),
                    "-L",
                    &format!("dependency={}", deps_dir.display()),
                    "--extern",
                    &format!("serde={}", serde_rlib.display()),
                    "--extern",
                    &format!("serde_json={}", serde_json_rlib.display()),
                ])
                .env("TMPDIR", dir)
                .output()
                .map_err(|err| format!("invoke rustc: {err}"))?;
            if compiled.status.success() {
                return Ok(());
            }
            last_diagnostic = String::from_utf8_lossy(&compiled.stderr).into_owned();
        }
    }
    Err(last_diagnostic)
}

/// Write `source` (an include!-based crate root with `fn main`) and compile
/// it with `rustc --edition 2024 -D warnings`; on success run the binary
/// and require `marker` on stdout. Every warm rlib pair is tried.
fn bare_rustc_include_probe_deny_warnings(
    source: &str,
    dir: &Path,
    marker: &str,
) -> Result<(), String> {
    let deps_dir = std::env::current_exe()
        .expect("current test executable")
        .parent()
        .expect("test executable has a parent deps directory")
        .to_path_buf();
    let probe = dir.join("r7_include_probe.rs");
    let bin = dir.join("r7_include_probe_bin");
    std::fs::write(&probe, source).map_err(|err| format!("write probe: {err}"))?;

    let mut serde_json_candidates = glob_rlibs(&deps_dir, "libserde_json-");
    let mut serde_candidates = glob_rlibs(&deps_dir, "libserde-");
    sort_newest_first(&mut serde_json_candidates);
    sort_newest_first(&mut serde_candidates);

    let mut last_diagnostic = String::new();
    for serde_json_rlib in &serde_json_candidates {
        for serde_rlib in &serde_candidates {
            let compiled = Command::new("rustc")
                .args([
                    "--edition",
                    "2024",
                    "-D",
                    "warnings",
                    probe.to_str().expect("probe path utf8"),
                    "-o",
                    bin.to_str().expect("bin path utf8"),
                    "-L",
                    &format!("dependency={}", deps_dir.display()),
                    "--extern",
                    &format!("serde={}", serde_rlib.display()),
                    "--extern",
                    &format!("serde_json={}", serde_json_rlib.display()),
                ])
                .env("TMPDIR", dir)
                .output()
                .map_err(|err| format!("invoke rustc: {err}"))?;
            if !compiled.status.success() {
                last_diagnostic = String::from_utf8_lossy(&compiled.stderr).into_owned();
                continue;
            }
            let ran = Command::new(&bin)
                .output()
                .map_err(|err| format!("run probe: {err}"))?;
            let stdout = String::from_utf8_lossy(&ran.stdout);
            if ran.status.success() && stdout.contains(marker) {
                return Ok(());
            }
            last_diagnostic = format!(
                "probe run failed (status {:?}): {}",
                ran.status.code(),
                String::from_utf8_lossy(&ran.stderr)
            );
        }
    }
    Err(last_diagnostic)
}

#[test]
fn r7_bare_rustc_r1_artifact_compiles_edition2024_deny_warnings() {
    // Proof 1 of 3: the committed, largest real artifact (all shape kits,
    // three? — one state, two enums, ten events) is warning-free under the
    // pinned toolchain's bare rustc with `-D warnings`.
    let dir = r7_temp_dir("n252-r7-rustc-r1");
    let artifact = artifact_path()
        .canonicalize()
        .expect("committed r1 artifact exists");
    let result = bare_rustc_lib_deny_warnings(&artifact, &dir);
    let _ = std::fs::remove_dir_all(&dir);
    result.expect("r1_wire_edge.rs must compile under rustc --edition 2024 -D warnings");
}

/// Synthetic spec that forces the Rust type-name allocator into a collision
/// (`enum R7CollideEventVisitor` vs the event visitor base) and the TS
/// token-type collision (covered by the web test).
const R7_COLLISION_SPEC: &str = r"
protocol R7Collide version 1 {
    enum DslNumToken { Alpha, Beta }
    enum R7CollideEventVisitor { One, Two }

    event collideProbe {
        n: Int;
        tok: DslNumToken;
    }

    state CollideBoard {
        count: Int = 0;
        phase: R7CollideEventVisitor = R7CollideEventVisitor.One;
    }

    fold on collideProbe {
        set count = event.n;
    }
}
";

#[test]
#[allow(clippy::too_many_lines)] // CLI generation + two rustc stages + probe source
fn r7_bare_rustc_synthetic_collision_spec_via_cli_deny_warnings() {
    // Proof 2 of 3: a CLI-generated collision artifact renames the local
    // visitor to the CamelCase-legal `R7CollideEventVisitor0`, compiles as
    // a lib AND as an include! runtime probe under `-D warnings`, and the
    // generated protocol still decodes/applies.
    let dir = r7_temp_dir("n252-r7-rustc-collision");
    let spec = dir.join("r7_name_collision.fold");
    let out_dir = dir.join("out");
    std::fs::create_dir_all(&out_dir).expect("create out dir");
    std::fs::write(&spec, R7_COLLISION_SPEC).expect("write collision spec");

    let generated = Command::new(spawn_dsl_bin())
        .args([
            "fold",
            "compile",
            spec.to_str().expect("spec path utf8"),
            "--out-dir",
            out_dir.to_str().expect("out dir utf8"),
        ])
        .output()
        .expect("invoke spawn-dsl fold compile");
    assert!(
        generated.status.success(),
        "CLI collision generation failed: {}",
        String::from_utf8_lossy(&generated.stderr)
    );

    let artifact = out_dir.join("r7_name_collision.rs");
    let src = std::fs::read_to_string(&artifact).expect("read generated collision rs");
    assert!(
        src.contains("pub enum R7CollideEventVisitor {"),
        "spec enum keeps its declared name"
    );
    assert!(
        src.contains("struct R7CollideEventVisitor0;"),
        "colliding local visitor gets the CamelCase digit suffix"
    );
    assert!(
        !src.contains("R7CollideEventVisitor_0"),
        "underscore type suffix would trip non_camel_case_types"
    );

    bare_rustc_lib_deny_warnings(&artifact.canonicalize().expect("canon"), &dir)
        .expect("collision artifact lib must pass rustc -D warnings");

    let probe = format!(
        r##"
include!("{artifact}");

fn main() {{
    let ev: R7CollideEvent = serde_json::from_str(
        r#"{{"kind":"collideProbe","n":42,"tok":"alpha"}}"#,
    )
    .expect("collideProbe decodes under bare rustc");
    let mut board = CollideBoard::default();
    board.apply(&ev);
    assert_eq!(board.count, 42);
    let en: R7CollideEventVisitor = serde_json::from_str(r#""one""#)
        .expect("spec enum decodes");
    assert!(matches!(en, R7CollideEventVisitor::One));
    let pg_bad = serde_json::from_str::<R7CollideEvent>(
        r#"{{"kind":"collideProbe","n":1e131072,"tok":"alpha"}}"#,
    );
    assert!(pg_bad.is_err());
    assert!(pg_bad
        .unwrap_err()
        .to_string()
        .contains("PostgreSQL numeric limits"));
    println!("r7-collision-rustc-ok");
}}
"##,
        artifact = artifact.display()
    );
    bare_rustc_include_probe_deny_warnings(&probe, &dir, "r7-collision-rustc-ok")
        .expect("collision include probe must compile/run under -D warnings");

    let _ = std::fs::remove_dir_all(&dir);
}

/// Synthetic no-Int spec: the conditional exact-int kit must be omitted.
const R7_HEARTBEAT_SPEC: &str = r"
protocol R7Heartbeat version 1 {
    state Alive {
        ok: Bool = false;
    }

    event ping {
    }

    fold on ping {
        set ok = true;
    }
}
";

#[test]
fn r7_bare_rustc_synthetic_heartbeat_conditional_kit_deny_warnings() {
    // Proof 3 of 3: the Heartbeat spec has no Int/TimestampMs at any depth,
    // so the emitter omits `dsl_r7_exact_int`; the artifact still compiles
    // under bare `rustc --edition 2024 -D warnings` and the ping fold runs.
    let dir = r7_temp_dir("n252-r7-rustc-heartbeat");
    let spec = dir.join("r7_heartbeat.fold");
    let out_dir = dir.join("out");
    std::fs::create_dir_all(&out_dir).expect("create out dir");
    std::fs::write(&spec, R7_HEARTBEAT_SPEC).expect("write heartbeat spec");

    let generated = Command::new(spawn_dsl_bin())
        .args([
            "fold",
            "compile",
            spec.to_str().expect("spec path utf8"),
            "--out-dir",
            out_dir.to_str().expect("out dir utf8"),
        ])
        .output()
        .expect("invoke spawn-dsl fold compile");
    assert!(
        generated.status.success(),
        "CLI heartbeat generation failed: {}",
        String::from_utf8_lossy(&generated.stderr)
    );

    let artifact = out_dir.join("r7_heartbeat.rs");
    let src = std::fs::read_to_string(&artifact).expect("read generated heartbeat rs");
    assert!(
        !src.contains("dsl_r7_exact_int"),
        "heartbeat must omit the conditional exact-int kit"
    );
    assert!(
        src.contains("dsl_r7_pg_number_ok"),
        "the PG predicate/wire scan kit is still emitted"
    );

    bare_rustc_lib_deny_warnings(&artifact.canonicalize().expect("canon"), &dir)
        .expect("heartbeat artifact lib must pass rustc -D warnings");

    let probe = format!(
        r##"
include!("{artifact}");

fn main() {{
    let ev: R7HeartbeatEvent = serde_json::from_str(r#"{{"kind":"ping"}}"#)
        .expect("ping decodes under bare rustc");
    let mut alive = Alive::default();
    assert!(!alive.ok);
    alive.apply(&ev);
    assert!(alive.ok);
    println!("r7-heartbeat-rustc-ok");
}}
"##,
        artifact = artifact.display()
    );
    bare_rustc_include_probe_deny_warnings(&probe, &dir, "r7-heartbeat-rustc-ok")
        .expect("heartbeat include probe must compile/run under -D warnings");

    let _ = std::fs::remove_dir_all(&dir);
}

/// R8 P1 #3: generate one synthetic spec through the CLI and prove the
/// artifact passes bare `rustc --edition 2024 -D warnings` both as a library
/// and as an `include!` runtime probe whose stdout contains `marker`.
fn r8_generated_artifact_rustc_proof(
    tag: &str,
    stem: &str,
    spec_src: &str,
    probe_for: impl FnOnce(&Path) -> String,
    marker: &str,
) {
    let dir = r7_temp_dir(tag);
    let spec = dir.join(format!("{stem}.fold"));
    let out_dir = dir.join("out");
    std::fs::create_dir_all(&out_dir).expect("create out dir");
    std::fs::write(&spec, spec_src).expect("write r8 collision spec");

    let generated = Command::new(spawn_dsl_bin())
        .args([
            "fold",
            "compile",
            spec.to_str().expect("spec path utf8"),
            "--out-dir",
            out_dir.to_str().expect("out dir utf8"),
        ])
        .output()
        .expect("invoke spawn-dsl fold compile");
    assert!(
        generated.status.success(),
        "CLI {stem} generation failed: {}",
        String::from_utf8_lossy(&generated.stderr)
    );

    let artifact = out_dir.join(format!("{stem}.rs"));
    bare_rustc_lib_deny_warnings(
        &artifact.canonicalize().expect("canonicalize artifact"),
        &dir,
    )
    .unwrap_or_else(|diag| panic!("{stem} artifact lib must pass rustc -D warnings:\n{diag}"));

    let probe = probe_for(&artifact);
    bare_rustc_include_probe_deny_warnings(&probe, &dir, marker).unwrap_or_else(|diag| {
        panic!("{stem} include probe must compile/run under -D warnings:\n{diag}")
    });

    let _ = std::fs::remove_dir_all(&dir);
}

/// R8 P1 #3 spec A: the State struct itself owns the bare `M` type base.
const R8_STATE_M_SPEC: &str = "protocol Demo version 1 { event ping {} state M { ok: Bool = false; } fold on ping { set ok = true; } }";

/// R8 P1 #3 spec B: `state D` and `enum M` (used by an event field and a
/// state default) collide with the Deserializer/MapAccess generic bases.
const R8_DM_SPEC: &str = r"
protocol R8Dm version 1 {
    enum M { Alpha, Beta }
    event probe {
        m: M;
        n: Int;
    }
    state D {
        x: Int = 0;
        phase: M = M.Alpha;
    }
    fold on probe {
        set x = event.n;
        set phase = event.m;
    }
}
";

#[test]
#[allow(clippy::too_many_lines)] // two specs × (lib + include probe)
fn r8_bare_rustc_generic_param_name_collisions_deny_warnings() {
    // R8 P1 #3: the hand-written Event/State Deserialize impls allocate their
    // `Deserializer` (`D`) and `MapAccess` (`M`) generic parameter names
    // through R7NameAlloc against EVERY spec identifier. Two adversarial specs
    // must therefore still compile under bare `rustc --edition 2024
    // -D warnings` and decode/apply at runtime:
    //   A. `state M` owns the bare `M` type base (the State struct itself).
    //   B. `state D` + `enum M` used as an event field and a state default.
    r8_generated_artifact_rustc_proof(
        "n252-r8-rustc-state-m",
        "r8_state_m",
        R8_STATE_M_SPEC,
        |artifact| {
            format!(
                r##"
include!("{artifact}");

fn main() {{
    let ev: DemoEvent = serde_json::from_str(r#"{{"kind":"ping"}}"#)
        .expect("ping decodes under bare rustc");
    let mut board = M::default();
    assert!(!board.ok);
    board.apply(&ev);
    assert!(board.ok);
    println!("r8-state-m-rustc-ok");
}}
"##,
                artifact = artifact.display()
            )
        },
        "r8-state-m-rustc-ok",
    );

    r8_generated_artifact_rustc_proof(
        "n252-r8-rustc-dm",
        "r8_dm",
        R8_DM_SPEC,
        |artifact| {
            format!(
                r##"
include!("{artifact}");

fn main() {{
    let ev: R8DmEvent = serde_json::from_str(
        r#"{{"kind":"probe","m":"beta","n":7}}"#,
    )
    .expect("probe decodes under bare rustc");
    let mut board = D::default();
    assert_eq!(board.x, 0);
    assert!(matches!(board.phase, M::Alpha));
    board.apply(&ev);
    assert_eq!(board.x, 7);
    assert!(matches!(board.phase, M::Beta));
    println!("r8-dm-rustc-ok");
}}
"##,
                artifact = artifact.display()
            )
        },
        "r8-dm-rustc-ok",
    );
}

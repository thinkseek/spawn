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
fn r6_generated_artifact_has_no_column0_helper_items() {
    let artifact = artifact_path();
    let src = std::fs::read_to_string(&artifact)
        .unwrap_or_else(|err| panic!("read {}: {err}", artifact.display()));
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
        "R6 generated artifact must nest all helpers inside deserialize; column-0 items: {offenders:?}"
    );
    // The new scheme markers must be present in the committed artifact.
    assert!(src.contains("fn dsl_r6_exact_int(dsl_token: &str) -> Result<i64, String>"));
    assert!(src.contains("fn dsl_r6_decode_t0(dsl_raw: &serde_json::value::RawValue)"));
    assert!(src.contains("struct R1WireEdgeEventVisitor;"));
    assert!(src.contains("BTreeMap<String, Box<serde_json::value::RawValue>>"));
    // The old top-level visitor/wrapper families are absent.
    for gone in [
        "DslListVisitor",
        "DslOptionVisitor",
        "DslListSeed",
        "DslSafeIntegerVisitor",
        "dsl_deser_t",
        "dsl_check_t",
        "visit_f64",
        "deserialize_with",
    ] {
        assert!(
            !src.contains(gone),
            "old scheme marker `{gone}` must not appear"
        );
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

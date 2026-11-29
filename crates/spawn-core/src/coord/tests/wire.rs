#![cfg(test)]

//! `spawn-context-v1` refusals: bytes that parse but are not canonical,
//! unknown fields, `null`, floats and bad values, a foreign magic line, and
//! the size caps, measured to the byte.

use std::collections::BTreeSet;

use super::golden::{edited, golden};
use super::samples::{self, PROMPTS, REGISTRY, path, sha, text};
use crate::coord::{
    Canonical, ContextBundle, CoordError, DECISION_CAP, DecisionRecord, DriftAction, DriftRecord,
    Fact, HandoffDraft, LeaseMode, LeasePath, MAGIC, RECORD_CAP, Sha256, TaskContract, Text,
    WAKE_CAP,
};

#[test]
fn bytes_that_parse_but_are_not_canonical_are_refused() {
    let mut pretty = MAGIC.to_vec();
    pretty.extend(serde_json::to_vec_pretty(&samples::contract()).expect("pretty"));
    let mut trailing = golden("task-contract.ctx").to_vec();
    trailing.push(b'\n');
    let lease_a = format!(r#"{{"path":{{"file":"{PROMPTS}"}},"mode":"exclusive"}}"#);
    let lease_b = format!(r#"{{"path":{{"file":"{REGISTRY}"}},"mode":"shared"}}"#);
    let contracts = [
        pretty,
        trailing,
        edited(
            "task-contract.ctx",
            r#"{"task":612,"revision":1,"#,
            r#"{"revision":1,"task":612,"#,
        ),
        edited(
            "task-contract.ctx",
            &format!("{lease_a},{lease_b}"),
            &format!("{lease_b},{lease_a}"),
        ),
        edited(
            "task-contract.ctx",
            &format!("{lease_a},{lease_b}"),
            &format!("{lease_a},{lease_a},{lease_b}"),
        ),
    ];
    for bytes in contracts {
        assert_eq!(
            TaskContract::decode(&bytes),
            Err(CoordError::NotCanonical),
            "{}",
            String::from_utf8_lossy(&bytes)
        );
    }
    let escaped = edited("handoff-draft.ctx", "\u{2014}", r"\u2014");
    assert_eq!(
        HandoffDraft::decode(&escaped),
        Err(CoordError::NotCanonical)
    );
    let tag_last = edited(
        "drift-main-moved.ctx",
        &format!(r#"{{"type":"rebase","paths":["{REGISTRY}"]}}"#),
        &format!(r#"{{"paths":["{REGISTRY}"],"type":"rebase"}}"#),
    );
    assert_eq!(
        DriftRecord::decode(&tag_last),
        Err(CoordError::NotCanonical)
    );
}

#[test]
fn unknown_fields_null_floats_and_bad_values_are_refused() {
    let goal = format!(r#""goal":"{}""#, samples::contract().goal.as_str());
    let prompts = format!(r#""{PROMPTS}""#);
    let parse_refusals = [
        (r#"{"task":612,"#, r#"{"task":612,"priority":1,"#),
        (r#""snapshot":"#, r#""branch":"main","snapshot":"#),
        (goal.as_str(), r#""goal":null"#),
        (r#""non_goals":["no schema change"]"#, r#""non_goals":null"#),
        (r#""task":612"#, r#""task":612.0"#),
        (r#""revision":1,"#, ""),
        (r#""name":"tests"},"#, r#""name":"tests","weight":2},"#),
        (prompts.as_str(), r#""../outside/prompts.rs""#),
        (r#""snapshot":"sha256:2b"#, r#""snapshot":"sha256:2B"#),
        (r#""goal":"Shrink"#, r#""goal":"Shr\u0000ink"#),
    ];
    for (from, to) in parse_refusals {
        let bytes = edited("task-contract.ctx", from, to);
        assert!(
            matches!(TaskContract::decode(&bytes), Err(CoordError::Parse(_))),
            "{}",
            String::from_utf8_lossy(&bytes)
        );
    }
    let empty = edited(
        "task-contract.ctx",
        r#""acceptance":[{"type":"check","name":"tests"},{"type":"scenario","name":"check-features"},{"type":"test","name":"deliver::tests::prompts"},{"type":"review"}]"#,
        r#""acceptance":[]"#,
    );
    assert!(matches!(
        TaskContract::decode(&empty),
        Err(CoordError::Parse(_))
    ));
    let no_paths = edited(
        "drift-main-moved.ctx",
        &format!(r#""paths":["{REGISTRY}"]"#),
        r#""paths":[]"#,
    );
    assert!(matches!(
        DriftRecord::decode(&no_paths),
        Err(CoordError::Parse(_))
    ));
    // A replan whose conflicts are not all among its paths is refused by
    // `Replan::new` as it parses, and so is an unknown field beside them.
    let conflicts = format!(r#""conflicts":["{PROMPTS}"]"#);
    for outside in [
        r#""conflicts":["Cargo.lock"]"#.to_string(),
        format!(r#""conflicts":["Cargo.lock","{PROMPTS}"]"#),
        format!(r#""conflicts":["{PROMPTS}"],"why":"x""#),
    ] {
        let bytes = edited("drift-sibling-touched.ctx", &conflicts, &outside);
        assert!(
            matches!(DriftRecord::decode(&bytes), Err(CoordError::Parse(_))),
            "{}",
            String::from_utf8_lossy(&bytes)
        );
    }
    let decoded = DriftRecord::decode(golden("drift-sibling-touched.ctx")).expect("decode");
    let DriftAction::Replan(replan) = &decoded.action else {
        panic!("a replan: {decoded:?}");
    };
    assert!(replan.conflicts().is_subset(replan.paths()));
    // serde skips keys beside the tag of a unit variant; the canonical check
    // refuses them.
    for (from, to) in [
        (
            r#"{"type":"registry_covers_files"}"#,
            r#"{"type":"registry_covers_files","strict":true}"#,
        ),
        (r#"{"type":"review"}"#, r#"{"type":"review","by":"owner"}"#),
    ] {
        let bytes = edited("task-contract.ctx", from, to);
        assert!(matches!(
            TaskContract::decode(&bytes),
            Err(CoordError::Parse(_) | CoordError::NotCanonical)
        ));
    }
}

#[test]
fn a_missing_or_foreign_magic_line_is_refused() {
    let json = &golden("fact.ctx")[MAGIC.len()..];
    let magics: [&[u8]; 4] = [
        b"",
        b"spawn-context-v2\n",
        b"spawn-context-v1\r\n",
        b"spawn-tree-v1\n",
    ];
    for magic in magics {
        let mut forged = magic.to_vec();
        forged.extend_from_slice(json);
        assert_eq!(Fact::decode(&forged), Err(CoordError::BadMagic));
    }
}

/// The sample contract grown with non-goals, then with goal bytes, to
/// exactly `len` encoded bytes (measured past the cap, which `encode`
/// refuses).
fn contract_of_len(len: usize) -> TaskContract {
    let encoded_len = |contract: &TaskContract| {
        MAGIC.len() + serde_json::to_vec(contract).expect("serialize").len()
    };
    let mut contract = samples::contract();
    // A full non-goal adds 203 bytes: a comma, two quotes, 200 letters.
    while encoded_len(&contract) + 203 <= len {
        contract.non_goals.push(text(&"n".repeat(200)));
    }
    let short = len - encoded_len(&contract);
    contract.goal = text(&format!("{}{}", contract.goal.as_str(), "g".repeat(short)));
    assert_eq!(encoded_len(&contract), len);
    contract
}

#[test]
fn the_record_cap_holds_exactly_and_one_byte_more_is_refused() {
    assert_eq!(
        (RECORD_CAP, DECISION_CAP, WAKE_CAP),
        (65_536, 2_048, 12_288)
    );
    let at_cap = contract_of_len(RECORD_CAP);
    let bytes = at_cap.encode().expect("a record of exactly the cap");
    assert_eq!(bytes.len(), RECORD_CAP);
    assert_eq!(TaskContract::decode(&bytes).expect("decode"), at_cap);

    let over = contract_of_len(RECORD_CAP + 1);
    let too_large = CoordError::TooLarge {
        what: "spawn-context-v1 record",
        len: RECORD_CAP + 1,
        cap: RECORD_CAP,
    };
    assert_eq!(over.encode(), Err(too_large.clone()));
    let mut forged = MAGIC.to_vec();
    forged.extend(serde_json::to_vec(&over).expect("serialize"));
    assert_eq!(TaskContract::decode(&forged), Err(too_large));
}

#[test]
fn decision_text_is_capped_at_two_kib() {
    assert!(Text::<DECISION_CAP>::new("d".repeat(DECISION_CAP)).is_ok());
    assert_eq!(
        Text::<DECISION_CAP>::new("d".repeat(DECISION_CAP + 1)),
        Err(CoordError::TooLarge {
            what: "text",
            len: DECISION_CAP + 1,
            cap: DECISION_CAP,
        })
    );
    let current = samples::decision().text.as_str().to_string();
    let at_cap = edited("decision.ctx", &current, &"d".repeat(DECISION_CAP));
    assert!(DecisionRecord::decode(&at_cap).is_ok());
    let over = edited("decision.ctx", &current, &"d".repeat(DECISION_CAP + 1));
    assert!(matches!(
        DecisionRecord::decode(&over),
        Err(CoordError::Parse(message)) if message.contains("2048-byte cap")
    ));
}

#[test]
fn sets_on_the_wire_are_sorted_like_the_types() {
    let bundle = samples::bundle();
    let bytes = bundle.encode().expect("encode");
    let decoded = ContextBundle::decode(&bytes).expect("decode");
    let tasks: Vec<i64> = decoded
        .siblings
        .iter()
        .map(|sibling| sibling.task)
        .collect();
    assert_eq!(tasks, [611, 612, 613]);
    let modes: BTreeSet<LeaseMode> = [LeaseMode::Shared, LeaseMode::Exclusive].into();
    assert_eq!(
        modes.into_iter().collect::<Vec<_>>(),
        [LeaseMode::Exclusive, LeaseMode::Shared]
    );
    let files_first: BTreeSet<LeasePath> = [
        LeasePath::Dir(path("a")),
        LeasePath::File(path("z")),
        LeasePath::File(path("b")),
    ]
    .into();
    assert_eq!(
        files_first.into_iter().collect::<Vec<_>>(),
        [
            LeasePath::File(path("b")),
            LeasePath::File(path("z")),
            LeasePath::Dir(path("a"))
        ]
    );
    let digests: Vec<String> = [sha("x"), sha("y"), sha("z")]
        .into_iter()
        .collect::<BTreeSet<Sha256>>()
        .iter()
        .map(Sha256::to_string)
        .collect();
    let mut sorted = digests.clone();
    sorted.sort();
    assert_eq!(digests, sorted, "raw-byte order is hex-text order");
}

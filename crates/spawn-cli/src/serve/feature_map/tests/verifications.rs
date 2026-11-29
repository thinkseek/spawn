#![cfg(test)]

use serde_json::json;

use super::{derive, facts_of, mission, spec};

/// A verification at exactly the landing's millisecond is not after it
/// (strict `>`), so it verifies nothing.
#[test]
fn a_verification_at_the_landing_time_does_not_verify_it() {
    let landings =
        vec![json!({"mission": 4, "objective": 2, "task": 20, "landed_ms": 100, "event": 102})];
    let verifications = vec![json!({"mission": 4, "objective": 2, "result": "pass",
                                    "by": "lead", "how": "looked", "at_ms": 100,
                                    "event": 103})];
    let facts = facts_of(&landings, &verifications, &[], &[]);
    let feature = derive(&spec("same", &[2]), &mission(), &facts);
    assert_eq!(feature["state"], "implemented", "{feature}");
    assert_eq!(feature["verified"], false);
    assert!(
        feature["gaps"]
            .as_array()
            .unwrap()
            .iter()
            .any(|gap| gap["kind"] == "unverified" && gap["objectives"] == json!([2])),
        "{feature}"
    );
    assert_eq!(feature["evidence"]["verifications"][0]["result"], "none");
}

/// Two verifications in one millisecond: the later event decides, not
/// the order the records arrive in (`checks_of`'s `event` tie-break).
#[test]
fn the_later_event_decides_when_two_verifications_share_a_millisecond() {
    let landings =
        vec![json!({"mission": 4, "objective": 2, "task": 20, "landed_ms": 100, "event": 102})];
    let verifications = vec![
        json!({"mission": 4, "objective": 2, "result": "fail", "by": "lead",
               "how": "looked", "at_ms": 300, "event": 302}),
        json!({"mission": 4, "objective": 2, "result": "pass", "by": "lead",
               "how": "looked", "at_ms": 300, "event": 301}),
    ];
    let facts = facts_of(&landings, &verifications, &[], &[]);
    let feature = derive(&spec("tie", &[2]), &mission(), &facts);
    assert_eq!(feature["verified"], false, "{feature}");
    assert!(
        feature["gaps"]
            .as_array()
            .unwrap()
            .iter()
            .any(|gap| gap["kind"] == "verification_failed" && gap["objectives"] == json!([2])),
        "{feature}"
    );
}

/// A pass recorded before the landing verifies nothing: the newest
/// verification after the landing is the one that counts.
#[test]
fn only_a_verification_after_the_landing_verifies_it() {
    let landings =
        vec![json!({"mission": 4, "objective": 2, "task": 20, "landed_ms": 300, "event": 302})];
    let verifications = vec![json!({"mission": 4, "objective": 2, "result": "pass",
                                    "by": "lead", "how": "looked", "at_ms": 200, "event": 202})];
    let facts = facts_of(&landings, &verifications, &[], &[]);
    let feature = derive(&spec("late", &[2]), &mission(), &facts);
    assert_eq!(feature["state"], "implemented", "{feature}");
    assert_eq!(feature["verified"], false);
    assert!(
        feature["gaps"]
            .as_array()
            .unwrap()
            .iter()
            .any(|gap| gap["kind"] == "unverified"),
        "{feature}"
    );
    assert_eq!(feature["evidence"]["verifications"][0]["result"], "none");
}

/// The newest verification decides: a later fail does not let an older
/// pass verify the landing, whatever order the records arrive in.
#[test]
fn the_newest_verification_decides() {
    let landings =
        vec![json!({"mission": 4, "objective": 2, "task": 20, "landed_ms": 100, "event": 102})];
    let verifications = vec![
        json!({"mission": 4, "objective": 2, "result": "pass", "by": "lead",
               "how": "looked", "at_ms": 300, "event": 301}),
        json!({"mission": 4, "objective": 2, "result": "fail", "by": "lead",
               "how": "looked", "at_ms": 400, "event": 402}),
    ];
    let facts = facts_of(&landings, &verifications, &[], &[]);
    let feature = derive(&spec("two", &[2]), &mission(), &facts);
    assert_eq!(feature["state"], "implemented", "{feature}");
    assert_eq!(feature["verified"], false);
    assert!(
        feature["gaps"]
            .as_array()
            .unwrap()
            .iter()
            .any(|gap| gap["kind"] == "verification_failed" && gap["objectives"] == json!([2])),
        "{feature}"
    );
}

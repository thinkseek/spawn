#![cfg(test)]

use serde_json::{Value, json};

use super::{derive, facts_of, mission, parse_mapping, spec};

/// The four states are four different pieces of evidence: an accepted
/// task is not implemented, a landing is not verified, a pass is not
/// live, and a deploy after the landing is. The booleans stay separate:
/// a live capability can be unverified.
#[test]
fn planned_implemented_verified_and_live_never_collapse() {
    // The one deploy came after 3's and 4's landings, before 2's.
    let landings = vec![
        json!({"mission": 4, "objective": 2, "task": 20, "landed_ms": 300, "event": 302, "brief": ""}),
        json!({"mission": 4, "objective": 3, "task": 30, "landed_ms": 200, "event": 202, "brief": ""}),
        json!({"mission": 4, "objective": 4, "task": 40, "landed_ms": 100, "event": 102, "brief": ""}),
    ];
    let verifications = vec![
        json!({"mission": 4, "objective": 2, "result": "pass", "by": "lead", "how": "looked",
               "at_ms": 350, "event": 352}),
        json!({"mission": 4, "objective": 4, "result": "pass", "by": "lead", "how": "looked",
               "at_ms": 150, "event": 152}),
    ];
    let deployments = vec![
        json!({"event": 400, "at_ms": 250, "ok": true, "head": "d".repeat(40), "by": "landing",
               "reason": ""}),
    ];
    let facts = facts_of(&landings, &verifications, &deployments, &[]);
    let planned = derive(&spec("p", &[1]), &mission(), &facts);
    assert_eq!(planned["state"], "planned");
    assert_eq!(planned["implemented"], false);
    // An accepted task of a gated mission is still in flight, not landed.
    let accepted = derive(&spec("a", &[5]), &mission(), &facts);
    assert_eq!(accepted["state"], "planned");
    assert_eq!(accepted["implemented"], false);
    let verified = derive(&spec("v", &[2]), &mission(), &facts);
    assert_eq!(verified["state"], "verified");
    assert_eq!(verified["live"], false, "a pass is not a deploy");
    let live_unverified = derive(&spec("u", &[3]), &mission(), &facts);
    assert_eq!(live_unverified["state"], "live");
    assert_eq!(
        live_unverified["verified"], false,
        "a deploy ships work nobody has verified"
    );
    let live = derive(&spec("l", &[4]), &mission(), &facts);
    assert_eq!(live["state"], "live");
    assert_eq!(live["verified"], true);
    assert_eq!(live["evidence"]["deploy"]["event"], 400);

    // The iteration layer is not the evidence state. A task in flight is
    // iterating whatever the evidence says; verified with nothing in flight
    // and nothing blocking it is stable; the rest still wants work.
    assert_eq!(accepted["iteration"], "iterating", "{accepted}");
    assert_eq!(planned["iteration"], "pending", "{planned}");
    assert_eq!(verified["iteration"], "stable", "{verified}");
    assert_eq!(live["iteration"], "stable", "{live}");
    assert_eq!(
        live_unverified["iteration"], "pending",
        "shipped but never verified still wants verification: {live_unverified}"
    );
}

/// A capability is only as far as its least advanced objective: one that
/// never landed holds the capability at planned (a live sibling does not
/// lift it), and one that landed without a pass holds it at implemented.
#[test]
fn a_capability_is_only_as_far_as_its_least_advanced_objective() {
    let landings = vec![
        json!({"mission": 4, "objective": 1, "task": 20, "landed_ms": 100, "event": 102}),
        json!({"mission": 4, "objective": 2, "task": 20, "landed_ms": 300, "event": 302}),
    ];
    let verifications = vec![json!({"mission": 4, "objective": 1, "result": "pass",
                                    "by": "lead", "how": "looked", "at_ms": 150, "event": 152})];
    let deployments = vec![json!({"event": 400, "at_ms": 400, "ok": true,
                                  "head": "d".repeat(40), "by": "landing", "reason": ""})];
    let facts = facts_of(&landings[..1], &verifications, &deployments, &[]);
    // 1 landed and verified; 2 never landed. The capability is planned,
    // not live on 1's evidence.
    let never_landed = derive(&spec("multi", &[1, 2]), &mission(), &facts);
    assert_eq!(never_landed["state"], "planned", "{never_landed}");
    assert_eq!(never_landed["implemented"], false);
    assert_eq!(never_landed["verified"], false);
    assert!(
        never_landed["gaps"]
            .as_array()
            .unwrap()
            .iter()
            .any(|gap| gap["kind"] == "not_landed" && gap["objectives"] == json!([2])),
        "{never_landed}"
    );
    // Both landed; only 1 has a pass, and nothing shipped. The lowest
    // state is implemented: 1's pass does not verify 2.
    let facts = facts_of(&landings, &verifications, &[], &[]);
    let unverified = derive(&spec("multi", &[1, 2]), &mission(), &facts);
    assert_eq!(unverified["state"], "implemented", "{unverified}");
    assert_eq!(unverified["verified"], false);
    assert!(
        unverified["gaps"]
            .as_array()
            .unwrap()
            .iter()
            .any(|gap| gap["kind"] == "unverified" && gap["objectives"] == json!([2])),
        "{unverified}"
    );
}

/// A capability that names no objective is planned: there is nothing to
/// land, verify or deploy. The emptiness must not let `all` over an empty
/// list (and its vacuously passing checks) call such a capability live.
#[test]
fn a_capability_with_no_objective_is_planned() {
    let specs = parse_mapping(
        &json!({"features": [{"id": "sources-only", "title": "Sources only",
                              "sources": [{"kind": "issue", "ref": "63"}]}]}),
        4,
    )
    .expect("a mapping of identities only");
    let deployments = vec![json!({"event": 400, "at_ms": 400, "ok": true,
                                  "head": "d".repeat(40), "by": "landing", "reason": ""})];
    let facts = facts_of(&[], &[], &deployments, &[]);
    let feature = derive(&specs[0], &mission(), &facts);
    assert_eq!(feature["state"], "planned", "{feature}");
    assert_eq!(feature["implemented"], false);
    assert_eq!(feature["verified"], false);
    assert_eq!(feature["live"], false);
    assert!(
        feature["gaps"]
            .as_array()
            .unwrap()
            .iter()
            .any(|gap| gap["kind"] == "no_objective"),
        "{feature}"
    );
    assert_eq!(feature["evidence"]["deploy"], Value::Null);
}

/// R6 of the 11-30 capability map audit: a planned capability whose
/// provenance names a task (`cap-feature-map-status` names tasks 488, 492
/// and 494 of mission 7, a slice names `slice-a`) had its work assigned, so
/// the map never says "no task has ever been assigned for it"; one whose
/// provenance names none still says so.
#[test]
fn a_task_the_provenance_names_is_never_called_unassigned() {
    let specs = parse_mapping(
        &json!({"schema_version": 1, "features": [
            {"id": "cap-tasked", "title": "Tasked", "kind": "capability",
             "provenance": {"tasks": ["488", "492"]}},
            {"id": "slice-tasked", "title": "Sliced", "kind": "slice",
             "provenance": {"tasks": ["slice-a"]}},
            {"id": "cap-untasked", "title": "Untasked", "kind": "capability",
             "provenance": {"tasks": []}}
        ]}),
        4,
    )
    .expect("a registry");
    let facts = facts_of(&[], &[], &[], &[]);
    let gaps = |id: &str| -> Vec<String> {
        let spec = specs.iter().find(|spec| spec.id == id).expect("the card");
        let feature = derive(spec, &mission(), &facts);
        assert_eq!(feature["state"], "planned", "{feature}");
        feature["gaps"]
            .as_array()
            .unwrap()
            .iter()
            .map(|gap| gap["kind"].as_str().unwrap().to_string())
            .collect()
    };
    assert_eq!(gaps("cap-tasked"), vec!["no_objective"]);
    assert_eq!(gaps("slice-tasked"), vec!["no_objective"]);
    assert_eq!(gaps("cap-untasked"), vec!["no_objective", "no_task"]);
}

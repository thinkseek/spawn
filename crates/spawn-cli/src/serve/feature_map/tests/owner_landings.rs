#![cfg(test)]

use serde_json::{Value, json};

use super::{
    Facts, GatedFileLanding, OWNER_DEPLOYED_AT_MS, OWNER_LANDED_AT_MS, OWNER_LANDED_COMMIT, Spec,
    deploy_at, derive, facts_of, mission, owner_landing_at, spec,
};

fn file_spec(id: &str, kind: &str, files: &[&str]) -> Spec {
    Spec {
        kind: kind.to_string(),
        files: files.iter().map(|path| (*path).to_string()).collect(),
        ..spec(id, &[])
    }
}

/// [`facts_of`] with each mission's owner landings per file.
fn facts_owned<'a>(
    deployments: &'a [Value],
    owner: &'a std::collections::BTreeMap<
        i64,
        std::collections::BTreeMap<String, GatedFileLanding>,
    >,
) -> Facts<'a> {
    Facts {
        owner_file_landings: owner,
        ..facts_of(&[], &[], deployments, &[])
    }
}

/// The kinds of a derived row's gaps, in order.
fn gap_kinds(feature: &Value) -> Vec<String> {
    feature["gaps"]
        .as_array()
        .unwrap()
        .iter()
        .map(|gap| gap["kind"].as_str().unwrap().to_string())
        .collect()
}

/// A capability that names no objective, one of whose code files (and
/// not its doc) went through the gated owner landing 453cc1413.
fn owner_landed_capability() -> (
    std::collections::BTreeMap<i64, std::collections::BTreeMap<String, GatedFileLanding>>,
    Spec,
) {
    let owner = owner_landing_at("crates/spawn-cli/src/serve/feature_map.rs");
    let capability = file_spec(
        "cap-owner-landed",
        "capability",
        &[
            "crates/spawn-cli/src/serve/feature_map.rs",
            "docs/feature-map/README.md",
        ],
    );
    (owner, capability)
}

/// A capability that names no objective is implemented by a gated owner
/// landing of one of its deliverable files, and never verified or
/// complete by it: its gap says it shipped unverified (not "no
/// objective"), with the landing as evidence and native provenance.
#[test]
fn an_owner_landed_capability_is_implemented_with_its_landing_as_evidence() {
    let (owner, capability) = owner_landed_capability();
    let landed = derive(&capability, &mission(), &facts_owned(&[], &owner));
    assert_eq!(landed["state"], "implemented", "{landed}");
    assert_eq!(landed["implemented"], true);
    assert_eq!(landed["planned"], false);
    assert_eq!(landed["verified"], false);
    assert_eq!(landed["live"], false);
    assert_eq!(landed["complete"], false);
    let kinds = gap_kinds(&landed);
    assert!(kinds.contains(&"unverified".to_string()), "{landed}");
    assert!(kinds.contains(&"no_deploy_record".to_string()), "{landed}");
    assert!(!kinds.contains(&"no_objective".to_string()), "{landed}");
    assert!(!kinds.contains(&"no_task".to_string()), "{landed}");
    let unverified = landed["gaps"]
        .as_array()
        .unwrap()
        .iter()
        .find(|gap| gap["kind"] == "unverified")
        .unwrap();
    let detail = unverified["detail"].as_str().unwrap();
    assert!(
        detail.contains("gated owner landing 453cc14134a1"),
        "{detail}"
    );
    assert!(detail.contains("no objective verification"), "{detail}");
    assert_eq!(unverified["objectives"], json!([]));
    let evidence = &landed["evidence"];
    assert_eq!(evidence["newest_landing_at_ms"], OWNER_LANDED_AT_MS);
    assert_eq!(
        evidence["landings"],
        json!([{"kind": "owner_landing", "objective": null, "task": null, "event": 230_404,
                "at_ms": OWNER_LANDED_AT_MS, "commit": OWNER_LANDED_COMMIT, "base": null,
                "request": 230_398, "reason": "Fix GitHub Issue #75"}])
    );
    let sources = landed["sources"].as_array().unwrap();
    let landing_source = sources
        .iter()
        .find(|source| source["ref"] == "owner-landing:230404")
        .expect("the landing record is a native source");
    assert_eq!(landing_source["native"], true);
    assert_eq!(landing_source["linked"], true);
    assert!(
        sources.iter().any(
            |source| source["ref"] == format!("commit:{OWNER_LANDED_COMMIT}")
                && source["linked"] == true
        ),
        "{landed}"
    );
}

/// An owner-landed capability is live once a successful deploy finished
/// after its landing (not one at the landing's own millisecond), still
/// unverified and never complete; a mission no deploy ships never is.
#[test]
fn an_owner_landed_capability_is_live_only_after_a_later_deploy() {
    let (owner, capability) = owner_landed_capability();
    // A deploy at the landing's own millisecond does not ship it.
    let at_landing = [deploy_at(OWNER_LANDED_AT_MS)];
    let same = derive(&capability, &mission(), &facts_owned(&at_landing, &owner));
    assert_eq!(same["state"], "implemented", "{same}");
    assert!(
        gap_kinds(&same).contains(&"not_deployed".to_string()),
        "{same}"
    );

    // The deploy that finished after the landing ships it: live, still
    // unverified, never complete.
    let after_landing = [deploy_at(OWNER_DEPLOYED_AT_MS)];
    let live = derive(
        &capability,
        &mission(),
        &facts_owned(&after_landing, &owner),
    );
    assert_eq!(live["state"], "live", "{live}");
    assert_eq!(live["implemented"], true);
    assert_eq!(live["live"], true);
    assert_eq!(live["verified"], false);
    assert_eq!(live["complete"], false);
    assert_eq!(live["unowned"], false);
    assert_eq!(live["evidence"]["deploy"]["at_ms"], OWNER_DEPLOYED_AT_MS);
    assert!(
        gap_kinds(&live).contains(&"unverified".to_string()),
        "{live}"
    );
    assert!(
        !gap_kinds(&live).contains(&"not_deployed".to_string()),
        "{live}"
    );
    assert!(
        live["sources"]
            .as_array()
            .unwrap()
            .iter()
            .any(|source| source["ref"] == "deploy:230500"),
        "{live}"
    );

    // A mission no deploy ships is never live on an owner landing.
    let mut unshipped = mission();
    unshipped["shipped_by_deploy"] = json!(false);
    let elsewhere = derive(
        &capability,
        &unshipped,
        &facts_owned(&after_landing, &owner),
    );
    assert_eq!(elsewhere["state"], "implemented", "{elsewhere}");
    assert!(gap_kinds(&elsewhere).contains(&"live_not_observable".to_string()));
}

/// A research initiative and a domain stay planned when an owner landing
/// touched their files: research is not a deliverable, and a domain rolls
/// up from its children. A capability of documentation only delivers its
/// documents, so a landing of them implements it. A capability that names
/// objectives keeps its objective derivation whatever landed its files.
#[test]
fn research_domain_and_objective_capabilities_ignore_owner_landings() {
    let mut owner = owner_landing_at("docs/research/notes.md");
    let files = owner.get_mut(&4).unwrap();
    let landing = files["docs/research/notes.md"].clone();
    for path in ["README.md", "rsi/notes.txt", "crates/spawn-core/src/lib.rs"] {
        files.insert(path.to_string(), landing.clone());
    }
    let after_landing = [deploy_at(OWNER_DEPLOYED_AT_MS)];
    let facts = facts_owned(&after_landing, &owner);
    let research = file_spec(
        "research-owner",
        "research-initiative",
        &["docs/research/notes.md", "crates/spawn-core/src/lib.rs"],
    );
    let domain = file_spec("domain-owner", "domain", &["crates/spawn-core/src/lib.rs"]);
    for spec in [&research, &domain] {
        let feature = derive(spec, &mission(), &facts);
        assert_eq!(feature["state"], "planned", "{feature}");
        assert_eq!(feature["implemented"], false, "{feature}");
        assert_eq!(feature["evidence"]["landings"], json!([]), "{feature}");
        assert!(
            feature["gaps"]
                .as_array()
                .unwrap()
                .iter()
                .any(|gap| gap["kind"] == "no_objective"),
            "{feature}"
        );
    }
    let doc_only = file_spec(
        "docs-owner",
        "capability",
        &["docs/research/notes.md", "README.md", "rsi/notes.txt"],
    );
    let feature = derive(&doc_only, &mission(), &facts);
    assert_eq!(feature["state"], "live", "{feature}");
    assert_eq!(feature["evidence"]["landings"][0]["kind"], "owner_landing");
    // Code beside its doc: only the code is delivered, so a landing of the
    // doc alone implements nothing.
    let doc_owner = owner_landing_at("docs/research/notes.md");
    let doc_facts = facts_owned(&after_landing, &doc_owner);
    let code_and_doc = file_spec(
        "code-owner",
        "capability",
        &["docs/research/notes.md", "crates/spawn-cli/src/main.rs"],
    );
    let feature = derive(&code_and_doc, &mission(), &doc_facts);
    assert_eq!(feature["state"], "planned", "{feature}");
    // Objective 1 never landed: the owner landing of its file does not
    // lift it.
    let with_objective = Spec {
        files: vec!["crates/spawn-core/src/lib.rs".to_string()],
        ..spec("objective-backed", &[1])
    };
    let feature = derive(&with_objective, &mission(), &facts);
    assert_eq!(feature["state"], "planned", "{feature}");
    assert!(
        feature["gaps"]
            .as_array()
            .unwrap()
            .iter()
            .any(|gap| gap["kind"] == "not_landed" && gap["objectives"] == json!([1])),
        "{feature}"
    );
}

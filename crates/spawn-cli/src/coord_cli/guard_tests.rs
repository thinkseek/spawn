//! The context plane's guards without a database: a read by digest
//! reaches only the `context` namespace, and damage is an error that
//! removes nothing;
//! a contract with credential-shaped text keeps nothing in the store; and
//! every input is read within its cap, a protected list only inside the
//! contract's directory.

use std::collections::BTreeSet;
use std::os::unix::fs::PermissionsExt;

use spawn_core::coord::{Canonical, ContextBundle, RECORD_CAP, Sha256, TaskContract, Text};

use super::decide::decision;
use super::input::{ContractInput, read_capped};
use super::revision::keep_checked;
use crate::Flags;
use crate::coord_store::bundle::Folded;
use crate::coord_store::cas::{ContextCas, digest_of};

const CONTRACT: &[u8] = include_bytes!("../../../spawn-core/testdata/context-v1/task-contract.ctx");

/// A directory under the system's temporary one, removed when dropped.
struct Scratch(std::path::PathBuf);

impl Scratch {
    fn new(name: &str) -> Self {
        let path =
            std::env::temp_dir().join(format!("spawn-coord-guard-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("a scratch directory");
        Self(path)
    }

    fn raw(&self) -> spawn_cas::Store {
        spawn_cas::Store::open(self.0.join("cas")).expect("a store")
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn a_read_by_digest_reaches_the_context_namespace_only() {
    let scratch = Scratch::new("namespace");
    let raw = scratch.raw();
    let cas = ContextCas::new(scratch.raw());
    // A D6 blob, stored by another namespace only.
    let blob = raw.put_bytes("blob", b"fn main() {}\n").expect("a blob");
    let sha: Sha256 = blob.to_string().parse().expect("a digest");
    assert_eq!(
        cas.get(&sha).expect("read"),
        None,
        "never read through here"
    );
    assert!(
        !raw.access_path(spawn_cas::NS_CONTEXT, &blob).exists(),
        "and no use of it recorded in context"
    );
    // Damaged, shared with a persistent namespace or not: an error, and
    // the object is never unlinked from here, so a use another namespace
    // records, or a copy another writer publishes, meanwhile is never lost.
    let shared = cas.put_bytes(b"shared bytes").expect("put");
    raw.put_bytes("blob", b"shared bytes").expect("shared");
    let alone = cas.put_bytes(b"context bytes").expect("put");
    for digest in [shared, alone] {
        let object = raw.object_path(&digest_of(&digest));
        std::fs::set_permissions(&object, std::fs::Permissions::from_mode(0o644)).expect("chmod");
        std::fs::write(&object, b"damaged").expect("damage it");
        assert!(cas.get(&digest).is_err(), "{digest} is damaged");
        assert_eq!(
            std::fs::read(&object).expect("still there"),
            b"damaged",
            "{digest} is left as it is"
        );
    }
    assert!(
        raw.access_path("blob", &digest_of(&shared)).exists(),
        "and another namespace's use of it stays"
    );
}

/// The golden contract with `goal`.
fn contract(goal: &str) -> TaskContract {
    let mut contract = TaskContract::decode(CONTRACT).expect("the golden contract");
    contract.goal = Text::new(goal).expect("a goal");
    contract
}

fn bundle() -> ContextBundle {
    ContextBundle {
        mission: 7,
        through_event: 1,
        goal: Sha256::of(b"the mission"),
        invariants: BTreeSet::new(),
        facts: BTreeSet::new(),
        decisions: BTreeSet::new(),
        siblings: BTreeSet::new(),
    }
}

/// [`bundle`], folded with no facts.
fn folded() -> Folded {
    Folded {
        bundle: bundle(),
        facts: std::collections::BTreeMap::new(),
        decisions: std::collections::BTreeMap::new(),
        omitted: crate::coord_store::bundle::Omitted::default(),
    }
}

#[test]
fn a_contract_with_credential_shaped_text_keeps_nothing_in_the_store() {
    let scratch = Scratch::new("credential");
    let cas = ContextCas::new(scratch.raw());
    let leaky = contract("deploy with PGPASSWORD=s3cretvalue psql");
    let refused = keep_checked(&cas, &leaky, &folded(), None);
    assert!(
        matches!(&refused, Err(refusal) if refusal_text(refusal).contains("credential")),
        "refused"
    );
    let raw = scratch.raw();
    for digest in [
        leaky.digest().expect("a digest"),
        bundle().digest().expect("a digest"),
    ] {
        assert!(!raw.has(&digest_of(&digest)), "{digest} was never kept");
    }
    let clean = contract("Shrink the start prompt");
    let kept = keep_checked(&cas, &clean, &folded(), None).unwrap_or_default();
    assert_eq!(
        kept,
        [bundle().digest().expect("a digest")],
        "the bundle, before the record"
    );
    assert!(
        !raw.has(&digest_of(&clean.digest().expect("a digest"))),
        "the contract's own bytes wait for its record"
    );
}

/// What a refusal says.
fn refusal_text(refusal: &super::revision::Refusal) -> String {
    match refusal {
        super::revision::Refusal::Collision(text) | super::revision::Refusal::Other(text) => {
            text.clone()
        }
    }
}

#[test]
fn every_input_is_read_within_its_cap() {
    let over = vec![b' '; RECORD_CAP + 1];
    assert!(read_capped(&over[..], RECORD_CAP, "it").is_err());
    assert_eq!(
        read_capped(&b"small"[..], RECORD_CAP, "it"),
        Ok(b"small".to_vec())
    );
    let scratch = Scratch::new("caps");
    let file = scratch.0.join("contract.json");
    std::fs::write(&file, &over).expect("an oversized file");
    assert!(ContractInput::read(&file).is_err());
    let words: Vec<String> = ["--about", "fleet", "--text", "-"]
        .map(String::from)
        .to_vec();
    let flags = Flags::parse(&words).expect("flags");
    assert!(
        decision(&flags, &mut &over[..]).is_err(),
        "stdin past the cap"
    );
    std::fs::write(scratch.0.join("text"), &over).expect("an oversized text");
    let words: Vec<String> = ["--about", "fleet", "--text-file"]
        .into_iter()
        .map(String::from)
        .chain([scratch.0.join("text").display().to_string()])
        .collect();
    let flags = Flags::parse(&words).expect("flags");
    assert!(
        decision(&flags, &mut std::io::empty()).is_err(),
        "a file past the cap"
    );
}

#[test]
fn a_protected_list_is_read_only_inside_the_contracts_directory() {
    let scratch = Scratch::new("confined");
    let dir = scratch.0.join("contracts");
    std::fs::create_dir_all(&dir).expect("the contract's directory");
    std::fs::write(scratch.0.join("outside"), b"web/\n").expect("a list outside");
    std::fs::write(dir.join("protected"), b"web/\n").expect("a list inside");
    std::os::unix::fs::symlink(scratch.0.join("outside"), dir.join("linked")).expect("a symlink");
    let named = |path: &str| {
        ContractInput::parse(format!(r#"{{"goal": "x", "protected": "{path}"}}"#).as_bytes())
            .expect("a contract file")
    };
    assert!(
        named("protected")
            .protected_bytes(&dir)
            .expect("read")
            .is_some()
    );
    let outside = scratch.0.join("outside").display().to_string();
    for path in [outside.as_str(), "../outside", "linked", "missing"] {
        assert!(named(path).protected_bytes(&dir).is_err(), "{path}");
    }
}

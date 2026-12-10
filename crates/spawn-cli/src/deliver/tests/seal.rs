#![cfg(test)]

//! Sealing a worker's draft: digests come from the commit's tree, never
//! from the worker, and a stale contract, a missing or non-file path, a
//! path out of the tree, a forged blob and a packet over its cap are
//! refused.

use std::collections::{BTreeMap, BTreeSet};

use spawn_core::coord::{
    Canonical, Evidence, HandoffDraft, HandoffPacket, MAGIC, RepoPath, Sha256,
};
use spawn_core::id::CommitId;

use super::super::seal::{
    CommitView, Entry, HandoffPreflight, SealRefusal, Sealing, parse_draft, preflight,
    preflight_file, seal,
};

const DRAFT: &[u8] = include_bytes!("../../../../spawn-core/testdata/context-v1/handoff-draft.ctx");

/// The file the golden draft cites and produces.
const PROMPTS: &str = "crates/spawn-cli/src/deliver/prompts.rs";

/// A commit's tree, by path, and the blobs the store holds intact.
#[derive(Default)]
pub(super) struct FakeTree {
    pub(super) entries: BTreeMap<String, Entry>,
    pub(super) intact: BTreeSet<Sha256>,
}

impl FakeTree {
    /// A tree holding the files `paths`, each blob intact.
    pub(super) fn with_files(paths: &[&str]) -> Self {
        let mut tree = Self::default();
        for path in paths {
            let blob = Sha256::of(path.as_bytes());
            tree.entries.insert((*path).to_string(), Entry::Blob(blob));
            tree.intact.insert(blob);
        }
        tree
    }
}

impl CommitView for FakeTree {
    fn entry(&self, path: &RepoPath) -> Result<Option<Entry>, String> {
        Ok(self.entries.get(path.as_str()).copied())
    }

    fn blob_verifies(&self, digest: &Sha256) -> Result<bool, String> {
        Ok(self.intact.contains(digest))
    }
}

fn draft() -> HandoffDraft {
    HandoffDraft::decode(DRAFT).expect("the golden draft")
}

fn path(text: &str) -> RepoPath {
    RepoPath::new(text).expect("a path")
}

fn sealing(touched: &[&str]) -> Sealing {
    Sealing {
        task: 612,
        contract: draft().contract,
        commit: CommitId::new("c41a2b3d4e5f60718293a4b5c6d7e8f901234567").expect("a commit"),
        touched: touched.iter().copied().map(path).collect(),
    }
}

#[test]
fn a_sealed_packet_reads_its_digests_from_the_tree_and_binds_its_evidence() {
    let tree = FakeTree::with_files(&[PROMPTS]);
    let (packet, digest) = seal(draft(), sealing(&[PROMPTS, "docs/x.md"]), &tree).expect("sealed");
    let blob = Sha256::of(PROMPTS.as_bytes());
    assert_eq!(packet.task, 612);
    assert_eq!(
        packet.commit.as_str(),
        "c41a2b3d4e5f60718293a4b5c6d7e8f901234567"
    );
    assert_eq!(packet.artifacts.len(), 1);
    assert_eq!(packet.artifacts[0].blob, blob);
    assert_eq!(
        packet.touched,
        [path(PROMPTS), path("docs/x.md")].into_iter().collect(),
        "touched is the caller's Merkle diff, nothing the worker said"
    );
    match &packet.facts[0].evidence {
        Evidence::Blob { blob: sealed, .. } => assert_eq!(*sealed, blob),
        other => panic!("a blob fact, not {other:?}"),
    }
    match &packet.facts[1].evidence {
        Evidence::Test { commit, passed, .. } => {
            assert_eq!(commit, &packet.commit);
            assert!(passed);
        }
        other => panic!("a test fact, not {other:?}"),
    }
    assert_eq!(digest, packet.digest().expect("a digest"));
    let bytes = packet.encode().expect("canonical");
    assert_eq!(HandoffPacket::decode(&bytes).expect("decodes"), packet);
}

#[test]
fn a_draft_under_an_older_contract_is_stale() {
    let tree = FakeTree::with_files(&[PROMPTS]);
    let mut stale = sealing(&[]);
    stale.contract = Sha256::of(b"contract revision 2");
    assert_eq!(
        seal(draft(), stale.clone(), &tree),
        Err(SealRefusal::StaleContract {
            draft: draft().contract,
            held: stale.contract,
        })
    );
}

#[test]
fn a_path_the_commit_does_not_hold_or_holds_as_no_file_is_refused() {
    assert_eq!(
        seal(draft(), sealing(&[]), &FakeTree::default()),
        Err(SealRefusal::Missing(path(PROMPTS)))
    );
    for entry in [
        Entry::Directory,
        Entry::Symlink,
        Entry::Gitlink,
        Entry::ThroughSymlink,
    ] {
        let mut tree = FakeTree::default();
        tree.entries.insert(PROMPTS.to_string(), entry);
        assert_eq!(
            seal(draft(), sealing(&[]), &tree),
            Err(SealRefusal::NotBlob {
                path: path(PROMPTS),
                kind: entry.kind(),
            })
        );
    }
}

#[test]
fn a_blob_the_store_does_not_hold_intact_is_forged() {
    let mut tree = FakeTree::with_files(&[PROMPTS]);
    tree.intact.clear();
    assert_eq!(
        seal(draft(), sealing(&[]), &tree),
        Err(SealRefusal::Forged {
            path: path(PROMPTS),
            blob: Sha256::of(PROMPTS.as_bytes()),
        })
    );
}

#[test]
fn a_draft_that_climbs_out_of_the_tree_or_carries_its_own_digests_never_parses() {
    let json = &DRAFT[MAGIC.len()..];
    let mut value: serde_json::Value = serde_json::from_slice(json).expect("JSON");
    assert!(parse_draft(json).is_ok(), "plain JSON of the type is taken");
    value["artifacts"] = serde_json::json!(["../../etc/passwd"]);
    let climbing = serde_json::to_vec(&value).expect("JSON");
    assert!(matches!(parse_draft(&climbing), Err(SealRefusal::Draft(_))));
    value["artifacts"] =
        serde_json::json!([{ "path": PROMPTS, "blob": Sha256::of(b"x").to_string() }]);
    let forged = serde_json::to_vec(&value).expect("JSON");
    assert!(matches!(parse_draft(&forged), Err(SealRefusal::Draft(_))));
    let mut whitespace = MAGIC.to_vec();
    whitespace.extend_from_slice(b" ");
    whitespace.extend_from_slice(json);
    assert!(matches!(
        parse_draft(&whitespace),
        Err(SealRefusal::Draft(_))
    ));
    let oversized = vec![b' '; spawn_core::coord::RECORD_CAP + 1];
    assert!(matches!(
        parse_draft(&oversized),
        Err(SealRefusal::Draft(_))
    ));
}

#[test]
fn a_packet_over_its_cap_is_refused() {
    let tree = FakeTree::with_files(&[PROMPTS]);
    let many: Vec<String> = (0..2000)
        .map(|n| format!("crates/generated/file-{n:05}.rs"))
        .collect();
    let touched: Vec<&str> = many.iter().map(String::as_str).collect();
    assert!(matches!(
        seal(draft(), sealing(&touched), &tree),
        Err(SealRefusal::Packet(_))
    ));
}

/// The golden draft as plain JSON, `edit`ed.
fn edited(edit: impl FnOnce(&mut serde_json::Value)) -> Vec<u8> {
    let mut value: serde_json::Value = serde_json::from_slice(&DRAFT[MAGIC.len()..]).expect("JSON");
    edit(&mut value);
    serde_json::to_vec(&value).expect("JSON")
}

/// The violations `preflight` finds, none when valid.
fn violations(bytes: &[u8], held: Option<Sha256>) -> Vec<String> {
    match preflight(bytes, held) {
        HandoffPreflight::Valid {} => Vec::new(),
        HandoffPreflight::Invalid { violations } => violations,
    }
}

#[test]
fn a_preflight_takes_what_a_seal_parses_and_names_each_field_it_refuses() {
    let held = draft().contract;
    for valid in [DRAFT, &DRAFT[MAGIC.len()..]] {
        assert_eq!(preflight(valid, Some(held)), HandoffPreflight::Valid {});
        assert_eq!(preflight(valid, None), HandoffPreflight::Valid {});
    }
    let long_summary = edited(|draft| draft["summary"] = "s".repeat(2049).into());
    let long_claim = edited(|draft| draft["facts"][1]["claim"] = "c".repeat(301).into());
    let absolute = edited(|draft| draft["artifacts"] = serde_json::json!(["/etc/passwd"]));
    let prose_blocker = edited(|draft| draft["open"] = serde_json::json!(["ask the owner"]));
    for (bytes, field) in [
        (&long_summary, "`summary`"),
        (&long_claim, "`facts[1]`"),
        (&absolute, "`artifacts[0]`"),
        (&prose_blocker, "`open[0]`"),
    ] {
        let found = violations(bytes, Some(held));
        assert!(
            parse_draft(bytes).is_err(),
            "{field}: a seal refuses it too"
        );
        assert_eq!(found.len(), 1, "{field}: {found:?}");
        assert!(found[0].starts_with(field), "{field}: {found:?}");
    }
    // Several at once are each named.
    let both = edited(|draft| {
        draft["summary"] = "s".repeat(2049).into();
        draft["open"] = serde_json::json!(["ask the owner"]);
        draft["extra"] = true.into();
    });
    let found = violations(&both, None);
    assert_eq!(found.len(), 3, "{found:?}");
    assert!(
        found
            .iter()
            .any(|v| v.starts_with("`extra`: unknown field")),
        "{found:?}"
    );
    // A contract the task no longer holds is stale, as a seal says.
    let stale = Sha256::of(b"a later revision");
    let found = violations(DRAFT, Some(stale));
    assert_eq!(
        found,
        [SealRefusal::StaleContract {
            draft: held,
            held: stale
        }
        .describe()]
    );
    // What no one field shows is the parse's own refusal.
    for bytes in [
        &edited(|draft| {
            draft.as_object_mut().expect("an object").remove("summary");
        })[..],
        b"{not json",
        &vec![b' '; spawn_core::coord::RECORD_CAP + 1],
    ] {
        let found = violations(bytes, None);
        let Err(refusal) = parse_draft(bytes) else {
            panic!("a seal refuses it");
        };
        assert_eq!(found, [refusal.describe()]);
    }
}

#[test]
fn a_preflight_reads_only_a_regular_file() {
    let dir = std::env::temp_dir().join(format!("spawn-handoff-check-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("a directory");
    let file = dir.join("handoff.json");
    std::fs::write(&file, &DRAFT[MAGIC.len()..]).expect("write");
    assert_eq!(preflight_file(&file, None), Ok(HandoffPreflight::Valid {}));
    let link = dir.join("link.json");
    let _ = std::fs::remove_file(&link);
    std::os::unix::fs::symlink(&file, &link).expect("a symlink");
    for (path, why) in [
        (&link, "not a regular file"),
        (&dir, "not a regular file"),
        (&dir.join("missing.json"), "there is no"),
    ] {
        let Ok(HandoffPreflight::Invalid { violations }) = preflight_file(path, None) else {
            panic!("{}: invalid", path.display());
        };
        assert!(violations[0].contains(why), "{violations:?}");
    }
    std::fs::remove_file(&link).expect("cleanup");
    std::fs::remove_file(&file).expect("cleanup");
    std::fs::remove_dir(&dir).expect("cleanup");
}

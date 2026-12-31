#![cfg(test)]

//! Contract matrices for handoff sealing over FakeTree, D6 Merkle trees, and bare Git mirrors.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use spawn_cas::{Digest, TreeEntryKind, TreeMutation, empty_tree_digest};
use spawn_core::coord::{
    Canonical, DraftFact, Evidence, EvidenceRef, FileLockLease, HandoffDraft, HandoffPacket,
    Invariant, LeaseMode, LeasePath, MAGIC, RECORD_CAP, RepoPath, Sha256, Text,
};
use spawn_core::id::CommitId;
use spawn_host::CasMerkleStore;

use super::super::invariants::{REGISTRY, RegistryFile, Sources, Violation, added, check};
use super::super::seal::{
    CommitView, Entry, HandoffPreflight, MAX_SEAL_BLOB_BYTES, SealRefusal, Sealing, parse_draft,
    parse_draft_for_seal, preflight, preflight_file, seal, truncate_prose,
};
use super::super::seal_d6::{D6Tree, main_parent};
use super::super::seal_git::{
    Changes, ContextAccess, GitTree, changes, feature_slice_at, fresh_draft, holds_commit,
    is_ancestor, piped, touched,
};
use super::super::stub::HANDOFF;
use super::{GOLDEN_DRAFT, Scratch, held};
use crate::sources::test_git as git;

const PROMPTS: &str = "crates/spawn-cli/src/deliver/prompts.rs";

#[derive(Default)]
pub(super) struct FakeTree {
    pub(super) entries: BTreeMap<String, Entry>,
    pub(super) intact: BTreeSet<Sha256>,
}
impl FakeTree {
    pub(super) fn with_files(paths: &[&str]) -> Self {
        let mut t = Self::default();
        for p in paths {
            let b = Sha256::of(p.as_bytes());
            t.entries.insert((*p).into(), Entry::Blob(b));
            t.intact.insert(b);
        }
        t
    }
}
impl CommitView for FakeTree {
    fn entry(&self, p: &RepoPath) -> Result<Option<Entry>, String> {
        Ok(self.entries.get(p.as_str()).copied())
    }
    fn blob_verifies(&self, d: &Sha256) -> Result<bool, String> {
        Ok(self.intact.contains(d))
    }
}

fn rp(p: &str) -> RepoPath {
    RepoPath::new(p).unwrap()
}
fn rps(ps: &[&str]) -> BTreeSet<RepoPath> {
    ps.iter().map(|p| rp(p)).collect()
}
fn soon() -> Instant {
    Instant::now() + Duration::from_secs(30)
}
fn tree_of<'a>(bare: &'a Path, commit: &str) -> GitTree<'a> {
    GitTree::new(bare, commit, ContextAccess::Absent, soon())
}

enum Step<'a> {
    Wrote(&'a str, &'a [u8]),
    Chmod(&'a str),
}

fn git_history(s: &Scratch, tag: &str, commits: &[&[Step<'_>]]) -> (PathBuf, Vec<String>) {
    let seed = s.0.join(format!("seed-{tag}"));
    let st = seed.to_string_lossy().to_string();
    git(&["init", "-q", "--initial-branch=main", &st]).unwrap();
    std::os::unix::fs::symlink("src", seed.join("link")).unwrap();
    let mut heads = Vec::new();
    for steps in commits {
        for step in *steps {
            if let Step::Wrote(p, b) = step {
                let f = seed.join(p);
                std::fs::create_dir_all(f.parent().unwrap()).unwrap();
                std::fs::write(&f, b).unwrap();
            }
        }
        git(&["-C", &st, "add", "-A"]).unwrap();
        for step in *steps {
            if let Step::Chmod(p) = step {
                git(&["-C", &st, "update-index", "--chmod=+x", *p]).unwrap();
            }
        }
        git(&[
            "-C",
            &st,
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "--allow-empty",
            "--no-gpg-sign",
            "-qm",
            "c",
        ])
        .unwrap();
        heads.push(git(&["-C", &st, "rev-parse", "HEAD"]).unwrap());
    }
    let bare = s.0.join(format!("mirror-{tag}.git"));
    git(&["clone", "-q", "--bare", &st, &bare.to_string_lossy()]).unwrap();
    (bare, heads)
}

#[test]
fn handoff_seal_and_preflight_validation_contract() {
    let draft = || HandoffDraft::decode(GOLDEN_DRAFT).unwrap();
    let sealing = |t: &[&str]| Sealing {
        task: 612,
        contract: draft().contract,
        commit: CommitId::new("c41a2b3d4e5f60718293a4b5c6d7e8f901234567").unwrap(),
        touched: rps(t),
    };

    // Valid seal binds digests from tree, touched from caller, evidence to commit, round-trips canonically
    let tree = FakeTree::with_files(&[PROMPTS]);
    let (pkt, dig) = seal(draft(), sealing(&[PROMPTS, "docs/x.md"]), &tree).unwrap();
    let blob = Sha256::of(PROMPTS.as_bytes());
    assert_eq!(
        (pkt.task, pkt.artifacts[0].blob, dig),
        (612, blob, pkt.digest().unwrap())
    );
    assert_eq!(pkt.touched, rps(&[PROMPTS, "docs/x.md"]));
    assert!(matches!(&pkt.facts[0].evidence, Evidence::Blob { blob: b, .. } if *b == blob));
    assert!(
        matches!(&pkt.facts[1].evidence, Evidence::Test { commit, passed: true, .. } if commit == &pkt.commit)
    );
    assert_eq!(HandoffPacket::decode(&pkt.encode().unwrap()).unwrap(), pkt);

    // Refusals: stale contract, missing/non-blob path, forged blob, over-cap packet, bad drafts
    let mut stale = sealing(&[]);
    stale.contract = Sha256::of(b"rev 2");
    assert!(matches!(
        seal(draft(), stale, &tree),
        Err(SealRefusal::StaleContract { .. })
    ));
    assert_eq!(
        seal(draft(), sealing(&[]), &FakeTree::default()),
        Err(SealRefusal::Missing(rp(PROMPTS)))
    );
    for entry in [
        Entry::Directory,
        Entry::Symlink,
        Entry::Gitlink,
        Entry::ThroughSymlink,
    ] {
        let mut t = FakeTree::default();
        t.entries.insert(PROMPTS.into(), entry);
        assert_eq!(
            seal(draft(), sealing(&[]), &t),
            Err(SealRefusal::NotBlob {
                path: rp(PROMPTS),
                kind: entry.kind()
            })
        );
    }
    let mut forged_t = FakeTree::with_files(&[PROMPTS]);
    forged_t.intact.clear();
    assert_eq!(
        seal(draft(), sealing(&[]), &forged_t),
        Err(SealRefusal::Forged {
            path: rp(PROMPTS),
            blob
        })
    );
    let many: Vec<String> = (0..2000)
        .map(|n| format!("crates/generated/file-{n:05}.rs"))
        .collect();
    assert!(matches!(
        seal(
            draft(),
            sealing(&many.iter().map(String::as_str).collect::<Vec<_>>()),
            &tree
        ),
        Err(SealRefusal::Packet(_))
    ));
}

#[test]
fn handoff_draft_parser_and_preflight_contract() {
    let draft = || HandoffDraft::decode(GOLDEN_DRAFT).unwrap();
    // Draft parser & preflight parity + regular-file-only preflight_file
    let json_bytes = &GOLDEN_DRAFT[MAGIC.len()..];
    assert!(parse_draft(json_bytes).is_ok());
    let edited = |f: fn(&mut serde_json::Value)| -> Vec<u8> {
        let mut v: serde_json::Value = serde_json::from_slice(json_bytes).unwrap();
        f(&mut v);
        serde_json::to_vec(&v).unwrap()
    };
    let h_dig = draft().contract;
    for v in [GOLDEN_DRAFT, json_bytes] {
        assert_eq!(preflight(v, Some(h_dig)), HandoffPreflight::Valid {});
    }
    for (bytes, field) in [
        (
            edited(|v| v["summary"] = "s".repeat(2049).into()),
            "`summary`",
        ),
        (
            edited(|v| v["facts"][1]["claim"] = "c".repeat(301).into()),
            "`facts[1]`",
        ),
        (
            edited(|v| v["artifacts"] = serde_json::json!(["/etc/passwd"])),
            "`artifacts[0]`",
        ),
        (
            edited(|v| v["open"] = serde_json::json!(["ask owner"])),
            "`open[0]`",
        ),
    ] {
        assert!(parse_draft(&bytes).is_err());
        assert!(
            matches!(preflight(&bytes, Some(h_dig)), HandoffPreflight::Invalid { violations } if violations.len() == 1 && violations[0].starts_with(field))
        );
    }
    let multi = edited(|v| {
        v["summary"] = "s".repeat(2049).into();
        v["open"] = serde_json::json!(["x"]);
        v["extra"] = true.into();
    });
    assert!(
        matches!(preflight(&multi, None), HandoffPreflight::Invalid { violations } if violations.len() == 3 && violations.iter().any(|s| s.starts_with("`extra`: unknown field")))
    );
    assert!(matches!(
        preflight(GOLDEN_DRAFT, Some(Sha256::of(b"later"))),
        HandoffPreflight::Invalid { .. }
    ));
    assert!(
        parse_draft(&edited(
            |v| v["artifacts"] = serde_json::json!(["../../etc/passwd"])
        ))
        .is_err()
    );
    assert!(parse_draft(&vec![b' '; RECORD_CAP + 1]).is_err());

    assert_seal_summary_and_claim_autofit();

    let s = Scratch::new("preflight-file");
    let f = s.0.join("handoff.json");
    std::fs::write(&f, json_bytes).unwrap();
    assert_eq!(preflight_file(&f, None), Ok(HandoffPreflight::Valid {}));
    let link = s.0.join("link.json");
    std::os::unix::fs::symlink(&f, &link).unwrap();
    for (p, why) in [
        (&link, "not a regular file"),
        (&s.0, "not a regular file"),
        (&s.0.join("missing.json"), "there is no"),
    ] {
        assert!(
            matches!(preflight_file(p, None), Ok(HandoffPreflight::Invalid { violations }) if violations[0].contains(why))
        );
    }
}

fn assert_seal_summary_and_claim_autofit() {
    // Seal-time parser auto-fits moderately oversized prose fields (ASCII & UTF-8)
    // to their wire caps when every other field is valid, while strict
    // parse_draft/preflight still flag them and field-named diagnostics surface
    // for non-prose violations.
    let over_ascii = edited_golden(|v| v["summary"] = "a".repeat(2200).into());
    assert!(parse_draft(&over_ascii).is_err());
    let fitted_ascii = parse_draft_for_seal(&over_ascii).expect("auto-fit 2200B ASCII summary");
    assert!(
        fitted_ascii.summary.as_str().len() <= 2048
            && fitted_ascii.summary.as_str().ends_with("...")
    );
    let over_zh = edited_golden(|v| v["summary"] = "中".repeat(750).into()); // 2250 UTF-8 bytes
    let fitted_zh = parse_draft_for_seal(&over_zh).expect("auto-fit 2250B UTF-8 summary");
    assert!(
        fitted_zh.summary.as_str().len() <= 2048 && fitted_zh.summary.as_str().ends_with("...")
    );
    let bad_claim = edited_golden(|v| v["facts"][1]["claim"] = "c".repeat(301).into());
    assert!(parse_draft(&bad_claim).is_err());
    let fitted_claim = parse_draft_for_seal(&bad_claim).expect("auto-fit 301B fact claim");
    assert!(
        fitted_claim.facts[1].claim.as_str().len() <= 300
            && fitted_claim.facts[1].claim.as_str().ends_with("...")
    );
    let bad_name = edited_golden(|v| v["facts"][1]["evidence"]["name"] = "n".repeat(201).into());
    assert!(
        parse_draft_for_seal(&bad_name)
            .unwrap_err()
            .describe()
            .contains("`facts[1]`")
    );
    let summary_and_bad_artifact = edited_golden(|v| {
        v["summary"] = "a".repeat(2200).into();
        v["artifacts"] = serde_json::json!(["/etc/passwd"]);
    });
    let err_both = parse_draft_for_seal(&summary_and_bad_artifact)
        .expect_err("invalid artifact not masked by summary auto-fit")
        .describe();
    assert!(
        err_both.contains("`artifacts[0]`"),
        "expected artifact field in refusal: {err_both}"
    );
}

fn d6_cas(tag: &str) -> (Scratch, CasMerkleStore) {
    let s = Scratch::new(tag);
    let cas = CasMerkleStore::open(s.0.join("cas")).unwrap();
    (s, cas)
}

fn segs(p: &str) -> Vec<Vec<u8>> {
    p.split('/').map(|x| x.as_bytes().to_vec()).collect()
}

fn put_blob(cas: &CasMerkleStore, p: &str, kind: TreeEntryKind, b: &[u8]) -> TreeMutation {
    let (d, sz) = cas.put_bytes_blob(b).unwrap();
    TreeMutation::Upsert {
        path: segs(p),
        kind,
        id: d.as_bytes(),
        size: sz,
    }
}

fn mk_tree(cas: &CasMerkleStore, from: &Digest, ch: &[TreeMutation]) -> Digest {
    cas.apply_mutations(from, ch).unwrap()
}

#[test]
fn d6_merkle_tree_diff_registry_and_oversized_blob_contract() {
    let (_s, cas) = d6_cas("d6-tree");
    let put = |p: &str, kind: TreeEntryKind, b: &[u8]| put_blob(&cas, p, kind, b);
    let mk = |from: &Digest, ch: &[TreeMutation]| mk_tree(&cas, from, ch);
    let empty = empty_tree_digest();

    // 1. Added-file detection across directory/symlink replacement & main_parent / multi-turn merge diff
    let base = mk(
        &empty,
        &[
            put("kept.rs", TreeEntryKind::File, b"k"),
            put("linked", TreeEntryKind::Symlink, b"else"),
            put("dir/inner.rs", TreeEntryKind::File, b"i"),
        ],
    );
    let head = mk(
        &empty,
        &[
            put("kept.rs", TreeEntryKind::File, b"k2"),
            put("linked/new.rs", TreeEntryKind::File, b"n"),
            put("dir", TreeEntryKind::File, b"f"),
        ],
    );
    let (bt, ht) = (D6Tree::of_root(&cas, base), D6Tree::of_root(&cas, head));
    assert_eq!(
        (bt.entry(&rp("linked/new.rs")), bt.entry(&rp("dir"))),
        (Ok(Some(Entry::ThroughSymlink)), Ok(Some(Entry::Directory)))
    );
    assert_eq!(
        added(&bt.touched(&ht).unwrap(), &ht, &bt),
        Ok(rps(&["dir", "linked/new.rs"]))
    );

    let b0 = mk(
        &empty,
        &[
            put("lib.rs", TreeEntryKind::File, b"l"),
            put("main.rs", TreeEntryKind::File, b"m1"),
        ],
    );
    let m1 = mk(&b0, &[put("main.rs", TreeEntryKind::File, b"m2")]);
    let mrg = mk(&m1, &[put("task.rs", TreeEntryKind::File, b"t1")]);
    let t2 = mk(&mrg, &[put("other.rs", TreeEntryKind::File, b"t2")]);
    assert_eq!(
        D6Tree::of_root(&cas, m1).touched(&D6Tree::of_root(&cas, t2.clone())),
        Ok(rps(&["other.rs", "task.rs"]))
    );
    assert_eq!(
        D6Tree::of_root(&cas, mrg).touched(&D6Tree::of_root(&cas, t2)),
        Ok(rps(&["other.rs"]))
    );
    assert_eq!(
        main_parent("m", &["branch".into(), "main".into()]),
        Ok("main")
    );
    assert!(main_parent("m", &["only".into()]).is_err() && main_parent("m", &[]).is_err());
}

#[test]
fn d6_registry_and_oversized_blob_contract() {
    let (_s, cas) = d6_cas("d6-tree-2");
    let put = |p: &str, kind: TreeEntryKind, b: &[u8]| put_blob(&cas, p, kind, b);
    let mk = |from: &Digest, ch: &[TreeMutation]| mk_tree(&cas, from, ch);
    let empty = empty_tree_digest();
    let b0 = mk(
        &empty,
        &[
            put("lib.rs", TreeEntryKind::File, b"l"),
            put("main.rs", TreeEntryKind::File, b"m1"),
        ],
    );

    // 2. D6 registry over cap vs lost blob vs valid registry
    let reg_ok = serde_json::json!({"schema_version": 1, "initiative_id": "spawn", "boundary": spawn_core::feature_coverage::BoundaryPolicy::default_spawn_boundary(), "features": [{"id": "c", "title": "X", "kind": "capability", "summary": "x", "files": ["src/fix.rs"]}]}).to_string();
    let fix = put("src/fix.rs", TreeEntryKind::File, b"pub fn f() {}\n");
    let huge = "x".repeat(MAX_SEAL_BLOB_BYTES + 1);
    let t_over = mk(
        &b0,
        &[
            fix.clone(),
            put(REGISTRY, TreeEntryKind::File, huge.as_bytes()),
        ],
    );
    let t_lost = mk(
        &b0,
        &[
            fix.clone(),
            TreeMutation::Upsert {
                path: segs(REGISTRY),
                kind: TreeEntryKind::File,
                id: [7u8; 32],
                size: 64,
            },
        ],
    );
    let t_cov = mk(
        &b0,
        &[fix, put(REGISTRY, TreeEntryKind::File, reg_ok.as_bytes())],
    );
    let mut hc = held(612, None);
    hc.contract.invariants = [Invariant::RegistryCoversFiles {}].into();
    let touched = rps(&["src/fix.rs"]);
    assert!(
        matches!(check(&hc.contract, &touched, &touched, &D6Tree::of_root(&cas, t_over)).unwrap().as_slice(), [Violation::RegistryUnreadable { why }] if why.contains("over the"))
    );
    assert!(
        check(
            &hc.contract,
            &touched,
            &touched,
            &D6Tree::of_root(&cas, t_lost)
        )
        .unwrap_err()
        .contains("holds no")
    );
    assert!(
        check(
            &hc.contract,
            &touched,
            &touched,
            &D6Tree::of_root(&cas, t_cov)
        )
        .unwrap()
        .is_empty()
    );
}

#[test]
fn d6_oversized_cited_blob_contract() {
    let (_s, cas) = d6_cas("d6-tree-3");
    let mk = |from: &Digest, ch: &[TreeMutation]| mk_tree(&cas, from, ch);
    let empty = empty_tree_digest();
    // 3. Oversized cited blob -> TooLarge; understated or lost blob -> Store error
    let big = vec![b'b'; MAX_SEAL_BLOB_BYTES + 1];
    let sz = big.len() as u64;
    let (kept, _) = cas.put_bytes_blob(&big).unwrap();
    let cited = rp("src/big.bin");
    let at = |id: [u8; 32], size: u64| TreeMutation::Upsert {
        path: segs("src/big.bin"),
        kind: TreeEntryKind::File,
        id,
        size,
    };
    let over_t = D6Tree::of_root(&cas, mk(&empty, &[at(kept.as_bytes(), sz)]));
    assert_eq!(
        (over_t.entry(&cited), over_t.is_leaf(&cited)),
        (Ok(Some(Entry::Oversized(sz))), Ok(true))
    );
    let seal_big = |root: Digest| {
        let mut d = HandoffDraft::decode(GOLDEN_DRAFT).unwrap();
        let contract = d.contract;
        d.artifacts = vec![cited.clone()];
        d.facts.clear();
        seal(
            d,
            Sealing {
                task: 612,
                contract,
                commit: CommitId::new("c".repeat(40)).unwrap(),
                touched: rps(&["src/big.bin"]),
            },
            &D6Tree::of_root(&cas, root),
        )
        .map(drop)
    };
    assert_eq!(
        seal_big(mk(&empty, &[at(kept.as_bytes(), sz)])),
        Err(SealRefusal::TooLarge {
            path: cited.clone(),
            size: sz
        })
    );
    assert!(matches!(
        seal_big(mk(&empty, &[at(kept.as_bytes(), 10)])),
        Err(SealRefusal::Store(_))
    ));
    assert!(matches!(
        seal_big(mk(&empty, &[at([7u8; 32], 64)])),
        Err(SealRefusal::Store(_))
    ));
}

#[test]
fn git_mirror_tree_fresh_draft_oversized_and_bounds_contract() {
    let s = Scratch::new("seal-git-1");
    let reg = serde_json::json!({"schema_version": 1, "features": [{"id": "deliver", "title": "D", "kind": "capability", "summary": "s", "files": ["src/fix.rs"]}, {"id": "web", "title": "W", "kind": "domain", "summary": "w", "files": ["web/app.ts"]}]}).to_string();
    let over_draft = vec![b'x'; RECORD_CAP + 1];
    let big_blob = vec![b'b'; MAX_SEAL_BLOB_BYTES + 1];
    let (bare, heads) = git_history(
        &s,
        "main",
        &[
            &[
                Step::Wrote(PROMPTS, b"// stub\n"),
                Step::Wrote("src/fix.rs", b"one\n"),
                Step::Wrote(REGISTRY, reg.as_bytes()),
                Step::Wrote(HANDOFF, b"old"),
            ],
            &[
                Step::Wrote("src/fix.rs", b"two\n"),
                Step::Wrote(".spawn/extra.txt", b"smug\n"),
                Step::Chmod(HANDOFF),
            ],
            &[
                Step::Wrote(HANDOFF, GOLDEN_DRAFT),
                Step::Wrote("src/big.bin", &big_blob),
            ],
            &[Step::Wrote(HANDOFF, &over_draft)],
        ],
    );

    // 1. Tree entry kinds, blob verify, read_file, missing commit/mirror, seal & feature slice
    let t0 = tree_of(&bare, &heads[0]);
    let Some(Entry::Blob(fb)) = t0.entry(&rp("src/fix.rs")).unwrap() else {
        panic!("blob")
    };
    assert_eq!(fb, Sha256::of(b"one\n"));
    assert!(t0.blob_verifies(&fb).unwrap() && !t0.blob_verifies(&Sha256::of(b"other")).unwrap());
    for (p, exp) in [
        ("src", Some(Entry::Directory)),
        ("link", Some(Entry::Symlink)),
        ("link/fix.rs", Some(Entry::ThroughSymlink)),
        ("src/fix.rs/below", None),
        ("missing.rs", None),
    ] {
        assert_eq!(t0.entry(&rp(p)).unwrap(), exp);
    }
    assert!(
        t0.read_file(&rp("src")).is_err()
            && tree_of(&bare, &"0".repeat(40))
                .entry(&rp("src/fix.rs"))
                .is_err()
    );
    assert_eq!(
        t0.registry().unwrap(),
        RegistryFile::Bytes(reg.as_bytes().to_vec())
    );
    let lease = BTreeSet::from([FileLockLease {
        path: LeasePath::Dir(rp("src")),
        mode: LeaseMode::Exclusive,
    }]);
    let slice = feature_slice_at(&bare, &heads[0], &lease, soon()).unwrap();
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&slice.bytes).unwrap()["features"][0]["id"],
        "deliver"
    );
    assert_eq!(
        feature_slice_at(
            &bare,
            &heads[0],
            &BTreeSet::from([FileLockLease {
                path: LeasePath::Dir(rp("docs/none")),
                mode: LeaseMode::Shared
            }]),
            soon()
        ),
        None
    );

    let d0 = HandoffDraft::decode(GOLDEN_DRAFT).unwrap();
    let (pkt, _) = seal(
        d0.clone(),
        Sealing {
            task: 612,
            contract: d0.contract,
            commit: CommitId::new(&heads[0]).unwrap(),
            touched: rps(&[PROMPTS]),
        },
        &t0,
    )
    .unwrap();
    assert_eq!(pkt.artifacts[0].blob, Sha256::of(b"// stub\n"));
    verify_git_mirror_fresh_draft_and_oversized(&bare, &heads, d0, big_blob.len() as u64);
    verify_git_mirror_deadlines_and_piped(&bare, &heads);
}

fn verify_git_mirror_fresh_draft_and_oversized(
    bare: &Path,
    heads: &[String],
    d0: HandoffDraft,
    big_len: u64,
) {
    let t0 = tree_of(bare, &heads[0]);
    // 2. Fresh handoff check (untouched/chmod-only refused, fresh accepted, over RECORD_CAP refused), .spawn/extra.txt counted, oversized blob TooLarge
    assert!(
        fresh_draft(&tree_of(bare, &heads[1]), &t0)
            .unwrap()
            .unwrap_err()
            .contains("afresh")
    );
    assert_eq!(
        fresh_draft(&tree_of(bare, &heads[2]), &t0).unwrap(),
        Ok(d0.clone())
    );
    assert!(
        fresh_draft(&tree_of(bare, &heads[3]), &t0)
            .unwrap()
            .unwrap_err()
            .contains("over")
    );

    let ch = touched(bare, None, &heads[0], &heads[1], 1 << 20, soon())
        .unwrap()
        .unwrap();
    assert_eq!(ch, rps(&["src/fix.rs", ".spawn/extra.txt"]));
    let t2 = tree_of(bare, &heads[2]);
    assert_eq!(
        t2.entry(&rp("src/big.bin")).unwrap(),
        Some(Entry::Oversized(big_len))
    );
    assert!(t2.read_file(&rp("src/big.bin")).is_err());
    let mut bd = d0;
    bd.artifacts = vec![rp("src/big.bin")];
    bd.facts.clear();
    assert_eq!(
        seal(
            bd,
            Sealing {
                task: 612,
                contract: held(612, None).contract.digest().unwrap(),
                commit: CommitId::new(&heads[2]).unwrap(),
                touched: rps(&["src/big.bin"])
            },
            &t2
        ),
        Err(SealRefusal::TooLarge {
            path: rp("src/big.bin"),
            size: big_len
        })
    );
}

fn verify_git_mirror_deadlines_and_piped(bare: &Path, heads: &[String]) {
    // 3. Deadlines, diff cap, and piped() timeout / stderr-open / stderr-cap / fast-cap-overflow
    let past = Instant::now().checked_sub(Duration::from_secs(1)).unwrap();
    assert!(
        GitTree::new(bare, &heads[1], ContextAccess::Absent, past)
            .entry(&rp("src/fix.rs"))
            .unwrap_err()
            .contains("deadline")
    );
    assert!(
        touched(bare, None, &heads[0], &heads[1], 1 << 20, past)
            .unwrap_err()
            .contains("deadline")
    );
    assert!(
        touched(bare, None, &heads[0], &heads[1], 1, soon())
            .unwrap()
            .unwrap_err()
            .contains("changes more paths")
    );

    let mut hc = held(612, None);
    hc.contract.invariants = [Invariant::RegistryCoversFiles {}].into();
    assert!(
        check(
            &hc.contract,
            &rps(&["src/fix.rs"]),
            &rps(&["src/fix.rs"]),
            &GitTree::new(bare, &heads[0], ContextAccess::Absent, past)
        )
        .unwrap_err()
        .contains("deadline")
    );

    let run_sh = |script: &str, cap: usize, dl: Instant| {
        let child = Command::new("/bin/sh")
            .args(["-c", script])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        piped(child, "test", cap, dl)
    };
    assert_eq!(
        run_sh("printf done", 64, soon()).unwrap().read(),
        (true, b"done".as_slice())
    );
    assert_eq!(
        run_sh("printf 12345", 1, soon()).unwrap().read(),
        (false, b"".as_slice())
    );
    for stall in [
        "sleep 5",
        "exec >/dev/null 2>/dev/null; sleep 5",
        "sleep 5 & exit 0",
    ] {
        assert!(
            run_sh(stall, 64, Instant::now() + Duration::from_millis(80))
                .unwrap_err()
                .contains("deadline")
        );
    }
    assert!(
        run_sh(
            "printf done; (exec 1>&-; sleep 5) & exit 0",
            64,
            Instant::now() + Duration::from_secs(1)
        )
        .unwrap_err()
        .contains("stderr held open")
    );
    assert!(
        run_sh("printf x; printf '%020480d' 0 >&2; exit 0", 64, soon())
            .unwrap_err()
            .contains("standard error")
    );
}

fn build_branched_merge_mirror(s: &Scratch) -> (PathBuf, [String; 7]) {
    let seed = s.0.join("seed");
    let st = seed.to_string_lossy().to_string();
    git(&["init", "-q", "--initial-branch=main", &st]).unwrap();
    let run = |args: &[&str]| {
        let mut a = vec!["-C", st.as_str()];
        a.extend_from_slice(args);
        git(&a).unwrap()
    };
    let wr = |p: &str, b: &[u8]| {
        let f = seed.join(p);
        std::fs::create_dir_all(f.parent().unwrap()).unwrap();
        std::fs::write(f, b).unwrap();
    };
    let edit_line = |p: &str, idx: usize, text: &str| {
        let f = seed.join(p);
        let mut lines: Vec<String> = std::fs::read_to_string(&f)
            .unwrap()
            .lines()
            .map(String::from)
            .collect();
        lines[idx - 1] = text.into();
        std::fs::write(&f, lines.join("\n") + "\n").unwrap();
    };
    let commit = |msg: &str| {
        run(&["add", "-A"]);
        run(&[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "--allow-empty",
            "--no-gpg-sign",
            "-qm",
            msg,
        ]);
        run(&["rev-parse", "HEAD"])
    };

    let twenty = (1..=20).fold(String::new(), |mut a, i| {
        let _ = writeln!(a, "line {i}");
        a
    });
    wr("src/base.rs", b"base\n");
    wr("src/shared.rs", twenty.as_bytes());
    let main_0 = commit("m0");
    run(&["checkout", "-q", "-b", "task"]);
    wr("src/earlier.rs", b"tip\n");
    edit_line("src/shared.rs", 1, "line 1 tip");
    let tip = commit("tip");
    wr("src/work.rs", b"w1\n");
    let w1 = commit("w1");
    run(&["checkout", "-q", "main"]);
    wr("src/main_moved.rs", b"main\n");
    edit_line("src/shared.rs", 20, "line 20 main");
    let main_1 = commit("m1");
    run(&["checkout", "-q", "task"]);
    run(&[
        "-c",
        "user.name=t",
        "-c",
        "user.email=t@t",
        "merge",
        "--no-ff",
        "--no-edit",
        "--no-gpg-sign",
        "-q",
        "main",
    ]);
    let merged = run(&["rev-parse", "HEAD"]);
    wr("src/more.rs", b"w2\n");
    let w2 = commit("w2");
    wr("src/earlier.rs", b"over tip\n");
    wr("src/main_moved.rs", b"over main\n");
    edit_line("src/shared.rs", 10, "line 10 worker");
    let w3 = commit("w3");

    let bare = s.0.join("mirror.git");
    git(&["clone", "-q", "--bare", &st, &bare.to_string_lossy()]).unwrap();
    (bare, [main_0, tip, w1, main_1, merged, w2, w3])
}

fn path_names(set: &BTreeSet<RepoPath>) -> Vec<&str> {
    set.iter().map(RepoPath::as_str).collect()
}

#[test]
fn git_branched_merge_measurement_and_disjoint_shared_lines_contract() {
    let s = Scratch::new("seal-git-branch");
    let (bare, [main_0, tip, w1, main_1, merged, w2, w3]) = build_branched_merge_mirror(&s);
    let ch = |base: &str, head: &str| -> Changes {
        changes(
            &bare,
            base,
            &tree_of(&bare, head),
            ContextAccess::Absent,
            soon(),
        )
        .unwrap()
        .unwrap()
    };

    // Contract base ahead of main keeps tip & main & disjoint-merge shared.rs out; worker edits to them caught
    assert_eq!(path_names(&ch(&tip, &w1).touched), ["src/work.rs"]);
    assert_eq!(
        path_names(&ch(&main_0, &w1).touched),
        ["src/earlier.rs", "src/shared.rs", "src/work.rs"]
    );
    assert_eq!(
        path_names(&ch(&tip, &w2).touched),
        ["src/more.rs", "src/work.rs"]
    );
    assert_eq!(path_names(&ch(&merged, &w2).touched), ["src/more.rs"]);
    let over = ch(&tip, &w3);
    assert_eq!(
        path_names(&over.touched),
        [
            "src/earlier.rs",
            "src/main_moved.rs",
            "src/more.rs",
            "src/shared.rs",
            "src/work.rs"
        ]
    );
    assert_eq!(path_names(&over.added), ["src/more.rs", "src/work.rs"]);

    // Ancestry, holds_commit (commit vs tree vs absent vs broken repo), missing contract base error
    assert!(
        is_ancestor(&bare, &merged, &w2, soon()).unwrap()
            && !is_ancestor(&bare, &w2, &merged, soon()).unwrap()
    );
    assert!(
        is_ancestor(&bare, &w1, &merged, soon()).unwrap()
            && !is_ancestor(&bare, &merged, &w1, soon()).unwrap()
    );
    assert!(is_ancestor(&bare, &"0".repeat(40), &w2, soon()).is_err());
    assert!(
        holds_commit(&bare, &main_1, soon()).unwrap()
            && !holds_commit(&bare, &"0".repeat(40), soon()).unwrap()
    );
    let tree_oid = git(&[
        "--git-dir",
        &bare.to_string_lossy(),
        "rev-parse",
        &format!("{main_1}^{{tree}}"),
    ])
    .unwrap();
    assert!(!holds_commit(&bare, tree_oid.trim(), soon()).unwrap());
    assert!(holds_commit(&s.0, &main_1, soon()).is_err());
    assert!(
        changes(
            &bare,
            &"0".repeat(40),
            &tree_of(&bare, &w1),
            ContextAccess::Absent,
            soon()
        )
        .unwrap_err()
        .contains("does not hold contract base")
    );
}

#[test]
fn handoff_credential_gate_seals_wordlike_names_and_names_token_fields() {
    // The Objective-45 incident selectors: long, purely alphabetic mixed-case
    // test names that the Log redactor flags as stray key rows but the
    // structured record gate must accept.
    const COMPANION_PROGRESS: &str =
        "companionApplyLiveProgressSupportsBothPrefixesAndUpdatesTurnPhase";
    const COMPANION_STREAM: &str =
        "companionTurnStreamPhaseStreamingDeltaConfirmationAndInterruptLifecycle";

    let golden = HandoffDraft::decode(GOLDEN_DRAFT).unwrap();
    let sealing = || Sealing {
        task: 7,
        contract: golden.contract,
        commit: CommitId::new("c41a2b3d4e5f60718293a4b5c6d7e8f901234567").unwrap(),
        touched: BTreeSet::new(),
    };

    let mut clean = golden.clone();
    clean.artifacts.clear();
    clean.summary = Text::new(
        "Companion turn-stream work verified; release.ll=26fae89176e8 matches the build.",
    )
    .unwrap();
    clean.facts = vec![
        DraftFact {
            claim: Text::new("release.ll=26fae89176e8 reproduced green").unwrap(),
            evidence: EvidenceRef::Check {
                name: Text::new("release-ll-verification").unwrap(),
                passed: true,
            },
        },
        DraftFact {
            claim: Text::new("live progress companion test passes").unwrap(),
            evidence: EvidenceRef::Test {
                name: Text::new(COMPANION_PROGRESS).unwrap(),
                passed: true,
            },
        },
        DraftFact {
            claim: Text::new("stream phase lifecycle companion test passes").unwrap(),
            evidence: EvidenceRef::Test {
                name: Text::new(COMPANION_STREAM).unwrap(),
                passed: true,
            },
        },
    ];

    let (packet, _) =
        seal(clean, sealing(), &FakeTree::default()).expect("objective-45-shaped draft seals");
    spawn_postgres::credential_free("handoff", &packet)
        .expect("word-like selectors and release.ll hex must pass the credential gate");

    // A genuine token is refused at the same gate with the field path, rule and
    // a masked excerpt — never the raw secret. Build the synthetic PAT at
    // runtime from split pieces so source secret-pattern gates (Graft
    // github-pat) do not see a literal prefix-plus-token run; the concatenated
    // value is unchanged.
    let token = concat!("ghp_", "0123456789abcdefABCDEF0123");
    let mut bad = golden.clone();
    bad.artifacts.clear();
    bad.facts = vec![DraftFact {
        claim: Text::new(format!("rotated deploy token {token}")).unwrap(),
        evidence: EvidenceRef::Check {
            name: Text::new("deploy").unwrap(),
            passed: true,
        },
    }];
    let (bad_packet, _) = seal(bad, sealing(), &FakeTree::default()).unwrap();
    let message = spawn_postgres::credential_free("handoff", &bad_packet)
        .unwrap_err()
        .to_string();
    assert!(
        message.contains("$.facts[0].claim"),
        "field path missing: {message}"
    );
    assert!(message.contains("prefixed-key"), "rule missing: {message}");
    assert!(
        message.contains("[redacted]"),
        "masked excerpt missing: {message}"
    );
    assert!(
        !message.contains(token),
        "raw token leaked into refusal: {message}"
    );
}

fn sample_intent_contract() -> spawn_core::coord::TaskContract {
    use spawn_core::coord::{IntentSpec, NonEmpty, TaskContract, Witness, WitnessOracle};
    let mut contract = TaskContract::decode(super::GOLDEN_CONTRACT).unwrap();
    contract.intent = Some(IntentSpec {
        id: Text::new("wire-intent").unwrap(),
        must_hold: NonEmpty::new(vec![Text::new("preserve invariants").unwrap()]).unwrap(),
        must_not: NonEmpty::new(vec![Text::new("drop failures").unwrap()]).unwrap(),
        witnesses: NonEmpty::new(vec![
            Witness::Positive {
                id: Text::new("p_check").unwrap(),
                claim: Text::new("clippy stays clean").unwrap(),
                oracle: Some(WitnessOracle::Check {
                    name: Text::new("clippy").unwrap(),
                }),
            },
            Witness::Counterexample {
                id: Text::new("c_test").unwrap(),
                claim: Text::new("unit test catches drift").unwrap(),
                oracle: Some(WitnessOracle::Test {
                    name: Text::new("intent_unit").unwrap(),
                }),
            },
            Witness::Counterexample {
                id: Text::new("c_cons").unwrap(),
                claim: Text::new("wall gap stays zero").unwrap(),
                oracle: Some(WitnessOracle::Conservation {
                    metric: Text::new("wall_gap_ms").unwrap(),
                    max_violation: 0,
                }),
            },
        ])
        .unwrap(),
        tightness_checks: Vec::new(),
    });
    contract.goal = Text::new("G".repeat(1800)).unwrap();
    contract
}

#[test]
fn check_intent_sealing_contract() {
    use super::super::seal::check_intent;
    use spawn_core::coord::{Blocker, Evidence, Fact, Failure, NonEmpty, Outcome, WitnessOracle};

    let contract = sample_intent_contract();
    let commit = CommitId::new("c41a2b3d4e5f60718293a4b5c6d7e8f901234567").unwrap();
    let mk_packet = |outcome: Outcome, facts: Vec<Fact>| HandoffPacket {
        task: contract.task,
        contract: contract.digest().unwrap(),
        commit: commit.clone(),
        outcome,
        summary: Text::new("summary").unwrap(),
        facts,
        artifacts: Vec::new(),
        touched: BTreeSet::new(),
        open: Vec::new(),
    };
    let check_fact = Fact {
        claim: Text::new("clippy ok").unwrap(),
        evidence: Evidence::Check {
            name: Text::new("clippy").unwrap(),
            commit: commit.clone(),
            passed: true,
        },
    };
    let test_fact = Fact {
        claim: Text::new("unit ok").unwrap(),
        evidence: Evidence::Test {
            name: Text::new("intent_unit").unwrap(),
            commit: commit.clone(),
            passed: true,
        },
    };
    let mut no_cons = contract.clone();
    let spec = no_cons.intent.as_mut().unwrap();
    spec.witnesses = NonEmpty::new(
        spec.witnesses
            .iter()
            .filter(|w| !matches!(w.oracle(), Some(WitnessOracle::Conservation { .. })))
            .cloned()
            .collect(),
    )
    .unwrap();

    let ok_done = mk_packet(
        Outcome::Done {},
        vec![check_fact.clone(), test_fact.clone()],
    );
    assert!(check_intent(&no_cons, &ok_done).is_empty());

    let missing = mk_packet(Outcome::Done {}, vec![check_fact.clone()]);
    let vs = check_intent(&no_cons, &missing);
    assert_eq!(vs.len(), 1);
    assert!(vs[0].describe().contains("c_test"));

    let full_done = mk_packet(
        Outcome::Done {},
        vec![check_fact.clone(), test_fact.clone()],
    );
    let vs = check_intent(&contract, &full_done);
    assert_eq!(vs.len(), 1);
    assert!(
        vs[0].describe().contains("c_cons")
            && vs[0].describe().contains("no verifiable passing evidence"),
        "{}",
        vs[0].describe()
    );

    let fail_done = mk_packet(
        Outcome::Done {},
        vec![
            check_fact,
            Fact {
                claim: Text::new("unit failed").unwrap(),
                evidence: Evidence::Test {
                    name: Text::new("intent_unit").unwrap(),
                    commit: commit.clone(),
                    passed: false,
                },
            },
        ],
    );
    let vs = check_intent(&no_cons, &fail_done);
    assert_eq!(vs.len(), 1);
    assert!(vs[0].describe().contains("c_test"));

    let blocked = mk_packet(
        Outcome::Blocked {
            on: NonEmpty::new(vec![Blocker::Dependency { task: 9 }]).unwrap(),
        },
        fail_done.facts.clone(),
    );
    let failed = mk_packet(
        Outcome::Failed {
            failure: Failure::Budget {},
        },
        fail_done.facts,
    );
    assert!(check_intent(&contract, &blocked).is_empty());
    assert!(check_intent(&contract, &failed).is_empty());
}

#[test]
fn check_intent_sealing_rejects_scenario_oracle_on_done() {
    use super::super::seal::check_intent;
    use spawn_core::coord::{Evidence, Fact, NonEmpty, Outcome, Witness, WitnessOracle};

    let mut contract = sample_intent_contract();
    let commit = CommitId::new("c41a2b3d4e5f60718293a4b5c6d7e8f901234567").unwrap();
    let spec = contract.intent.as_mut().unwrap();
    let mut ws: Vec<Witness> = spec
        .witnesses
        .iter()
        .filter(|w| !matches!(w.oracle(), Some(WitnessOracle::Conservation { .. })))
        .cloned()
        .collect();
    ws.push(Witness::Positive {
        id: Text::new("p_scenario").unwrap(),
        claim: Text::new("scenario passes").unwrap(),
        oracle: Some(WitnessOracle::Scenario {
            name: Text::new("adv").unwrap(),
        }),
    });
    spec.witnesses = NonEmpty::new(ws).unwrap();
    let facts = vec![
        Fact {
            claim: Text::new("clippy ok").unwrap(),
            evidence: Evidence::Check {
                name: Text::new("clippy").unwrap(),
                commit: commit.clone(),
                passed: true,
            },
        },
        Fact {
            claim: Text::new("unit ok").unwrap(),
            evidence: Evidence::Test {
                name: Text::new("intent_unit").unwrap(),
                commit: commit.clone(),
                passed: true,
            },
        },
    ];
    let packet = HandoffPacket {
        task: contract.task,
        contract: contract.digest().unwrap(),
        commit,
        outcome: Outcome::Done {},
        summary: Text::new("summary").unwrap(),
        facts,
        artifacts: Vec::new(),
        touched: BTreeSet::new(),
        open: Vec::new(),
    };
    let vs = check_intent(&contract, &packet);
    assert_eq!(vs.len(), 1);
    assert!(vs[0].describe().contains("p_scenario"));
}

#[test]
fn stub_prompt_intent_budget_and_report_line_contract() {
    use super::super::news::{ReportNote, report_line};
    use super::super::prompts::{STUB_CAP, stub};

    let contract = sample_intent_contract();
    let held = spawn_postgres::HeldContract {
        revision: 1,
        digest: contract.digest().unwrap(),
        prior_bundle: None,
        contract,
    };
    let rendered = stub("You are a Spawn worker.", 42, 7, &held, &["short note"]);
    assert!(
        rendered.len() <= STUB_CAP,
        "stub exceeded STUB_CAP: {}",
        rendered.len()
    );
    assert!(rendered.contains("Intent: Intent wire-intent | must_hold:"));

    let dig = Sha256::of(b"ho-intent");
    let mk_note = |oc: serde_json::Value| -> ReportNote {
        serde_json::from_value(serde_json::json!({
            "id": 77, "mission_id": 2, "kind": "ephemeral", "session_id": "s",
            "revisions": 1, "report": "", "handoff": {"digest": dig.to_string(), "outcome": oc}
        }))
        .unwrap()
    };
    assert!(
        report_line(&mk_note(serde_json::json!({"type": "done"})))
            .contains("spawn context intent adversarial-brief --task 77")
    );
    assert!(
        !report_line(&mk_note(
            serde_json::json!({"type": "failed", "failure": {"type": "budget"}})
        ))
        .contains("adversarial-brief")
    );
}

#[test]
fn handoff_preseal_redaction_masks_summary_and_facts_and_passes_gate() {
    use super::super::seal::{format_masked_fields, redact_draft_credentials};
    use spawn_core::coord::Blocker;

    let pat = concat!("ghp_", "0123456789abcdefABCDEF0123");
    let hdr_val = format!("{}-{}", "hdrval", "9876543210");
    let cookie_val = format!("sid={}{}", "cook", "11223344");
    let env_val = format!("{}{}", "pw", "778899");
    let check_val = format!("{}{}", "chk", "556677");

    let mut draft = HandoffDraft::decode(GOLDEN_DRAFT).unwrap();
    draft.artifacts.clear();
    draft.summary = Text::new(format!("Verified deploy token {pat} in summary")).unwrap();
    draft.facts = vec![
        DraftFact {
            claim: Text::new("release.ll=26fae89176e8 ok").unwrap(),
            evidence: EvidenceRef::Check {
                name: Text::new("release-ll").unwrap(),
                passed: true,
            },
        },
        DraftFact {
            claim: Text::new(format!("observed header X-Api-Key: {hdr_val}")).unwrap(),
            evidence: EvidenceRef::Check {
                name: Text::new("header-check").unwrap(),
                passed: true,
            },
        },
        DraftFact {
            claim: Text::new("env guard check ran").unwrap(),
            evidence: EvidenceRef::Check {
                name: Text::new(format!("PGPASSWORD={check_val}")).unwrap(),
                passed: true,
            },
        },
    ];
    draft.open = vec![
        Blocker::Decision {
            question: Text::new(format!("Should we drop Cookie: {cookie_val}?")).unwrap(),
        },
        Blocker::Environment {
            what: Text::new(format!("Missing PGPASSWORD={env_val}")).unwrap(),
        },
    ];

    let masked = redact_draft_credentials(&mut draft);
    let note = format_masked_fields(&masked);
    for expected in [
        "5 field(s):",
        "$.summary [prefixed-key]",
        "$.facts[1].claim [credential-header]",
        "$.facts[2].evidence.name [secret-assignment]",
        "$.open[0].question [credential-header]",
        "$.open[1].what [secret-assignment]",
    ] {
        assert!(note.contains(expected), "missing `{expected}` in `{note}`");
    }
    for secret in [pat, &hdr_val, &cookie_val, &env_val, &check_val] {
        assert!(!note.contains(secret), "secret leaked into log: {note}");
    }

    let sealing = Sealing {
        task: 1955,
        contract: draft.contract,
        commit: CommitId::new("c41a2b3d4e5f60718293a4b5c6d7e8f901234567").unwrap(),
        touched: BTreeSet::new(),
    };
    let (packet, _) = seal(draft, sealing, &FakeTree::default()).unwrap();
    spawn_postgres::credential_free("handoff", &packet)
        .expect("masked sealed packet must pass credential_free");
    let encoded = String::from_utf8(packet.encode().unwrap()).unwrap();
    assert!(encoded.contains("[redacted]"), "{encoded}");
    for secret in [pat, &hdr_val, &cookie_val, &env_val, &check_val] {
        assert!(
            !encoded.contains(secret),
            "secret leaked into packet: {encoded}"
        );
    }
}

#[test]
fn handoff_preseal_redaction_masks_outcome_blocked_and_failed() {
    use super::super::seal::{format_masked_fields, redact_draft_credentials};
    use spawn_core::coord::{Blocker, Failure, NonEmpty, Outcome};

    let basic_b64 = format!("{}{}", "dXNlcjp", "wYXNzMTIz");
    let err_secret = format!("{}{}", "errpw", "4455");
    let why_secret = format!("{}{}", "whypw", "6677");

    let base = HandoffDraft::decode(GOLDEN_DRAFT).unwrap();
    let sealing = |contract: Sha256| Sealing {
        task: 1937,
        contract,
        commit: CommitId::new("c41a2b3d4e5f60718293a4b5c6d7e8f901234567").unwrap(),
        touched: BTreeSet::new(),
    };

    let mut blocked = base.clone();
    blocked.artifacts.clear();
    blocked.facts.clear();
    blocked.outcome = Outcome::Blocked {
        on: NonEmpty::new(vec![Blocker::Environment {
            what: Text::new(format!("Authorization: Basic {basic_b64}")).unwrap(),
        }])
        .unwrap(),
    };
    let masked = redact_draft_credentials(&mut blocked);
    let note = format_masked_fields(&masked);
    assert!(
        note.contains("$.outcome.on[0].what [credential-header]"),
        "{note}"
    );
    assert!(!note.contains(&basic_b64), "{note}");
    let (pkt, _) = seal(blocked, sealing(base.contract), &FakeTree::default()).unwrap();
    spawn_postgres::credential_free("handoff", &pkt).unwrap();
    assert!(
        !String::from_utf8(pkt.encode().unwrap())
            .unwrap()
            .contains(&basic_b64)
    );

    let mut infeasible = base.clone();
    infeasible.artifacts.clear();
    infeasible.facts.clear();
    infeasible.outcome = Outcome::Failed {
        failure: Failure::Infeasible {
            why: Text::new(format!("bad PGPASSWORD={why_secret}")).unwrap(),
        },
    };
    let masked = redact_draft_credentials(&mut infeasible);
    assert_eq!(masked[0].path, "$.outcome.failure.why");
    let (pkt, _) = seal(infeasible, sealing(base.contract), &FakeTree::default()).unwrap();
    spawn_postgres::credential_free("handoff", &pkt).unwrap();

    let mut engine = base.clone();
    engine.artifacts.clear();
    engine.facts.clear();
    engine.outcome = Outcome::Failed {
        failure: Failure::Engine {
            error: Text::new(format!("failed with PGPASSWORD={err_secret}")).unwrap(),
        },
    };
    let masked = redact_draft_credentials(&mut engine);
    assert_eq!(masked[0].path, "$.outcome.failure.error");
    let (pkt, _) = seal(engine, sealing(base.contract), &FakeTree::default()).unwrap();
    spawn_postgres::credential_free("handoff", &pkt).unwrap();
    assert!(
        !String::from_utf8(pkt.encode().unwrap())
            .unwrap()
            .contains(&err_secret)
    );
}

#[test]
fn handoff_preseal_redaction_leaves_benign_draft_byte_identical() {
    use super::super::seal::redact_draft_credentials;

    let mut original = HandoffDraft::decode(GOLDEN_DRAFT).unwrap();
    original.artifacts.clear();
    original.summary = Text::new(
        "Companion turn-stream work verified; release.ll=26fae89176e8 matches the build.",
    )
    .unwrap();
    original.facts = vec![DraftFact {
        claim: Text::new("release.ll=26fae89176e8 reproduced green").unwrap(),
        evidence: EvidenceRef::Test {
            name: Text::new("companionApplyLiveProgressSupportsBothPrefixesAndUpdatesTurnPhase")
                .unwrap(),
            passed: true,
        },
    }];
    let mut candidate = original.clone();
    let masked = redact_draft_credentials(&mut candidate);
    assert!(masked.is_empty(), "unexpected masking: {masked:?}");
    assert_eq!(candidate, original);

    let sealing = Sealing {
        task: 1943,
        contract: original.contract,
        commit: CommitId::new("c41a2b3d4e5f60718293a4b5c6d7e8f901234567").unwrap(),
        touched: BTreeSet::new(),
    };
    let (p1, d1) = seal(original, sealing.clone(), &FakeTree::default()).unwrap();
    let (p2, d2) = seal(candidate, sealing, &FakeTree::default()).unwrap();
    assert_eq!(d1, d2);
    assert_eq!(p1.encode().unwrap(), p2.encode().unwrap());
}

#[test]
fn handoff_preseal_redaction_handles_near_cap_and_keeps_belt_and_braces_refusal() {
    use super::super::seal::redact_draft_credentials;

    let short_val = format!("{}{}", "ab", "91z");
    let base = HandoffDraft::decode(GOLDEN_DRAFT).unwrap();
    let contract = base.contract;
    let sealing = || Sealing {
        task: 1952,
        contract,
        commit: CommitId::new("c41a2b3d4e5f60718293a4b5c6d7e8f901234567").unwrap(),
        touched: BTreeSet::new(),
    };

    // Short secret in the middle of a 300-byte claim grows past 300 bytes on
    // masking, then fits cleanly with an ellipsis and passes credential_free.
    let prefix = format!("api_key={short_val} ");
    let mid_claim = format!("{prefix}{}", "a".repeat(300 - prefix.len()));
    assert_eq!(mid_claim.len(), 300);
    let mut mid = base.clone();
    mid.artifacts.clear();
    mid.facts = vec![DraftFact {
        claim: Text::new(mid_claim).unwrap(),
        evidence: EvidenceRef::Check {
            name: Text::new("cap-mid").unwrap(),
            passed: true,
        },
    }];
    let masked = redact_draft_credentials(&mut mid);
    assert_eq!(masked.len(), 1);
    assert!(mid.facts[0].claim.as_str().ends_with("..."));
    let (mid_pkt, _) = seal(mid, sealing(), &FakeTree::default()).unwrap();
    spawn_postgres::credential_free("handoff", &mid_pkt).unwrap();
    assert!(!mid_pkt.facts[0].claim.as_str().contains(&short_val));

    // Short secret at the exact tail cannot safely truncate without clipping
    // `[redacted]`, so it stays untouched and credential_free refuses it.
    let suffix = format!(" api_key={short_val}");
    let tail_claim = format!("{}{suffix}", "a".repeat(300 - suffix.len()));
    assert_eq!(tail_claim.len(), 300);
    let mut tail = base.clone();
    tail.artifacts.clear();
    tail.facts = vec![DraftFact {
        claim: Text::new(tail_claim).unwrap(),
        evidence: EvidenceRef::Check {
            name: Text::new("cap-tail").unwrap(),
            passed: true,
        },
    }];
    assert!(redact_draft_credentials(&mut tail).is_empty());
    let (tail_pkt, _) = seal(tail, sealing(), &FakeTree::default()).unwrap();
    let msg = spawn_postgres::credential_free("handoff", &tail_pkt)
        .unwrap_err()
        .to_string();
    assert!(msg.contains("$.facts[0].claim"), "{msg}");
    assert!(msg.contains("secret-assignment"), "{msg}");
    assert!(!msg.contains(&short_val), "{msg}");

    // RepoPath fields are never mutated; credential_free still refuses them.
    let hdr_val = format!("{}{}", "pathval", "12345");
    let weird_path = format!("logs/X-Api-Key: {hdr_val}.txt");
    let mut with_path = base;
    with_path.facts.clear();
    with_path.artifacts = vec![rp(&weird_path)];
    assert!(redact_draft_credentials(&mut with_path).is_empty());
    let (path_pkt, _) = seal(with_path, sealing(), &FakeTree::with_files(&[&weird_path])).unwrap();
    let msg = spawn_postgres::credential_free("handoff", &path_pkt)
        .unwrap_err()
        .to_string();
    assert!(msg.contains("$.artifacts[0].path"), "{msg}");
    assert!(msg.contains("credential-header"), "{msg}");
    assert!(!msg.contains(&hdr_val), "{msg}");
}

#[test]
fn handoff_preseal_redaction_log_caps_named_fields() {
    use super::super::seal::{MaskedField, format_masked_fields};

    let entries: Vec<MaskedField> = (0..11)
        .map(|i| MaskedField {
            path: format!("$.facts[{i}].claim"),
            rules: vec!["credential-header"],
        })
        .collect();
    let note = format_masked_fields(&entries);
    assert!(note.contains("11 field(s):"), "{note}");
    assert!(note.contains("and 3 more field(s)"), "{note}");
    assert_eq!(note.matches("$.facts[").count(), 8);
}

fn edited_golden(f: impl FnOnce(&mut serde_json::Value)) -> Vec<u8> {
    let mut v: serde_json::Value = serde_json::from_slice(&GOLDEN_DRAFT[MAGIC.len()..]).unwrap();
    f(&mut v);
    serde_json::to_vec(&v).unwrap()
}

#[test]
fn handoff_seal_truncates_open_and_outcome_blocked_prose() {
    use spawn_core::coord::{Blocker, Outcome};

    // open[0].question at 616B: strict parse fails, seal-time fits <= 512B and round-trips.
    let open_616 = edited_golden(|v| {
        v["open"] = serde_json::json!([{"type": "decision", "question": "q".repeat(616)}]);
    });
    assert!(parse_draft(&open_616).is_err());
    let fitted = parse_draft_for_seal(&open_616).expect("auto-fit 616B open[0].question");
    let Blocker::Decision { ref question } = fitted.open[0] else {
        panic!("expected decision blocker");
    };
    assert!(question.as_str().len() == 512 && question.as_str().ends_with("..."));
    let contract = fitted.contract;
    let (pkt, _) = seal(
        fitted,
        Sealing {
            task: 1983,
            contract,
            commit: CommitId::new("c41a2b3d4e5f60718293a4b5c6d7e8f901234567").unwrap(),
            touched: rps(&[PROMPTS]),
        },
        &FakeTree::with_files(&[PROMPTS]),
    )
    .expect("seal fitted open[0]");
    assert_eq!(HandoffPacket::decode(&pkt.encode().unwrap()).unwrap(), pkt);

    // open[*] with Decision, Environment, and Dependency side-by-side.
    let open_mix = edited_golden(|v| {
        v["open"] = serde_json::json!([
            {"type": "decision", "question": "d".repeat(616)},
            {"type": "environment", "what": "e".repeat(616)},
            {"type": "dependency", "task": 9}
        ]);
    });
    let fitted = parse_draft_for_seal(&open_mix).expect("auto-fit mixed open[*]");
    assert!(
        matches!(&fitted.open[0], Blocker::Decision { question } if question.as_str().len() == 512 && question.as_str().ends_with("..."))
    );
    assert!(
        matches!(&fitted.open[1], Blocker::Environment { what } if what.as_str().len() == 512 && what.as_str().ends_with("..."))
    );
    assert!(matches!(fitted.open[2], Blocker::Dependency { task: 9 }));

    // outcome.on[*] (Blocked) with Decision and Environment.
    let blocked = edited_golden(|v| {
        v["outcome"] = serde_json::json!({
            "type": "blocked",
            "on": [
                {"type": "decision", "question": "b".repeat(616)},
                {"type": "environment", "what": "w".repeat(616)}
            ]
        });
    });
    assert!(parse_draft(&blocked).is_err());
    let fitted = parse_draft_for_seal(&blocked).expect("auto-fit outcome.on[*]");
    let Outcome::Blocked { on } = fitted.outcome else {
        panic!("expected blocked");
    };
    assert!(
        matches!(&on[0], Blocker::Decision { question } if question.as_str().len() == 512 && question.as_str().ends_with("..."))
    );
    assert!(
        matches!(&on[1], Blocker::Environment { what } if what.as_str().len() == 512 && what.as_str().ends_with("..."))
    );
}

#[test]
fn handoff_seal_truncates_failure_claims_and_multiple_fields() {
    use spawn_core::coord::{Blocker, Failure, Outcome};

    // outcome.failure.why (1024B exact vs 1300B truncated) & error (512B exact vs 700B truncated).
    let why_exact = edited_golden(|v| {
        v["outcome"] = serde_json::json!({"type": "failed", "failure": {"type": "infeasible", "why": "y".repeat(1024)}});
    });
    let exact = parse_draft(&why_exact).expect("1024B why valid");
    assert!(
        matches!(exact.outcome, Outcome::Failed { failure: Failure::Infeasible { ref why } } if why.as_str().len() == 1024 && !why.as_str().ends_with("..."))
    );

    let why_over = edited_golden(|v| {
        v["outcome"] = serde_json::json!({"type": "failed", "failure": {"type": "infeasible", "why": "y".repeat(1300)}});
    });
    assert!(parse_draft(&why_over).is_err());
    let fitted = parse_draft_for_seal(&why_over).expect("auto-fit 1300B why");
    assert!(
        matches!(fitted.outcome, Outcome::Failed { failure: Failure::Infeasible { ref why } } if why.as_str().len() == 1024 && why.as_str().ends_with("..."))
    );

    let err_exact = edited_golden(|v| {
        v["outcome"] = serde_json::json!({"type": "failed", "failure": {"type": "engine", "error": "x".repeat(512)}});
    });
    assert!(
        matches!(parse_draft(&err_exact).unwrap().outcome, Outcome::Failed { failure: Failure::Engine { ref error } } if error.as_str().len() == 512 && !error.as_str().ends_with("..."))
    );

    let err_over = edited_golden(|v| {
        v["outcome"] = serde_json::json!({"type": "failed", "failure": {"type": "engine", "error": "x".repeat(700)}});
    });
    assert!(parse_draft(&err_over).is_err());
    assert!(
        matches!(parse_draft_for_seal(&err_over).unwrap().outcome, Outcome::Failed { failure: Failure::Engine { ref error } } if error.as_str().len() == 512 && error.as_str().ends_with("..."))
    );

    // facts[*].claim + simultaneous multi-field truncation in one pass.
    let multi = edited_golden(|v| {
        v["summary"] = "s".repeat(2500).into();
        v["open"] = serde_json::json!([{"type": "decision", "question": "q".repeat(616)}]);
        v["outcome"] = serde_json::json!({"type": "blocked", "on": [{"type": "environment", "what": "w".repeat(616)}]});
        v["facts"][0]["claim"] = "c".repeat(420).into();
        v["facts"][1]["claim"] = "k".repeat(300).into();
    });
    let fitted = parse_draft_for_seal(&multi).expect("auto-fit multiple prose fields at once");
    assert!(fitted.summary.as_str().len() == 2048 && fitted.summary.as_str().ends_with("..."));
    assert!(
        matches!(&fitted.open[0], Blocker::Decision { question } if question.as_str().len() == 512 && question.as_str().ends_with("..."))
    );
    assert!(
        matches!(&fitted.outcome, Outcome::Blocked { on } if matches!(&on[0], Blocker::Environment { what } if what.as_str().len() == 512 && what.as_str().ends_with("...")))
    );
    assert!(
        fitted.facts[0].claim.as_str().len() == 300
            && fitted.facts[0].claim.as_str().ends_with("...")
    );
    assert!(
        fitted.facts[1].claim.as_str().len() == 300
            && !fitted.facts[1].claim.as_str().ends_with("...")
    );
}

#[test]
fn handoff_seal_truncation_utf8_boundaries_and_edge_guards() {
    // 2-byte, 3-byte, and 4-byte UTF-8 chars straddling max_bytes - 3 at offsets 0..4.
    for ch in ['é', '中', '🔥'] {
        for off in 0..4usize {
            let input = format!("{}{}", "a".repeat(off), ch.to_string().repeat(260));
            assert!(input.len() > 512 && input.len() <= 16 * 1024);
            let out = truncate_prose(&input, 512).expect("utf-8 truncation");
            let expected_prefix = off + ((509 - off) / ch.len_utf8()) * ch.len_utf8();
            assert!(out.len() <= 512 && out.ends_with("..."));
            assert_eq!(out.len(), expected_prefix + 3);
        }
    }

    // Via parse_draft_for_seal across open[0], outcome.failure.why, and facts[0].claim.
    let utf8_draft = edited_golden(|v| {
        v["open"] = serde_json::json!([
            {"type": "decision", "question": "中".repeat(206)},
            {"type": "environment", "what": format!("ab{}", "🔥".repeat(154))}
        ]);
        v["outcome"] = serde_json::json!({"type": "failed", "failure": {"type": "infeasible", "why": "中".repeat(400)}});
        v["facts"][0]["claim"] = "🔥".repeat(100).into();
    });
    let fitted = parse_draft_for_seal(&utf8_draft).expect("auto-fit multi-byte UTF-8 draft");
    assert!(
        matches!(&fitted.open[0], spawn_core::coord::Blocker::Decision { question } if question.as_str().len() <= 512 && question.as_str().ends_with("..."))
    );
    assert!(
        matches!(&fitted.open[1], spawn_core::coord::Blocker::Environment { what } if what.as_str().len() <= 512 && what.as_str().ends_with("..."))
    );
    assert!(
        matches!(&fitted.outcome, spawn_core::coord::Outcome::Failed { failure: spawn_core::coord::Failure::Infeasible { why } } if why.as_str().len() <= 1024 && why.as_str().ends_with("..."))
    );
    assert!(
        fitted.facts[0].claim.as_str().len() <= 300
            && fitted.facts[0].claim.as_str().ends_with("...")
    );

    // Edge guards: whitespace-only prefix, within-cap text, and tiny max_bytes (<= 3).
    let spaces = format!("{}tail", " ".repeat(600));
    assert_eq!(truncate_prose(&spaces, 512), None);
    let space_draft = edited_golden(|v| {
        v["open"] = serde_json::json!([{"type": "decision", "question": spaces}]);
    });
    assert!(parse_draft_for_seal(&space_draft).is_err());
    assert_eq!(truncate_prose(&"a".repeat(512), 512), None);
    for tiny in 0..=3usize {
        assert_eq!(truncate_prose("abcdef", tiny), None);
    }
}

#[test]
fn handoff_seal_truncation_control_chars() {
    // Allowed whitespace controls (\n, \t) truncate cleanly.
    let ok_ws = edited_golden(|v| {
        v["open"] = serde_json::json!([{"type": "decision", "question": format!("line1\n\t{}", "q".repeat(610))}]);
        v["facts"][0]["claim"] = format!("c1\t\n{}", "c".repeat(400)).into();
    });
    let fitted = parse_draft_for_seal(&ok_ws).expect("allow newline and tab");
    assert!(fitted.facts[0].claim.as_str().ends_with("..."));
    assert!(
        matches!(&fitted.open[0], spawn_core::coord::Blocker::Decision { question } if question.as_str().ends_with("..."))
    );

    // Disallowed controls in either prefix or truncated tail are rejected.
    for ctl in ['\0', '\x07', '\r', '\x1b'] {
        let prefix_ctl = format!("{ctl}{}", "a".repeat(615));
        let tail_ctl = format!("{}{ctl}tail", "a".repeat(615));
        assert_eq!(truncate_prose(&prefix_ctl, 512), None);
        assert_eq!(truncate_prose(&tail_ctl, 512), None);
        for bad in [&prefix_ctl, &tail_ctl] {
            let b_open = edited_golden(|v| {
                v["open"] = serde_json::json!([{"type": "decision", "question": bad}]);
            });
            assert!(
                parse_draft_for_seal(&b_open)
                    .unwrap_err()
                    .describe()
                    .contains("`open[0]`")
            );
            let b_out = edited_golden(|v| {
                v["outcome"] = serde_json::json!({"type": "failed", "failure": {"type": "engine", "error": bad}});
            });
            assert!(
                parse_draft_for_seal(&b_out)
                    .unwrap_err()
                    .describe()
                    .contains("`outcome`")
            );
            let b_fact = edited_golden(|v| v["facts"][0]["claim"] = bad.clone().into());
            assert!(
                parse_draft_for_seal(&b_fact)
                    .unwrap_err()
                    .describe()
                    .contains("`facts[0]`")
            );
        }
    }
}

#[test]
fn handoff_seal_truncation_enforces_16k_ceiling() {
    // Exact 16 KiB ceiling truncates; 16 KiB + 1 is rejected across every prose field.
    let exact_16k = "a".repeat(16 * 1024);
    let over_16k = "a".repeat(16 * 1024 + 1);
    for (bytes, cap) in [
        (
            edited_golden(|v| {
                v["open"] = serde_json::json!([{"type": "decision", "question": &exact_16k}]);
            }),
            512usize,
        ),
        (
            edited_golden(|v| {
                v["outcome"] = serde_json::json!({"type": "failed", "failure": {"type": "infeasible", "why": &exact_16k}});
            }),
            1024,
        ),
        (
            edited_golden(|v| v["facts"][0]["claim"] = exact_16k.as_str().into()),
            300,
        ),
    ] {
        let d = parse_draft_for_seal(&bytes).expect("exact 16 KiB allowed");
        assert!(match cap {
            512 =>
                matches!(&d.open[0], spawn_core::coord::Blocker::Decision { question } if question.as_str().len() == 512),
            1024 =>
                matches!(&d.outcome, spawn_core::coord::Outcome::Failed { failure: spawn_core::coord::Failure::Infeasible { why } } if why.as_str().len() == 1024),
            _ => d.facts[0].claim.as_str().len() == 300,
        });
    }
    for (bytes, field) in [
        (
            edited_golden(|v| v["summary"] = over_16k.as_str().into()),
            "`summary`",
        ),
        (
            edited_golden(|v| {
                v["open"] = serde_json::json!([{"type": "decision", "question": &over_16k}]);
            }),
            "`open[0]`",
        ),
        (
            edited_golden(|v| {
                v["outcome"] = serde_json::json!({"type": "blocked", "on": [{"type": "environment", "what": &over_16k}]});
            }),
            "`outcome`",
        ),
        (
            edited_golden(|v| {
                v["outcome"] = serde_json::json!({"type": "failed", "failure": {"type": "infeasible", "why": &over_16k}});
            }),
            "`outcome`",
        ),
        (
            edited_golden(|v| {
                v["outcome"] = serde_json::json!({"type": "failed", "failure": {"type": "engine", "error": &over_16k}});
            }),
            "`outcome`",
        ),
        (
            edited_golden(|v| v["facts"][0]["claim"] = over_16k.as_str().into()),
            "`facts[0]`",
        ),
    ] {
        let err = parse_draft_for_seal(&bytes)
            .expect_err("over 16 KiB refused")
            .describe();
        assert!(err.contains(field), "expected {field} in refusal: {err}");
    }
}

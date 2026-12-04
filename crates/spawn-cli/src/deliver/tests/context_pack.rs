#![cfg(test)]

//! A task's context pack (Phase 2A): one serializer for the files written
//! here and the archive sent to a node. The archive is a deterministic
//! plain ustar (the same pack is always the same bytes, `tar` reads it as
//! it is), its members' names are refused past what ustar holds or what a
//! relative path is, and its manifest names every other member's sha256. A
//! resident's memory folds its newest sealed handoffs, at most
//! `MEMORY_RECORD_CAP` and `MEMORY_PACKET_BYTES` of packets, whole; a
//! feature-map slice is the features the contract's leases fall in.

use std::collections::{BTreeMap, BTreeSet};

use spawn_core::coord::{
    Canonical, ContextBundle, FileLockLease, HandoffPacket, Invariant, LeaseMode, LeasePath,
    RepoPath, Sha256,
};

use super::super::context_files::referenced;
use super::super::context_pack::{
    BUNDLE, CONTRACT, ContextPack, FEATURE_SLICE, MANIFEST, MEMORY, MEMORY_PACKET_BYTES,
    MEMORY_RECORD_CAP, PACK_VERSION, Record, ResidentMemory, feature_slice, pack_cap, record_entry,
    unpack, ustar,
};
use super::context_files::{Scratch, bundle, store, stored};

const PACKET: &[u8] =
    include_bytes!("../../../../spawn-core/testdata/context-v1/handoff-packet.ctx");

/// The golden packet, rebound to `task`, its digest beside it.
fn packet(task: i64) -> (Sha256, HandoffPacket) {
    let mut packet = HandoffPacket::decode(PACKET).expect("the golden packet");
    packet.task = task;
    (packet.digest().expect("a digest"), packet)
}

/// [`packet`] grown past 40 KiB by `touched` paths of its own.
fn heavy(task: i64) -> (Sha256, HandoffPacket) {
    let (_, mut packet) = packet(task);
    packet.touched = (0..1500)
        .map(|n| {
            RepoPath::new(format!("src/generated/task_{task}/file_{n:05}.rs")).expect("a path")
        })
        .collect();
    (packet.digest().expect("within its cap"), packet)
}

fn dir(path: &str) -> FileLockLease {
    FileLockLease {
        path: LeasePath::Dir(RepoPath::new(path).expect("a path")),
        mode: LeaseMode::Exclusive,
    }
}

#[test]
fn a_contracted_pack_names_its_contract_bundle_and_records_and_a_manifest_of_them() {
    let scratch = Scratch::new("pack-entries");
    let cas = store(&scratch);
    let held = stored(&cas, 701, "pack");
    let pack = ContextPack::contracted(701, &held, &cas, None).expect("a pack");
    assert!(pack.contracted_pack());
    let entries = pack.entries();
    let mut expected: BTreeSet<String> = [CONTRACT, BUNDLE, MANIFEST]
        .into_iter()
        .map(str::to_string)
        .collect();
    expected.insert(record_entry(&held.digest));
    for digest in referenced(&held) {
        expected.insert(record_entry(&digest));
    }
    assert_eq!(entries.keys().cloned().collect::<BTreeSet<_>>(), expected);
    assert_eq!(Sha256::of(&entries[CONTRACT]), held.digest);
    assert_eq!(entries[CONTRACT], entries[&record_entry(&held.digest)]);
    assert_eq!(
        Sha256::of(&entries[BUNDLE]),
        held.contract.context.bundle,
        "the bundle the contract names"
    );
    // The manifest: version 1 and the sha256 of every other member.
    let manifest: serde_json::Value =
        serde_json::from_slice(&entries[MANIFEST]).expect("the manifest");
    assert_eq!(manifest["version"], PACK_VERSION);
    let digests = manifest["digests"].as_object().expect("its digests");
    assert_eq!(digests.len(), entries.len() - 1);
    for (name, bytes) in &entries {
        if name != MANIFEST {
            assert_eq!(digests[name], Sha256::of(bytes).to_string(), "{name}");
        }
    }
    // A record the store does not hold: no pack, nothing to send.
    let mut missing = held.clone();
    missing.contract.context.bundle = Sha256::of(b"never stored");
    missing.digest = missing.contract.digest().expect("a digest");
    let refused = ContextPack::contracted(701, &missing, &cas, None).expect_err("a record missing");
    assert!(refused.contains("does not hold"), "{refused}");
    // Another task's contract is not this task's.
    assert!(ContextPack::contracted(702, &held, &cas, None).is_err());
}

/// Every record a contract's bundle names goes with it: its facts, its
/// decisions in force and its invariants' protected lists, each under
/// `records/` and in the archive (never its goal, which is no record). One
/// the store lacks, or a bundle that is none, refuses the pack.
#[test]
fn a_pack_carries_every_record_its_bundle_names_or_is_refused() {
    let scratch = Scratch::new("pack-bundle-records");
    let cas = store(&scratch);
    let fact = cas
        .put_bytes(b"spawn-context-v1\n{\"fact\":1}")
        .expect("a fact");
    let decision = cas
        .put_bytes(b"spawn-context-v1\n{\"decision\":1}")
        .expect("a decision");
    let list = cas.put_bytes(b"# bundled\nweb/\n").expect("a list");
    let packed = |named: &ContextBundle| {
        let mut held = stored(&cas, 704, "bundled");
        held.contract.context.bundle = cas.put(named).expect("put the bundle");
        held.digest = held.contract.digest().expect("a digest");
        ContextPack::contracted(704, &held, &cas, None)
    };
    let mut full = bundle(1, "bundled");
    full.facts = [fact].into();
    full.decisions = [decision].into();
    full.invariants = [Invariant::ProtectedPathsUntouched { list }].into();
    let pack = packed(&full).expect("a pack");
    let entries = pack.entries();
    let archived = unpack(&pack.archive().expect("an archive")).expect("read back");
    for digest in [fact, decision, list] {
        let held = cas.get(&digest).expect("read").expect("held");
        assert_eq!(entries[&record_entry(&digest)], held, "{digest}");
        assert_eq!(archived[&record_entry(&digest)], held, "{digest}");
    }
    assert!(
        !pack.records().contains_key(&full.goal),
        "the goal is no record"
    );
    let absent = Sha256::of(b"never stored");
    for lacks in 0..3 {
        let mut lacking = full.clone();
        match lacks {
            0 => lacking.facts.insert(absent),
            1 => lacking.decisions.insert(absent),
            _ => lacking
                .invariants
                .insert(Invariant::ProtectedPathsUntouched { list: absent }),
        };
        let refused = packed(&lacking).expect_err("a record missing");
        assert!(
            refused.contains("does not hold") && refused.contains("its bundle names"),
            "{refused}"
        );
    }
    let mut corrupt = stored(&cas, 704, "corrupt");
    corrupt.contract.context.bundle = cas
        .put_bytes(b"spawn-context-v1\n{\"not\":\"a bundle\"}")
        .expect("put");
    corrupt.digest = corrupt.contract.digest().expect("a digest");
    let refused = ContextPack::contracted(704, &corrupt, &cas, None).expect_err("no bundle");
    assert!(refused.contains("is no bundle"), "{refused}");
}

#[test]
fn the_archive_is_a_deterministic_plain_ustar_of_the_entries() {
    let scratch = Scratch::new("pack-archive");
    let cas = store(&scratch);
    let held = stored(&cas, 703, "archive");
    let memory = ResidentMemory::fold("agent_resident_r", &[packet(11), packet(12)])
        .expect("folded")
        .expect("a memory");
    let pack = ContextPack::contracted(703, &held, &cas, None)
        .expect("a pack")
        .with_memory(Some(memory.clone()));
    let archive = pack.archive().expect("an archive");
    assert_eq!(
        archive,
        pack.clone().archive().expect("again"),
        "the same bytes"
    );
    assert_eq!(archive.len() % 512, 0, "whole blocks");
    let entries = pack.entries();
    assert_eq!(unpack(&archive).expect("read back"), entries);
    assert_eq!(entries[MEMORY], memory.memory.bytes);
    for packet in &memory.packets {
        assert_eq!(entries[&record_entry(&packet.digest)], packet.bytes);
    }
    // Names in order, each header's name its member's: nothing else.
    let names: Vec<&String> = entries.keys().collect();
    let mut sorted = names.clone();
    sorted.sort();
    assert_eq!(names, sorted);
    // A memory-only pack carries no contract: its worker reports in prose.
    let memory_only = ContextPack::default().with_memory(Some(memory));
    assert!(!memory_only.contracted_pack());
    assert!(!memory_only.entries().contains_key(CONTRACT));
}

/// `tar` reads the archive as it is: the same names and bytes, regular
/// files only, mode 0644 (what Go's `archive/tar` reads too).
#[test]
fn tar_unpacks_the_archive_as_it_is() {
    let scratch = Scratch::new("pack-tar");
    let entries = BTreeMap::from([
        (MANIFEST.to_string(), b"{}".to_vec()),
        (
            record_entry(&Sha256::of(b"x")),
            b"spawn-context-v1\n{}".to_vec(),
        ),
        (FEATURE_SLICE.to_string(), vec![b'f'; 1300]),
        ("empty.json".to_string(), Vec::new()),
    ]);
    let archive = ustar(&entries).expect("an archive");
    let file = scratch.0.join("pack.tar");
    std::fs::write(&file, archive).expect("the archive");
    let out = scratch.0.join("out");
    std::fs::create_dir_all(&out).expect("a directory");
    let status = std::process::Command::new("tar")
        .arg("-xf")
        .arg(&file)
        .arg("-C")
        .arg(&out)
        .status()
        .expect("tar runs");
    assert!(status.success());
    for (name, bytes) in &entries {
        let path = out.join(name);
        assert_eq!(&std::fs::read(&path).expect(name), bytes, "{name}");
        let meta = std::fs::symlink_metadata(&path).expect(name);
        assert!(meta.is_file(), "{name}");
    }
}

#[test]
fn a_member_name_is_a_short_relative_path_of_plain_components() {
    let long = "a".repeat(101);
    for bad in [
        "",
        "/etc/passwd",
        "../x",
        "a/../b",
        "a/./b",
        "a//b",
        "a/",
        "a\\b",
        "a b",
        "é.json",
        long.as_str(),
    ] {
        let entries = BTreeMap::from([(bad.to_string(), b"x".to_vec())]);
        assert!(ustar(&entries).is_err(), "{bad:?}");
    }
    let longest = format!("records/{}.json", "a".repeat(87));
    assert_eq!(longest.len(), 100);
    let entries = BTreeMap::from([(longest, b"x".to_vec())]);
    ustar(&entries).expect("100 bytes fit a ustar name");
    // A record's entry always fits.
    assert!(record_entry(&Sha256::of(b"y")).len() < 100);
}

#[test]
fn a_memory_folds_the_newest_handoffs_whole_within_its_caps() {
    assert_eq!(
        ResidentMemory::fold("agent_resident_r", &[]).expect("folded"),
        None,
        "no handoff, no memory"
    );
    let sealed: Vec<_> = (1..=12).map(packet).collect();
    let folded = ResidentMemory::fold("agent_resident_r", &sealed)
        .expect("folded")
        .expect("a memory");
    assert_eq!(folded.packets.len(), MEMORY_RECORD_CAP);
    let memory = ResidentMemory::decode(&folded.memory.bytes).expect("a canonical record");
    assert_eq!(folded.memory.digest, memory.digest().expect("a digest"));
    let tasks: Vec<i64> = memory.handoffs.iter().map(|kept| kept.task).collect();
    assert_eq!(tasks, (1..=8).collect::<Vec<_>>(), "the newest, in order");
    for (kept, (digest, packet)) in memory.handoffs.iter().zip(&sealed) {
        assert_eq!(kept.handoff, *digest);
        assert_eq!(kept.commit, packet.commit);
        assert_eq!(kept.summary, packet.summary);
    }
    // The same handoffs fold to the same bytes.
    let again = ResidentMemory::fold("agent_resident_r", &sealed).expect("again");
    assert_eq!(again.expect("a memory"), folded);
    // Packets past the byte cap are left out, whole, the oldest first.
    let heavy: Vec<_> = (1..=6).map(heavy).collect();
    let sizes: Vec<usize> = heavy
        .iter()
        .map(|(_, packet)| packet.encode().expect("bytes").len())
        .collect();
    let fits = sizes
        .iter()
        .scan(0, |total, size| {
            *total += size;
            Some(*total)
        })
        .take_while(|total| *total <= MEMORY_PACKET_BYTES)
        .count();
    assert!(fits < heavy.len(), "the case reaches the cap: {sizes:?}");
    let cut = ResidentMemory::fold("agent_resident_r", &heavy)
        .expect("folded")
        .expect("a memory");
    assert_eq!(cut.packets.len(), fits);
    let carried: usize = cut.packets.iter().map(|packet| packet.bytes.len()).sum();
    assert!(carried <= MEMORY_PACKET_BYTES);
    // A packet that does not rebuild to its digest is refused.
    let (_, other) = packet(99);
    let forged = [(Sha256::of(b"forged"), other)];
    assert!(ResidentMemory::fold("agent_resident_r", &forged).is_err());
}

#[test]
fn a_feature_slice_is_the_features_the_leases_fall_in() {
    let registry = serde_json::json!({
        "schema_version": 1,
        "features": [
            {"id": "z-deliver", "title": "Delivery", "kind": "capability", "summary": "s",
             "files": ["crates/spawn-cli/src/deliver/mod.rs"], "relations": []},
            {"id": "a-gate", "title": "Gate", "kind": "capability", "summary": "g",
             "files": ["crates/spawn-gate/src/lib.rs", "**/*.rs"]},
            {"id": "m-web", "title": "Web", "kind": "domain", "summary": "w",
             "files": ["web/app.ts"]},
        ]
    })
    .to_string();
    let leases: BTreeSet<FileLockLease> = [dir("crates")].into();
    let slice = feature_slice(registry.as_bytes(), &leases).expect("a slice");
    let parsed: serde_json::Value = serde_json::from_slice(&slice.bytes).expect("JSON");
    assert_eq!(slice.digest, Sha256::of(&slice.bytes));
    assert_eq!(parsed["version"], PACK_VERSION);
    let ids: Vec<&str> = parsed["features"]
        .as_array()
        .expect("features")
        .iter()
        .map(|feature| feature["id"].as_str().expect("an id"))
        .collect();
    assert_eq!(ids, ["a-gate", "z-deliver"], "by id, the leased ones only");
    assert!(
        parsed["features"][1].get("relations").is_none(),
        "the slice's fields only"
    );
    let elsewhere: BTreeSet<FileLockLease> = [dir("docs")].into();
    assert_eq!(feature_slice(registry.as_bytes(), &elsewhere), None);
    assert_eq!(feature_slice(b"not json", &leases), None);
    // Written here as it is sent: a pack with a slice names it.
    let (pack, took) =
        ContextPack::default().with_feature_slice_if_fits(Some(slice.clone()), pack_cap());
    assert!(took);
    assert_eq!(pack.entries()[FEATURE_SLICE], slice.bytes);
}

/// The archive a node is sent is bounded exactly, and the bound is read
/// before anything is allocated: a pack counts every header, every byte,
/// every pad block and its manifest, so one whose archive is a single
/// byte over what it may be is refused with nothing built, and the very
/// same pack at exactly that size is built whole. A budget with no room
/// for a member refuses it before the store is asked, and a record the
/// store holds larger than the room left for it is refused by the
/// bounded read itself, its bytes never held.
#[test]
fn a_pack_is_bounded_exactly_and_a_record_over_its_room_is_never_read() {
    let scratch = Scratch::new("pack-bounded");
    let cas = store(&scratch);
    let held = stored(&cas, 705, "bounded");
    let pack = ContextPack::contracted(705, &held, &cas, None).expect("a pack");
    // What the pack counts for its archive is what the archive is.
    let archive = pack.archive().expect("an archive");
    assert_eq!(pack.within(usize::MAX), Ok(archive.len()));
    assert_eq!(pack.within(archive.len()), Ok(archive.len()));
    assert_eq!(
        pack.archive_within(archive.len()).expect("it fits").len(),
        archive.len(),
        "the same bytes at exactly its own size"
    );
    // One byte less than it needs: refused, and nothing is built.
    let tight = archive.len() - 1;
    let counted = pack.within(tight).expect_err("one byte over");
    assert!(counted.contains("over the"), "{counted}");
    let refused = pack.archive_within(tight).expect_err("one byte over");
    assert!(refused.contains("over the"), "{refused}");
    // A budget with no room for the contract itself is refused before
    // the store is asked for one record.
    let short = ContextPack::contracted_within(705, &held, &cas, None, 1024)
        .expect_err("no room for a pack at all");
    assert!(short.contains("over the"), "{short}");
    // And the records are read within the room left for them: the store
    // says how large the object is and hands over none of it.
    let bundle = held.contract.context.bundle;
    let over = cas.get_bounded(&bundle, 8).expect_err("over its room");
    assert!(over.contains("over the"), "{over}");
    assert!(
        cas.get_bounded(&bundle, 64 * 1024)
            .expect("read")
            .is_some_and(|bytes| Sha256::of(&bytes) == bundle),
        "not vacuous: the same record within its room is read"
    );
}

/// The feature-map slice is a hint, attached after the baseline the pack
/// was built against is published: one that fits is in the pack, and one
/// that would take the pack past its cap is left out — the pack goes
/// without the hint rather than the delivery not going at all — and what
/// goes is a whole archive within that cap either way.
#[test]
fn a_feature_slice_that_would_cross_the_cap_is_left_out_of_the_pack() {
    let scratch = Scratch::new("pack-slice-cap");
    let cas = store(&scratch);
    let held = stored(&cas, 706, "slice");
    let pack = ContextPack::contracted(706, &held, &cas, None).expect("a pack");
    let bare = pack.within(usize::MAX).expect("counted");
    let slice = Record::of(
        serde_json::json!({"version": PACK_VERSION, "features": []})
            .to_string()
            .into_bytes(),
    );
    let (carried, fits) = pack
        .clone()
        .with_feature_slice_if_fits(Some(slice.clone()), usize::MAX);
    assert!(fits, "room for the hint");
    assert_eq!(carried.entries()[FEATURE_SLICE], slice.bytes);
    // Exactly the room the pack takes without it: the hint does not fit.
    let (left_out, fits) = pack.with_feature_slice_if_fits(Some(slice), bare);
    assert!(!fits, "no room for the hint");
    assert!(!left_out.entries().contains_key(FEATURE_SLICE));
    let archive = left_out.archive_within(bare).expect("an archive within it");
    assert_eq!(archive.len(), bare);
    assert_eq!(
        unpack(&archive).expect("a plain ustar").len(),
        left_out.entries().len(),
        "every member of the pack, and nothing of the hint"
    );
}

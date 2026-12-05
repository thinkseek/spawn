//! `spawn context export-chain --tasks <id1[,id2,...]> [--cas-dir <dir>]`:
//! assemble a verifiable [`ChainBundle`] JSON directly from persisted
//! PostgreSQL coordination records (`coord_contracts`, `spawn_events`,
//! `spawn_snapshots`) and D6 CAS trees for consumption by
//! `spawn context verify-chain --trust-anchors <file> -`.

use std::collections::{BTreeMap, HashSet};
use std::io::Write;

use spawn_cas::{Digest, OnDamage, TreeEntryKind};
use spawn_core::coord::{
    BaseRef, ChainAttestation, ChainBundle, ChainLink, Invariant, MergeCandidateBinding,
    MerkleFileChange, NonEmpty, ProductionSource, ProofInputs, ProtectedList, RepoPath,
    ResultMerge, Sha256, Text, compute_proof_digest, is_documentation_path,
};
use spawn_host::CasMerkleStore;
use spawn_postgres::{TaskAcceptanceEvidence, TaskChainEvidence};

use super::verify_chain::MAX_CHAIN_BUNDLE_BYTES;
use crate::coord_store::cas::ContextCas;
use crate::coord_store::keys::{compute_d6_merkle_changes, open_existing_d6_cas};

/// Maximum blob size read from D6 into `touched_production_sources` per file (4 MiB).
const MAX_SOURCE_BLOB_BYTES: usize = 4 * 1024 * 1024;

/// Usage text for `spawn context export-chain`.
pub(crate) const EXPORT_CHAIN_USAGE: &str =
    "usage: spawn context export-chain --tasks <id1[,id2,...]> [--cas-dir <dir>]
      (assembles a self-contained ChainBundle JSON from persisted PG contracts, sealed
       handoffs, signed acceptance records, D6 Merkle diffs/sources, and protected lists
       for `spawn context verify-chain --trust-anchors <file> -`)";

/// Assemble a [`ChainBundle`] from persisted [`TaskChainEvidence`] slices,
/// base-to-result Merkle diffs, D6 production source snapshots, and digest-verified
/// protected-path lists.
pub(crate) fn build_bundle(
    evidences: &[TaskChainEvidence],
    merkle_by_task: &[Vec<MerkleFileChange>],
    sources_by_task: &[Vec<ProductionSource>],
    protected_lists: BTreeMap<Sha256, String>,
) -> Result<ChainBundle, String> {
    if evidences.is_empty() {
        return Err("at least one task is required to export a chain bundle".to_string());
    }
    if evidences.len() != merkle_by_task.len() || evidences.len() != sources_by_task.len() {
        return Err(format!(
            "evidence count ({}) does not match merkle ({}) / source ({}) slices",
            evidences.len(),
            merkle_by_task.len(),
            sources_by_task.len()
        ));
    }
    let anchor = evidences[0].held.contract.base.clone();
    let mut links = Vec::with_capacity(evidences.len());
    for ((evidence, merkle_changes), sources) in
        evidences.iter().zip(merkle_by_task).zip(sources_by_task)
    {
        let task = evidence.held.contract.task;
        let producer = Text::new(&evidence.producer)
            .map_err(|error| format!("task {task} producer {:?}: {error}", evidence.producer))?;
        let attestation = attestation_for(evidence)?;
        let result = BaseRef {
            commit: evidence.result_commit.clone(),
            snapshot: evidence.result_snapshot,
        };
        let result_merge = merge_binding_for(evidence)?;
        let proof = compute_proof_digest(&ProofInputs {
            contract: &evidence.held.digest,
            handoff: &evidence.handoff_digest,
            result: &result,
            result_merge: &result_merge,
            producer: &producer,
            attestation: &attestation,
            merkle_changes,
            sources,
        })
        .map_err(|error| format!("task {task} proof digest: {error}"))?;
        links.push(ChainLink {
            contract: evidence.held.contract.clone(),
            handoff: evidence.handoff.clone(),
            result,
            result_merge,
            producer,
            attestation,
            proof,
            merkle_changes: merkle_changes.clone(),
            touched_production_sources: sources.clone(),
        });
    }
    let links = NonEmpty::new(links).map_err(|error| format!("chain links: {error}"))?;
    Ok(ChainBundle {
        anchor,
        links,
        parent_contracts: Vec::new(),
        splits: Vec::new(),
        protected_paths: Vec::new(),
        protected_lists,
    })
}

fn merge_binding_for(evidence: &TaskChainEvidence) -> Result<ResultMerge, String> {
    if evidence.result_commit == evidence.handoff.commit {
        return Ok(ResultMerge::Direct {});
    }
    let result_parents = NonEmpty::new(evidence.result_parents.clone()).map_err(|error| {
        format!(
            "task {} merge result parents: {error}",
            evidence.held.contract.task
        )
    })?;
    Ok(ResultMerge::Merged(MergeCandidateBinding {
        base_snapshot: evidence.held.contract.base.snapshot,
        handoff_commit: evidence.handoff.commit.clone(),
        handoff_snapshot: evidence.handoff_snapshot,
        result_parents,
    }))
}

fn attestation_for(evidence: &TaskChainEvidence) -> Result<ChainAttestation, String> {
    let task = evidence.held.contract.task;
    match &evidence.acceptance {
        TaskAcceptanceEvidence::Unverified => Ok(ChainAttestation::Unverified {}),
        TaskAcceptanceEvidence::Gate {
            verifier,
            verifier_digest,
            evidence_digest,
            signature,
        } => Ok(ChainAttestation::Gate {
            verifier: Text::new(verifier)
                .map_err(|error| format!("task {task} verifier {verifier:?}: {error}"))?,
            verifier_digest: *verifier_digest,
            evidence_digest: *evidence_digest,
            signature: Text::new(signature)
                .map_err(|error| format!("task {task} gate signature: {error}"))?,
        }),
        TaskAcceptanceEvidence::Review {
            reviewer,
            evidence_digest,
            signature,
        } => Ok(ChainAttestation::Review {
            reviewer: Text::new(reviewer)
                .map_err(|error| format!("task {task} reviewer {reviewer:?}: {error}"))?,
            evidence_digest: *evidence_digest,
            signature: Text::new(signature)
                .map_err(|error| format!("task {task} review signature: {error}"))?,
        }),
    }
}

fn parse_tasks(raw: &str) -> Result<Vec<i64>, String> {
    let mut seen = HashSet::new();
    let mut ids = Vec::new();
    for part in raw.split(',') {
        let trimmed = part.trim();
        let id: i64 = trimmed
            .parse()
            .ok()
            .filter(|id| *id > 0)
            .ok_or_else(|| format!("--tasks expects positive task ids, not {part:?}"))?;
        if !seen.insert(id) {
            return Err(format!("duplicate task id {id} in --tasks"));
        }
        ids.push(id);
    }
    if ids.is_empty() {
        return Err("--tasks requires at least one task id".to_string());
    }
    Ok(ids)
}

struct CappedSourceWriter(Vec<u8>);

impl Write for CappedSourceWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if self.0.len().saturating_add(buf.len()) > MAX_SOURCE_BLOB_BYTES {
            return Err(std::io::Error::other("blob exceeds max source size"));
        }
        self.0.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn read_d6_blob_id(
    cas: &CasMerkleStore,
    tree_raw: &str,
    path: &RepoPath,
) -> Result<Digest, String> {
    let mut tree =
        Digest::parse(tree_raw).map_err(|error| format!("parse D6 tree {tree_raw}: {error}"))?;
    let components: Vec<&str> = path.as_str().split('/').collect();
    for (idx, name) in components.iter().enumerate() {
        let listing = cas
            .read_tree_cached_with(&tree, OnDamage::Keep)
            .map_err(|error| format!("read D6 tree {tree} for {path}: {error}"))?;
        let found = listing
            .entries
            .binary_search_by(|entry| entry.name.as_slice().cmp(name.as_bytes()))
            .map_err(|_| format!("result tree {tree_raw} missing {path}"))?;
        let entry = &listing.entries[found];
        let is_last = idx + 1 == components.len();
        match (entry.kind, is_last) {
            (TreeEntryKind::File | TreeEntryKind::Executable, true) => {
                let sz = usize::try_from(entry.size)
                    .map_err(|_| format!("{path} size {} overflows usize", entry.size))?;
                if sz > MAX_SOURCE_BLOB_BYTES {
                    return Err(format!(
                        "{path} is {sz} bytes, exceeding the {MAX_SOURCE_BLOB_BYTES}-byte export limit"
                    ));
                }
                return Ok(Digest::from_raw_sha256(entry.id));
            }
            (TreeEntryKind::Dir, false) => tree = Digest::from_raw_sha256(entry.id),
            (other, _) => {
                return Err(format!(
                    "result tree {tree_raw} has unexpected {other:?} at {path}"
                ));
            }
        }
    }
    Err(format!("empty path {path}"))
}

fn read_d6_sources_strict(
    cas: &CasMerkleStore,
    evidence: &TaskChainEvidence,
    merkle_changes: &[MerkleFileChange],
) -> Result<Vec<ProductionSource>, String> {
    let task = evidence.held.contract.task;
    let mut sources = Vec::new();
    for change in merkle_changes {
        let (MerkleFileChange::Added { path, result_blob }
        | MerkleFileChange::Modified {
            path, result_blob, ..
        }) = change
        else {
            continue;
        };
        if is_documentation_path(path) {
            continue;
        }
        let blob_id = read_d6_blob_id(cas, &evidence.result_tree, path)
            .map_err(|error| format!("task {task} source {path}: {error}"))?;
        if blob_id.to_string() != result_blob.to_string() {
            return Err(format!(
                "task {task} source {path}: tree entry {blob_id} disagrees with merkle {result_blob}"
            ));
        }
        let mut sink = CappedSourceWriter(Vec::new());
        cas.cas()
            .stream_blob_with(&blob_id, &mut sink, OnDamage::Keep)
            .map_err(|error| format!("task {task} read blob {blob_id} ({path}): {error}"))?;
        let content = String::from_utf8(sink.0).map_err(|_| {
            format!("task {task} source {path} ({blob_id}) is not valid UTF-8 text")
        })?;
        let actual = Sha256::of(content.as_bytes());
        if actual != *result_blob {
            return Err(format!(
                "task {task} source {path} digests as {actual}, not {result_blob}"
            ));
        }
        sources.push(ProductionSource {
            path: path.clone(),
            content,
        });
    }
    Ok(sources)
}

fn load_protected_lists(
    context_cas: &ContextCas,
    evidences: &[TaskChainEvidence],
) -> Result<BTreeMap<Sha256, String>, String> {
    let mut out = BTreeMap::new();
    for evidence in evidences {
        let task = evidence.held.contract.task;
        for invariant in &evidence.held.contract.invariants {
            let Invariant::ProtectedPathsUntouched { list } = invariant else {
                continue;
            };
            if out.contains_key(list) {
                continue;
            }
            let bytes = context_cas
                .get(list)?
                .ok_or_else(|| format!("task {task} protected list {list} is missing from CAS"))?;
            let actual = Sha256::of(&bytes);
            if actual != *list {
                return Err(format!(
                    "protected list {list} hashes to {actual} in context CAS"
                ));
            }
            let _ = ProtectedList::parse(&bytes)
                .map_err(|error| format!("protected list {list} invalid: {error}"))?;
            let text = String::from_utf8(bytes)
                .map_err(|_| format!("protected list {list} is not valid UTF-8"))?;
            out.insert(*list, text);
        }
    }
    Ok(out)
}

/// Execute `spawn context export-chain --tasks ...`.
pub(crate) fn command(rest: &[String]) -> Result<i32, String> {
    let flags = crate::Flags::parse(rest)?;
    for name in flags.names() {
        if !matches!(name, "tasks" | "cas-dir") {
            return Err(format!("unknown flag --{name}\n{EXPORT_CHAIN_USAGE}"));
        }
    }
    let raw_tasks = flags
        .get("tasks")
        .ok_or_else(|| format!("--tasks is required\n{EXPORT_CHAIN_USAGE}"))?;
    let task_ids = parse_tasks(&raw_tasks)?;
    let cas_dir = ContextCas::locate(flags.get("cas-dir").as_deref())?;
    let cas_merkle = open_existing_d6_cas(&cas_dir)?;
    let context_cas = ContextCas::open(&cas_dir)?;
    let store = crate::open_store()?;
    let maybe_evidences = store
        .task_chain_evidences(&task_ids)
        .map_err(|error| format!("chain evidence query: {error}"))?;
    let mut evidences = Vec::with_capacity(task_ids.len());
    let mut merkle_by_task = Vec::with_capacity(task_ids.len());
    let mut sources_by_task = Vec::with_capacity(task_ids.len());
    for (id, opt_ev) in task_ids.into_iter().zip(maybe_evidences) {
        let evidence =
            opt_ev.ok_or_else(|| format!("task {id} has no contract or sealed handoff"))?;
        let merkle_changes =
            compute_d6_merkle_changes(&cas_merkle, &evidence.base_tree, &evidence.result_tree)?;
        let sources = read_d6_sources_strict(&cas_merkle, &evidence, &merkle_changes)?;
        evidences.push(evidence);
        merkle_by_task.push(merkle_changes);
        sources_by_task.push(sources);
    }
    let protected_lists = load_protected_lists(&context_cas, &evidences)?;
    let bundle = build_bundle(
        &evidences,
        &merkle_by_task,
        &sources_by_task,
        protected_lists,
    )?;
    let json = serde_json::to_string_pretty(&bundle).map_err(|error| error.to_string())?;
    if json.len() + 1 > MAX_CHAIN_BUNDLE_BYTES {
        return Err(format!(
            "exported chain bundle is {} bytes, exceeding the {MAX_CHAIN_BUNDLE_BYTES}-byte limit",
            json.len() + 1
        ));
    }
    println!("{json}");
    Ok(0)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use spawn_core::coord::{
        Acceptance, AttestationKind, AttestationStatement, Canonical, ChainViolation, ContextRef,
        FileLockLease, HandoffPacket, LeaseMode, LeasePath, Outcome, TaskContract, TrustPolicy,
        attestation_statement_bytes, merkle_changes_digest, verify_chain,
    };
    use spawn_core::id::CommitId;
    use spawn_node_proto::SigningKey;
    use spawn_postgres::HeldContract;

    use super::*;
    use crate::coord_store::keys::verify_ed25519_raw;

    fn test_signing_key(seed_byte: u8) -> SigningKey {
        SigningKey::from_seed(&[seed_byte; 32]).expect("signing key")
    }

    fn sign_link_statement(
        key: &SigningKey,
        ev: &TaskChainEvidence,
        merkle: &[MerkleFileChange],
        signer: &str,
        kind: AttestationKind,
    ) -> String {
        let stmt = AttestationStatement {
            contract: ev.held.digest,
            handoff: ev.handoff_digest,
            result: BaseRef {
                commit: ev.result_commit.clone(),
                snapshot: ev.result_snapshot,
            },
            result_merge: merge_binding_for(ev).expect("merge binding"),
            acceptance: ev.held.contract.acceptance.clone(),
            merkle_changes_digest: merkle_changes_digest(merkle),
            signer: Text::new(signer).expect("signer"),
            kind,
        };
        let msg = attestation_statement_bytes(&stmt).expect("statement bytes");
        key.sign_b64u(&msg)
    }

    fn sample_evidence(
        task: i64,
        base_hex: &str,
        result_hex: &str,
        base_snap: Sha256,
        result_snap: Sha256,
        producer: &str,
        acceptance: NonEmpty<Vec<Acceptance>>,
    ) -> TaskChainEvidence {
        let target = RepoPath::new("crates/demo/lib.rs").expect("path");
        let contract = TaskContract {
            task,
            revision: 1,
            mission: 1,
            source: Text::new("spawn").expect("source"),
            base: BaseRef {
                commit: CommitId::new(base_hex).expect("base commit"),
                snapshot: base_snap,
            },
            goal: Text::new(format!("task {task}")).expect("goal"),
            non_goals: Vec::new(),
            leases: BTreeSet::from([FileLockLease {
                path: LeasePath::File(target.clone()),
                mode: LeaseMode::Exclusive,
            }]),
            invariants: BTreeSet::from([Invariant::LeasesRespected {}]),
            acceptance,
            context: ContextRef {
                bundle: Sha256::of(b"bundle"),
                through_event: task,
            },
        };
        let contract_digest = contract.digest().expect("contract digest");
        let handoff = HandoffPacket {
            task,
            contract: contract_digest,
            commit: CommitId::new(result_hex).expect("result commit"),
            outcome: Outcome::Done {},
            summary: Text::new("done").expect("summary"),
            facts: Vec::new(),
            artifacts: Vec::new(),
            touched: BTreeSet::from([target]),
            open: Vec::new(),
        };
        let handoff_digest = handoff.digest().expect("handoff digest");
        TaskChainEvidence {
            held: HeldContract {
                revision: 1,
                digest: contract_digest,
                contract,
                prior_bundle: None,
            },
            base_tree: Sha256::of(b"base-tree").to_string(),
            producer: producer.to_string(),
            handoff_digest,
            handoff,
            handoff_snapshot: result_snap,
            result_commit: CommitId::new(result_hex).expect("result commit"),
            result_snapshot: result_snap,
            result_tree: Sha256::of(b"tree").to_string(),
            result_parents: vec![base_snap],
            acceptance: TaskAcceptanceEvidence::Unverified,
        }
    }

    #[test]
    fn build_bundle_two_signed_gate_links_verify_cleanly() {
        let gate_key = test_signing_key(7);
        let mut trust = TrustPolicy::default();
        trust.insert_gate_key("gate-runner-1", gate_key.public_key().0);

        let gate_acc = NonEmpty::new(vec![Acceptance::Check {
            name: Text::new("tests").expect("check"),
        }])
        .expect("acceptance");
        let src_bytes = b"pub fn ok() {}\n";
        let merkle = vec![MerkleFileChange::Added {
            path: RepoPath::new("crates/demo/lib.rs").expect("path"),
            result_blob: Sha256::of(src_bytes),
        }];
        let src = vec![ProductionSource {
            path: RepoPath::new("crates/demo/lib.rs").expect("path"),
            content: String::from_utf8_lossy(src_bytes).into_owned(),
        }];

        let mut e1 = sample_evidence(
            1,
            &"1".repeat(40),
            &"2".repeat(40),
            Sha256::of(b"s0"),
            Sha256::of(b"s1"),
            "worker-1",
            gate_acc.clone(),
        );
        let vd = Sha256::of(b"gate-bin");
        let ed1 = Sha256::of(b"gate-1");
        let sig1 = sign_link_statement(
            &gate_key,
            &e1,
            &merkle,
            "gate-runner-1",
            AttestationKind::Gate {
                verifier_digest: vd,
                evidence_digest: ed1,
            },
        );
        e1.acceptance = TaskAcceptanceEvidence::Gate {
            verifier: "gate-runner-1".to_string(),
            verifier_digest: vd,
            evidence_digest: ed1,
            signature: sig1,
        };

        let mut e2 = sample_evidence(
            2,
            &"2".repeat(40),
            &"3".repeat(40),
            Sha256::of(b"s1"),
            Sha256::of(b"s2"),
            "worker-2",
            gate_acc,
        );
        let ed2 = Sha256::of(b"gate-2");
        let sig2 = sign_link_statement(
            &gate_key,
            &e2,
            &merkle,
            "gate-runner-1",
            AttestationKind::Gate {
                verifier_digest: vd,
                evidence_digest: ed2,
            },
        );
        e2.acceptance = TaskAcceptanceEvidence::Gate {
            verifier: "gate-runner-1".to_string(),
            verifier_digest: vd,
            evidence_digest: ed2,
            signature: sig2,
        };

        let bundle = build_bundle(
            &[e1, e2],
            &[merkle.clone(), merkle],
            &[src.clone(), src],
            BTreeMap::new(),
        )
        .expect("build bundle");
        let receipt =
            verify_chain(&bundle, &trust, verify_ed25519_raw).expect("valid 2-link chain");
        assert_eq!(receipt.link_count, 2);
    }

    #[test]
    fn build_bundle_unaccepted_task_is_unverified_and_refused_by_verify_chain() {
        let e1 = sample_evidence(
            1,
            &"1".repeat(40),
            &"2".repeat(40),
            Sha256::of(b"s0"),
            Sha256::of(b"s1"),
            "worker-1",
            NonEmpty::new(vec![Acceptance::Review {}]).expect("acceptance"),
        );
        let merkle = vec![MerkleFileChange::Deleted {
            path: RepoPath::new("crates/demo/lib.rs").expect("path"),
            base_blob: Sha256::of(b"old"),
        }];
        let bundle = build_bundle(&[e1], &[merkle], &[Vec::new()], BTreeMap::new())
            .expect("build unverified bundle");
        let violations = verify_chain(&bundle, &TrustPolicy::default(), verify_ed25519_raw)
            .expect_err("verify_chain must refuse Unverified");
        assert!(
            violations.iter().any(|v| matches!(
                v,
                ChainViolation::MissingIndependentVerification { index: 0 }
            )),
            "{violations:?}"
        );
    }

    #[test]
    fn build_bundle_signed_review_attestation_verifies_when_trusted() {
        let review_key = test_signing_key(9);
        let mut trust = TrustPolicy::default();
        trust.insert_review_key("independent-reviewer", review_key.public_key().0);

        let src_bytes = b"pub fn reviewed() {}\n";
        let merkle = vec![MerkleFileChange::Added {
            path: RepoPath::new("crates/demo/lib.rs").expect("path"),
            result_blob: Sha256::of(src_bytes),
        }];
        let src = vec![ProductionSource {
            path: RepoPath::new("crates/demo/lib.rs").expect("path"),
            content: String::from_utf8_lossy(src_bytes).into_owned(),
        }];
        let mut e1 = sample_evidence(
            1,
            &"1".repeat(40),
            &"2".repeat(40),
            Sha256::of(b"s0"),
            Sha256::of(b"s1"),
            "worker-1",
            NonEmpty::new(vec![Acceptance::Review {}]).expect("acceptance"),
        );
        let ed = Sha256::of(b"review-1");
        let sig = sign_link_statement(
            &review_key,
            &e1,
            &merkle,
            "independent-reviewer",
            AttestationKind::Review {
                evidence_digest: ed,
            },
        );
        e1.acceptance = TaskAcceptanceEvidence::Review {
            reviewer: "independent-reviewer".to_string(),
            evidence_digest: ed,
            signature: sig,
        };
        let bundle =
            build_bundle(&[e1], &[merkle], &[src], BTreeMap::new()).expect("build review bundle");
        let receipt =
            verify_chain(&bundle, &trust, verify_ed25519_raw).expect("independent review verifies");
        assert_eq!(receipt.link_count, 1);
    }
}

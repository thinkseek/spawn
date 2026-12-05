//! `spawn context export-chain --tasks <id1[,id2,...]> [--verifier-digest <sha256:...>] [--cas-dir <dir>]`:
//! assemble a verifiable [`ChainBundle`] JSON directly from persisted
//! PostgreSQL coordination records (`coord_contracts`, `spawn_events`,
//! `spawn_snapshots`) and D6 CAS trees for consumption by `spawn context verify-chain -`.

use std::collections::HashSet;
use std::io::Write;

use spawn_cas::{Digest, OnDamage, TreeEntryKind};
use spawn_core::coord::{
    BaseRef, ChainAttestation, ChainBundle, ChainLink, ProductionSource, RepoPath, Sha256, Text,
    compute_proof_digest,
};
use spawn_host::CasMerkleStore;
use spawn_postgres::{TaskAcceptanceEvidence, TaskChainEvidence};

use crate::coord_store::cas::ContextCas;

/// Maximum blob size read from D6 into `touched_production_sources` per file (4 MiB).
const MAX_SOURCE_BLOB_BYTES: usize = 4 * 1024 * 1024;

/// Usage text for `spawn context export-chain`.
pub(crate) const EXPORT_CHAIN_USAGE: &str = "usage: spawn context export-chain --tasks <id1[,id2,...]> [--verifier-digest <sha256:...>] [--cas-dir <dir>]
      (assembles a self-contained ChainBundle JSON from persisted PG contracts, sealed
       handoffs, acceptance records, and D6 CAS sources for `spawn context verify-chain -`)";

/// Assemble a [`ChainBundle`] from persisted [`TaskChainEvidence`] slices
/// and their D6 production source snapshots. Fails closed if a gate-accepted
/// task lacks `--verifier-digest`.
pub(crate) fn build_bundle(
    evidences: &[TaskChainEvidence],
    sources_by_task: &[Vec<ProductionSource>],
    verifier_digest: Option<Sha256>,
) -> Result<ChainBundle, String> {
    if evidences.is_empty() {
        return Err("at least one task is required to export a chain bundle".to_string());
    }
    if evidences.len() != sources_by_task.len() {
        return Err(format!(
            "evidence count ({}) does not match source slice count ({})",
            evidences.len(),
            sources_by_task.len()
        ));
    }
    let anchor = evidences[0].held.contract.base.clone();
    let mut links = Vec::with_capacity(evidences.len());
    for (evidence, sources) in evidences.iter().zip(sources_by_task) {
        let task = evidence.held.contract.task;
        let producer = Text::new(&evidence.producer)
            .map_err(|error| format!("task {task} producer {:?}: {error}", evidence.producer))?;
        let attestation = attestation_for(evidence, verifier_digest)?;
        let result = BaseRef {
            commit: evidence.handoff.commit.clone(),
            snapshot: evidence.result_snapshot,
        };
        let proof = compute_proof_digest(
            &evidence.held.digest,
            &evidence.handoff_digest,
            &result,
            &producer,
            &attestation,
            sources,
        )
        .map_err(|error| format!("task {task} proof digest: {error}"))?;
        links.push(ChainLink {
            contract: evidence.held.contract.clone(),
            handoff: evidence.handoff.clone(),
            result,
            producer,
            attestation,
            proof,
            touched_production_sources: sources.clone(),
        });
    }
    let links =
        spawn_core::coord::NonEmpty::new(links).map_err(|error| format!("chain links: {error}"))?;
    Ok(ChainBundle {
        anchor,
        links,
        parent_contracts: Vec::new(),
        splits: Vec::new(),
        protected_paths: Vec::new(),
    })
}

fn attestation_for(
    evidence: &TaskChainEvidence,
    verifier_digest: Option<Sha256>,
) -> Result<ChainAttestation, String> {
    let task = evidence.held.contract.task;
    match &evidence.acceptance {
        TaskAcceptanceEvidence::Unverified => Ok(ChainAttestation::Unverified),
        TaskAcceptanceEvidence::Gate { evidence_digest } => {
            let Some(verifier_digest) = verifier_digest else {
                return Err(format!(
                    "task {task} was gate-accepted; pass --verifier-digest sha256:<hex>"
                ));
            };
            Ok(ChainAttestation::Gate {
                verifier_digest,
                evidence_digest: *evidence_digest,
            })
        }
        TaskAcceptanceEvidence::Review {
            reviewer,
            evidence_digest,
        } => {
            let reviewer = Text::new(reviewer)
                .map_err(|error| format!("task {task} reviewer {reviewer:?}: {error}"))?;
            Ok(ChainAttestation::Review {
                reviewer,
                evidence_digest: *evidence_digest,
            })
        }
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

fn read_d6_blob_id(cas: &CasMerkleStore, tree_raw: &str, path: &RepoPath) -> Option<Digest> {
    let mut tree = Digest::parse(tree_raw).ok()?;
    let components: Vec<&str> = path.as_str().split('/').collect();
    for (idx, name) in components.iter().enumerate() {
        let listing = cas.read_tree_cached_with(&tree, OnDamage::Keep).ok()?;
        let found = listing
            .entries
            .binary_search_by(|entry| entry.name.as_slice().cmp(name.as_bytes()))
            .ok()?;
        let entry = &listing.entries[found];
        let is_last = idx + 1 == components.len();
        match (entry.kind, is_last) {
            (TreeEntryKind::File | TreeEntryKind::Executable, true) => {
                if usize::try_from(entry.size).is_ok_and(|sz| sz <= MAX_SOURCE_BLOB_BYTES) {
                    return Some(Digest::from_raw_sha256(entry.id));
                }
                return None;
            }
            (TreeEntryKind::Dir, false) => tree = Digest::from_raw_sha256(entry.id),
            _ => return None,
        }
    }
    None
}

fn read_d6_sources(cas: &CasMerkleStore, evidence: &TaskChainEvidence) -> Vec<ProductionSource> {
    let mut sources = Vec::new();
    for path in &evidence.handoff.touched {
        let Some(blob_id) = read_d6_blob_id(cas, &evidence.result_tree, path) else {
            continue;
        };
        let mut sink = CappedSourceWriter(Vec::new());
        if cas
            .cas()
            .stream_blob_with(&blob_id, &mut sink, OnDamage::Keep)
            .is_ok()
            && let Ok(content) = String::from_utf8(sink.0)
        {
            sources.push(ProductionSource {
                path: path.clone(),
                content,
            });
        }
    }
    sources
}

/// Execute `spawn context export-chain --tasks ...`.
pub(crate) fn command(rest: &[String]) -> Result<i32, String> {
    let flags = crate::Flags::parse(rest)?;
    for name in flags.names() {
        if !matches!(name, "tasks" | "verifier-digest" | "cas-dir") {
            return Err(format!("unknown flag --{name}\n{EXPORT_CHAIN_USAGE}"));
        }
    }
    let raw_tasks = flags
        .get("tasks")
        .ok_or_else(|| format!("--tasks is required\n{EXPORT_CHAIN_USAGE}"))?;
    let task_ids = parse_tasks(&raw_tasks)?;
    let verifier_digest = flags
        .get("verifier-digest")
        .map(|raw| raw.parse::<Sha256>().map_err(|error| error.to_string()))
        .transpose()?;
    let cas_store = match flags.get("cas-dir") {
        Some(dir) => {
            let path = ContextCas::locate(Some(&dir))?;
            Some(
                CasMerkleStore::open(&path)
                    .map_err(|error| format!("open D6 store at {}: {error}", path.display()))?,
            )
        }
        None => ContextCas::locate(None)
            .ok()
            .and_then(|dir| CasMerkleStore::open(&dir).ok()),
    };
    let store = crate::open_store()?;
    let mut evidences = Vec::with_capacity(task_ids.len());
    let mut sources_by_task = Vec::with_capacity(task_ids.len());
    for id in task_ids {
        let evidence = store
            .task_chain_evidence(id)
            .map_err(|error| format!("task {id} chain evidence: {error}"))?
            .ok_or_else(|| format!("task {id} has no contract or sealed handoff"))?;
        let sources = cas_store
            .as_ref()
            .map_or_else(Vec::new, |cas| read_d6_sources(cas, &evidence));
        evidences.push(evidence);
        sources_by_task.push(sources);
    }
    let bundle = build_bundle(&evidences, &sources_by_task, verifier_digest)?;
    println!(
        "{}",
        serde_json::to_string_pretty(&bundle).map_err(|error| error.to_string())?
    );
    Ok(0)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use spawn_core::coord::{
        Acceptance, Canonical, ChainViolation, ContextRef, FileLockLease, HandoffPacket, Invariant,
        LeaseMode, LeasePath, NonEmpty, Outcome, TaskContract, verify_chain,
    };
    use spawn_core::id::CommitId;
    use spawn_postgres::HeldContract;

    use super::*;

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
            invariants: BTreeSet::from([Invariant::LeasesRespected]),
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
            outcome: Outcome::Done,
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
            producer: producer.to_string(),
            handoff_digest,
            handoff,
            result_snapshot: result_snap,
            result_tree: Sha256::of(b"tree").to_string(),
            acceptance: TaskAcceptanceEvidence::Unverified,
        }
    }

    #[test]
    fn build_bundle_two_gate_links_verify_cleanly() {
        let s0 = "0000000000000000000000000000000000000001";
        let s1 = "0000000000000000000000000000000000000002";
        let s2 = "0000000000000000000000000000000000000003";
        let gate_acc = NonEmpty::new(vec![Acceptance::Check {
            name: Text::new("tests").expect("check"),
        }])
        .expect("acceptance");
        let mut e1 = sample_evidence(
            1,
            s0,
            s1,
            Sha256::of(b"s0"),
            Sha256::of(b"s1"),
            "worker-1",
            gate_acc.clone(),
        );
        e1.acceptance = TaskAcceptanceEvidence::Gate {
            evidence_digest: Sha256::of(b"gate-1"),
        };
        let mut e2 = sample_evidence(
            2,
            s1,
            s2,
            Sha256::of(b"s1"),
            Sha256::of(b"s2"),
            "worker-2",
            gate_acc,
        );
        e2.acceptance = TaskAcceptanceEvidence::Gate {
            evidence_digest: Sha256::of(b"gate-2"),
        };
        let src = vec![ProductionSource {
            path: RepoPath::new("crates/demo/lib.rs").expect("path"),
            content: "pub fn ok() {}\n".to_string(),
        }];
        let bundle = build_bundle(
            &[e1, e2],
            &[src.clone(), src],
            Some(Sha256::of(b"gate-bin")),
        )
        .expect("build bundle");
        let receipt = verify_chain(&bundle).expect("valid 2-link chain");
        assert_eq!(receipt.link_count, 2);
    }

    #[test]
    fn build_bundle_refuses_gate_accepted_without_verifier_digest() {
        let mut e1 = sample_evidence(
            1,
            "0000000000000000000000000000000000000001",
            "0000000000000000000000000000000000000002",
            Sha256::of(b"s0"),
            Sha256::of(b"s1"),
            "worker-1",
            NonEmpty::new(vec![Acceptance::Check {
                name: Text::new("tests").expect("check"),
            }])
            .expect("acceptance"),
        );
        e1.acceptance = TaskAcceptanceEvidence::Gate {
            evidence_digest: Sha256::of(b"gate-1"),
        };
        let err = build_bundle(&[e1], &[Vec::new()], None).expect_err("must require verifier");
        assert!(err.contains("--verifier-digest"), "{err}");
    }

    #[test]
    fn build_bundle_unaccepted_task_is_unverified_and_refused_by_verify_chain() {
        let e1 = sample_evidence(
            1,
            "0000000000000000000000000000000000000001",
            "0000000000000000000000000000000000000002",
            Sha256::of(b"s0"),
            Sha256::of(b"s1"),
            "worker-1",
            NonEmpty::new(vec![Acceptance::Review]).expect("acceptance"),
        );
        let bundle = build_bundle(&[e1], &[Vec::new()], None).expect("build unverified bundle");
        let violations = verify_chain(&bundle).expect_err("verify_chain must refuse Unverified");
        assert!(
            violations.iter().any(|v| matches!(
                v,
                ChainViolation::MissingIndependentVerification { index: 0 }
            )),
            "{violations:?}"
        );
    }

    #[test]
    fn build_bundle_review_attestation_verifies_when_reviewer_is_independent() {
        let mut e1 = sample_evidence(
            1,
            "0000000000000000000000000000000000000001",
            "0000000000000000000000000000000000000002",
            Sha256::of(b"s0"),
            Sha256::of(b"s1"),
            "worker-1",
            NonEmpty::new(vec![Acceptance::Review]).expect("acceptance"),
        );
        e1.acceptance = TaskAcceptanceEvidence::Review {
            reviewer: "independent-reviewer".to_string(),
            evidence_digest: Sha256::of(b"review-1"),
        };
        let bundle = build_bundle(&[e1], &[Vec::new()], None).expect("build review bundle");
        let receipt = verify_chain(&bundle).expect("independent review verifies");
        assert_eq!(receipt.link_count, 1);
    }
}

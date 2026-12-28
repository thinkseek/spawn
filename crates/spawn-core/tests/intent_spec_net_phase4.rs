//! Phase-4 executable `.intent` spec-net oracle tests for production invariants:
//! ops-secret-and-backup-hygiene, cas-merkle-and-gc-safety, and
//! serve-auth-and-attach-bounds.
//!
//! Verifies all 13 workspace `.intent` specifications through the real
//! `spawn-core` DSL compiler/verifier, asserts every witness anchors a real
//! test or gate check, rejects adversarial mutations of the three new specs,
//! and exercises their invariants against real `spawn-core` and `spawn-cas`
//! APIs.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write as _;
use std::os::unix::fs::{PermissionsExt as _, symlink};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, SystemTime};

use spawn_cas::{
    CHUNKER_FASTCDC_V1, CasError, ChunkIndex, ChunkRef, Digest, MAX_VERIFIED_CHUNKED_FILE_BYTES,
    MAX_VERIFIED_CHUNKED_FILE_CHUNKS, Manifest, ManifestEntry, NS_ARTIFACTS, NS_CONTEXT, Quotas,
    Snapshot, Store, Tree, TreeEntry, sha256_of,
};
use spawn_core::coord::{
    IntentChain, IntentSpec, IntentViolation, Text, TightnessCheck, TightnessCheckKind, Witness,
    WitnessOracle, parse_intent_document, parse_intent_dsl, verify_intent_chain,
};
use spawn_core::node_proto::cas_batch::{
    CAS_BATCH_MAGIC, CAS_BATCH_MAX_OBJECTS, CasBatchGetRequest, CasBatchPutEntry, decode_batch_put,
    encode_batch_put,
};
use spawn_core::node_proto::cas_sync::{
    CAS_HAVE_MAX_DIGESTS, CAS_JOB_MAX_STAGED_BYTES, CAS_MAX_OBJECT_BYTES, CasHaveRequest,
    CasObjectKind, CheckpointRequest, MAX_OPTIONAL_TEXT, MAX_SUMMARY_TEXT,
};
use spawn_core::node_proto::{Error as NodeError, Limit};
use spawn_core::redact::{REDACTED, redact, redact_strings};
use spawn_core::server_error::{
    SPOOL_MAX_BYTES, Service, Spool, backup_path, build_record, lock_path,
};

struct SpecSource {
    label: &'static str,
    node: &'static str,
    source: &'static str,
}

const ALL_SPECS: [(&str, &str); 13] = [
    (
        "spec/intent/delivery-conservation.intent",
        include_str!("../../../spec/intent/delivery-conservation.intent"),
    ),
    (
        "spec/intent/task-lifecycle.intent",
        include_str!("../../../spec/intent/task-lifecycle.intent"),
    ),
    (
        "spec/intent/quota-routing.intent",
        include_str!("../../../spec/intent/quota-routing.intent"),
    ),
    (
        "spec/intent/d6-cas-integrity.intent",
        include_str!("../../../spec/intent/d6-cas-integrity.intent"),
    ),
    (
        "spec/intent/integrate-land.intent",
        include_str!("../../../spec/intent/integrate-land.intent"),
    ),
    (
        "spec/intent/node-gateway-lease.intent",
        include_str!("../../../spec/intent/node-gateway-lease.intent"),
    ),
    (
        "spec/intent/backup-restore-drill.intent",
        include_str!("../../../spec/intent/backup-restore-drill.intent"),
    ),
    (
        "spec/intent/gateway-rate-limit-and-cas-quota.intent",
        include_str!("../../../spec/intent/gateway-rate-limit-and-cas-quota.intent"),
    ),
    (
        "spec/intent/serve-auth-and-attach-isolation.intent",
        include_str!("../../../spec/intent/serve-auth-and-attach-isolation.intent"),
    ),
    (
        "spec/intent/objective-frontier-and-budget.intent",
        include_str!("../../../spec/intent/objective-frontier-and-budget.intent"),
    ),
    (
        "spec/intent/ops-secret-and-backup-hygiene.intent",
        include_str!("../../../spec/intent/ops-secret-and-backup-hygiene.intent"),
    ),
    (
        "spec/intent/cas-merkle-and-gc-safety.intent",
        include_str!("../../../spec/intent/cas-merkle-and-gc-safety.intent"),
    ),
    (
        "spec/intent/serve-auth-and-attach-bounds.intent",
        include_str!("../../../spec/intent/serve-auth-and-attach-bounds.intent"),
    ),
];

const NEW_SPECS: [SpecSource; 3] = [
    SpecSource {
        label: "spec/intent/ops-secret-and-backup-hygiene.intent",
        node: "ops-secret-and-backup-hygiene",
        source: include_str!("../../../spec/intent/ops-secret-and-backup-hygiene.intent"),
    },
    SpecSource {
        label: "spec/intent/cas-merkle-and-gc-safety.intent",
        node: "cas-merkle-and-gc-safety",
        source: include_str!("../../../spec/intent/cas-merkle-and-gc-safety.intent"),
    },
    SpecSource {
        label: "spec/intent/serve-auth-and-attach-bounds.intent",
        node: "serve-auth-and-attach-bounds",
        source: include_str!("../../../spec/intent/serve-auth-and-attach-bounds.intent"),
    },
];

struct RuleMap {
    rule: &'static str,
    positive: &'static [&'static str],
    counterexample: &'static [&'static str],
}

const OPS_RULES: &[RuleMap] = &[
    RuleMap {
        rule: "Secret and credential files are regular 0400/0600 files opened with O_NOFOLLOW and bounded size, and temp probe or spool files are unique 0600 files in private 0700 directories never following symlinks",
        positive: &[
            "p_secret_file_policy",
            "p_secure_token_and_tmp",
            "p_private_temp_exclusive",
        ],
        counterexample: &[],
    },
    RuleMap {
        rule: "Backup manifests, scratch dirs, atomic restores, and dump cleanup enforce deterministic integrity, private modes, and containment, while psql passes database credentials through PG environment variables",
        positive: &[
            "p_backup_scratch_private",
            "p_backup_manifest_roundtrip",
            "p_store_restore_private",
            "p_dump_retention_containment",
            "p_psql_env_not_argv",
        ],
        counterexample: &[],
    },
    RuleMap {
        rule: "Structured logs, config projections, error spools, and API replies redact credentials so no plaintext secret or credential-shaped value leaks",
        positive: &[
            "p_redaction_matrix",
            "p_config_redaction",
            "p_master_reply_redaction",
        ],
        counterexample: &[],
    },
    RuleMap {
        rule: "Allow symlinked, shared-mode, oversized, or overwrite-prone secret files, predictable temp paths, malformed manifests, argv passwords, unsafe cleanup, or plaintext credential leaks",
        positive: &[],
        counterexample: &[
            "c_symlink_or_mode_secret",
            "c_config_init_overwrite",
            "c_predictable_symlink_tmp",
            "c_spool_and_manifest",
            "c_password_in_argv",
            "c_dump_escape_delete",
            "c_plaintext_secret_leak",
        ],
    },
];

const CAS_RULES: &[RuleMap] = &[
    RuleMap {
        rule: "Canonical Merkle trees, snapshots, and manifests sort inputs deterministically so content IDs are stable, and projected Git OID collisions return the canonical ledger snapshot",
        positive: &["p_canonical_snapshot", "p_tree_order_determinism"],
        counterexample: &[],
    },
    RuleMap {
        rule: "Snapshot and checkpoint lineage reject duplicate or over-cap parent digests and blob or tree parents while validated parents dedupe before ancestor reads",
        positive: &[
            "p_snapshot_parent_bounds",
            "p_checkpoint_lineage",
            "p_checkpoint_blob_parent",
        ],
        counterexample: &[],
    },
    RuleMap {
        rule: "Cross-namespace LRU GC deletes an object only when no other namespace references it, preserves pinned persistent chunks, and every writer holds the shared GC lock",
        positive: &[
            "p_gc_cross_namespace",
            "p_gc_shared_lock",
            "p_pinned_persistent_gc",
        ],
        counterexample: &[],
    },
    RuleMap {
        rule: "Chunked verification, cas/have probes, TreeWalker expansion, and batch-put pre-validation enforce 256 MiB and chunk-count caps and dedupe work before writing or charging entries",
        positive: &["p_batch_prevalidate", "p_chunk_caps", "p_tree_walker_memo"],
        counterexample: &[],
    },
    RuleMap {
        rule: "Accept duplicate, over-cap, blob, or tree snapshot parents or return a non-canonical snapshot on Git OID collision",
        positive: &[],
        counterexample: &[
            "c_duplicate_parents",
            "c_malformed_lineage",
            "c_blob_parent_snapshot",
        ],
    },
    RuleMap {
        rule: "Delete shared objects still referenced by another namespace, skip the GC lock, or write or charge batch entries past the 256 MiB or chunk-count cap before validation",
        positive: &[],
        counterexample: &[
            "c_gc_cross_namespace_eviction",
            "c_gc_unlocked_writer",
            "c_batch_prevalidate_mutation",
            "c_cap_bypass",
        ],
    },
];

const SERVE_RULES: &[RuleMap] = &[
    RuleMap {
        rule: "Gateway pre-auth rate limits debit only the source address while post-auth node buckets apply only after signature verification so spoofed node ids cannot drain a victim bucket",
        positive: &["p_pre_auth_source_limit", "p_limiter_buckets"],
        counterexample: &[],
    },
    RuleMap {
        rule: "Serve transport enforces framing bounds and deadlines on request lines, headers, chunked bodies, and content length before forwarding malformed, ambiguous, or unsupported-version requests",
        positive: &[
            "p_scb1_pre_auth",
            "p_transport_framing",
            "p_transport_oversize",
        ],
        counterexample: &[],
    },
    RuleMap {
        rule: "Attach tickets and WebSocket slots cap concurrent sessions and per-peer slots under drain, and local and remote upstream attach queues stay bounded with linear decoder work",
        positive: &[
            "p_attach_slots",
            "p_local_queue_bound",
            "p_remote_queue_bound",
        ],
        counterexample: &[],
    },
    RuleMap {
        rule: "Read-only viewer roles, sd1 device tokens, and unknown session roles fail closed to read-only or observe-only and cannot mutate or open interactive PTY input without explicit operator access",
        positive: &[
            "p_viewer_readonly",
            "p_device_viewer_role",
            "p_ticket_viewer_forbidden",
            "p_observe_mode_input",
            "p_web_viewer_default",
        ],
        counterexample: &[],
    },
    RuleMap {
        rule: "Debit a victim node bucket before signature verification or forward malformed, unsupported-version, duplicated, chunk-smuggled, or oversized requests",
        positive: &[],
        counterexample: &["c_spoof_bucket_drain", "c_transport_oversize"],
    },
    RuleMap {
        rule: "Admit attach sessions beyond slot caps, accept replayed tickets, let upstream queues grow unbounded, or relay viewer or observe-mode input into an interactive PTY",
        positive: &[],
        counterexample: &[
            "c_attach_slot_exhaustion",
            "c_queue_overflow",
            "c_observe_input_relay",
        ],
    },
    RuleMap {
        rule: "Treat viewer, expired, sd1 viewer, or unknown credentials as mutable operators on HTTP or attach routes",
        positive: &[],
        counterexample: &["c_viewer_interactive_attach", "c_web_unknown_role"],
    },
];

fn rule_maps(label: &str) -> &'static [RuleMap] {
    match label {
        "spec/intent/ops-secret-and-backup-hygiene.intent" => OPS_RULES,
        "spec/intent/cas-merkle-and-gc-safety.intent" => CAS_RULES,
        "spec/intent/serve-auth-and-attach-bounds.intent" => SERVE_RULES,
        other => panic!("unexpected spec {other}"),
    }
}

fn parse_chain(source: &str) -> IntentChain {
    parse_intent_dsl(source).expect("spec must parse as .intent DSL")
}

fn single_spec(chain: &IntentChain) -> IntentSpec {
    assert_eq!(chain.nodes.len(), 1);
    chain.nodes[0].clone()
}

fn chain_of(spec: IntentSpec) -> IntentChain {
    IntentChain {
        nodes: spawn_core::coord::NonEmpty::new(vec![spec]).expect("non-empty nodes"),
        edges: Vec::new(),
    }
}

fn expect_violation(chain: &IntentChain, label: &str) -> Vec<IntentViolation> {
    verify_intent_chain(chain, true)
        .err()
        .unwrap_or_else(|| panic!("{label}: mutated spec must be rejected"))
}

fn collect_rust_sources(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            let name = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_default();
            if !matches!(name, ".git" | "target" | "node_modules") {
                collect_rust_sources(&path, out);
            }
        } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
            out.push(path);
        }
    }
}

fn real_test_names(root: &Path) -> BTreeSet<String> {
    let mut sources = Vec::new();
    collect_rust_sources(&root.join("crates"), &mut sources);
    let mut names = BTreeSet::new();
    for path in sources {
        let rel = path.strip_prefix(root).unwrap_or(&path);
        let rel_s = rel.to_string_lossy();
        let parts: Vec<&str> = rel_s.split('/').collect();
        if parts.len() == 4
            && parts[0] == "crates"
            && parts[2] == "tests"
            && let Some(stem) = path.file_stem().and_then(|s| s.to_str())
        {
            names.insert(stem.to_string());
        }
        let Ok(source) = fs::read_to_string(&path) else {
            continue;
        };
        let mut pending_test = false;
        for raw in source.lines() {
            let line = raw.trim();
            if line.is_empty() || line.starts_with("//") {
                continue;
            }
            if line.starts_with("#[") {
                if !line.contains("cfg(")
                    && (line.starts_with("#[test]") || line.contains("::test]"))
                {
                    pending_test = true;
                }
                continue;
            }
            if pending_test && let Some(after) = line.split("fn ").nth(1) {
                let name: String = after
                    .chars()
                    .take_while(|ch| ch.is_ascii_alphanumeric() || *ch == '_')
                    .collect();
                if !name.is_empty() {
                    names.insert(name);
                }
            }
            pending_test = false;
        }
    }
    names
}

fn real_check_names(root: &Path) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    if let Ok(gate) = fs::read_to_string(root.join("gate.toml")) {
        for raw in gate.lines() {
            let line = raw.trim();
            for key in ["id = \"", "name = \""] {
                if let Some(rest) = line.strip_prefix(key)
                    && let Some(value) = rest.split('"').next()
                    && !value.is_empty()
                {
                    names.insert(value.to_string());
                }
            }
        }
    }
    for sub in ["scripts", "scripts/blackbox"] {
        let Ok(entries) = fs::read_dir(root.join(sub)) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_file()
                && let Some(stem) = path.file_stem().and_then(|s| s.to_str())
            {
                names.insert(stem.to_string());
            }
        }
    }
    names
}

fn assert_oracle_anchored(
    label: &str,
    node: &IntentSpec,
    real_tests: &BTreeSet<String>,
    real_checks: &BTreeSet<String>,
) {
    let witnesses: BTreeMap<&str, &Witness> = node
        .witnesses
        .iter()
        .map(|w| (w.id().as_str(), w))
        .collect();
    assert_eq!(witnesses.len(), node.witnesses.len());
    for witness in node.witnesses.iter() {
        match witness.oracle() {
            Some(WitnessOracle::Test { name }) => assert!(
                real_tests.contains(name.as_str()),
                "{label}: test oracle '{}' has no real Rust test or target",
                name.as_str()
            ),
            Some(WitnessOracle::Check { name }) => assert!(
                real_checks.contains(name.as_str()),
                "{label}: check oracle '{}' has no real gate stage or script",
                name.as_str()
            ),
            Some(WitnessOracle::Scenario { .. } | WitnessOracle::Conservation { .. }) | None => {
                panic!(
                    "{label}: witness '{}' must anchor a real test or check",
                    witness.id().as_str()
                );
            }
        }
    }
}

fn assert_rule_map(spec: &SpecSource, node: &IntentSpec) {
    let witnesses: BTreeMap<&str, &Witness> = node
        .witnesses
        .iter()
        .map(|w| (w.id().as_str(), w))
        .collect();
    let rules = rule_maps(spec.label);
    let holds: BTreeSet<&str> = node.must_hold.iter().map(Text::as_str).collect();
    let must_nots: BTreeSet<&str> = node.must_not.iter().map(Text::as_str).collect();
    let hold_rules: BTreeSet<&str> = rules
        .iter()
        .filter(|r| !r.positive.is_empty())
        .map(|r| r.rule)
        .collect();
    let must_not_rules: BTreeSet<&str> = rules
        .iter()
        .filter(|r| !r.counterexample.is_empty())
        .map(|r| r.rule)
        .collect();
    assert_eq!(
        holds, hold_rules,
        "{}: must_hold rule map drift",
        spec.label
    );
    assert_eq!(
        must_nots, must_not_rules,
        "{}: must_not rule map drift",
        spec.label
    );

    let mut mapped = BTreeSet::new();
    for rule in rules {
        for id in rule.positive {
            let witness = witnesses
                .get(id)
                .unwrap_or_else(|| panic!("{}: missing positive witness '{id}'", spec.label));
            assert!(
                witness.is_positive(),
                "{}: witness '{id}' must be positive for rule '{}'",
                spec.label,
                rule.rule
            );
            mapped.insert(*id);
        }
        for id in rule.counterexample {
            let witness = witnesses
                .get(id)
                .unwrap_or_else(|| panic!("{}: missing counterexample witness '{id}'", spec.label));
            assert!(
                !witness.is_positive(),
                "{}: witness '{id}' must be a counterexample for rule '{}'",
                spec.label,
                rule.rule
            );
            mapped.insert(*id);
        }
    }
    assert_eq!(
        mapped,
        witnesses.keys().copied().collect::<BTreeSet<_>>(),
        "{}: every witness must anchor at least one rule",
        spec.label
    );
}

#[test]
fn phase4_all_13_specs_verify_strictly_and_anchor_real_oracles() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let real_tests = real_test_names(&root);
    let real_checks = real_check_names(&root);
    for (label, source) in ALL_SPECS {
        let chain = parse_chain(source);
        let receipt = verify_intent_chain(&chain, true)
            .unwrap_or_else(|violations| panic!("{label}: verify: {violations:?}"));
        assert_eq!(receipt.node_count, chain.nodes.len(), "{label}: node count");
        assert_eq!(receipt.edge_count, chain.edges.len(), "{label}: edge count");

        let json = serde_json::to_vec(&chain).expect("intent chain json");
        assert_eq!(
            parse_intent_document(&json).expect("json decode"),
            chain,
            "{label}: JSON round-trip must preserve the chain"
        );
        for node in chain.nodes.iter() {
            for witness in node.witnesses.iter() {
                match witness.oracle() {
                    Some(WitnessOracle::Test { name }) => assert!(
                        real_tests.contains(name.as_str()),
                        "{label}: test oracle '{}' has no real Rust test or target",
                        name.as_str()
                    ),
                    Some(WitnessOracle::Check { name }) => assert!(
                        real_checks.contains(name.as_str()),
                        "{label}: check oracle '{}' has no real gate stage or script",
                        name.as_str()
                    ),
                    Some(WitnessOracle::Scenario { .. } | WitnessOracle::Conservation { .. })
                    | None => {}
                }
            }
        }
    }
}

#[test]
fn phase4_new_specs_verify_and_anchor_every_rule() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let real_tests = real_test_names(&root);
    let real_checks = real_check_names(&root);
    for spec in &NEW_SPECS {
        let chain = parse_chain(spec.source);
        let receipt = verify_intent_chain(&chain, true)
            .unwrap_or_else(|violations| panic!("{}: verify: {violations:?}", spec.label));
        assert_eq!((receipt.node_count, receipt.edge_count), (1, 0));
        let node = single_spec(&chain);
        assert_eq!(node.id.as_str(), spec.node);
        assert_oracle_anchored(spec.label, &node, &real_tests, &real_checks);
        assert_rule_map(spec, &node);
    }
}

fn assert_witness_mutations(label: &str, spec: &IntentSpec) {
    for idx in 0..spec.witnesses.len() {
        let witness_id = spec.witnesses[idx].id().as_str().to_string();
        let mut unanchored = spec.clone();
        let mut ws = unanchored.witnesses.clone().into_inner();
        match &mut ws[idx] {
            Witness::Positive { oracle, .. } | Witness::Counterexample { oracle, .. } => {
                *oracle = None;
            }
        }
        unanchored.witnesses = spawn_core::coord::NonEmpty::new(ws).expect("witnesses");
        let errs = expect_violation(
            &chain_of(unanchored),
            &format!("{label}: unanchored {witness_id}"),
        );
        assert!(
            errs.iter().any(|v| matches!(
                v,
                IntentViolation::UnanchoredWitness { witness_id: id, .. }
                    if id.as_str() == witness_id
            )),
            "{label}: unanchored '{witness_id}' produced {errs:?}"
        );

        let mut duplicated = spec.clone();
        let mut ws = duplicated.witnesses.clone().into_inner();
        ws.push(ws[idx].clone());
        duplicated.witnesses = spawn_core::coord::NonEmpty::new(ws).expect("witnesses");
        let errs = expect_violation(
            &chain_of(duplicated),
            &format!("{label}: duplicate {witness_id}"),
        );
        assert!(
            errs.iter().any(|v| matches!(
                v,
                IntentViolation::DuplicateWitnessId { witness_id: id, .. }
                    if id.as_str() == witness_id
            )),
            "{label}: duplicate '{witness_id}' produced {errs:?}"
        );
    }
}

fn filter_witnesses(spec: &IntentSpec, keep: impl Fn(&Witness) -> bool) -> IntentChain {
    let ws: Vec<Witness> = spec.witnesses.iter().filter(|w| keep(w)).cloned().collect();
    chain_of(IntentSpec {
        witnesses: spawn_core::coord::NonEmpty::new(ws).expect("filtered witnesses"),
        ..spec.clone()
    })
}

fn assert_boundary_mutations(label: &str, spec: &IntentSpec) {
    let missing_ce = filter_witnesses(spec, Witness::is_positive);
    let errs = expect_violation(&missing_ce, &format!("{label}: no counterexample"));
    assert!(
        errs.iter()
            .any(|v| matches!(v, IntentViolation::MissingCounterexampleWitness { .. })),
        "{label}: missing counterexample produced {errs:?}"
    );

    let missing_pos = filter_witnesses(spec, |w| !w.is_positive());
    let errs = expect_violation(&missing_pos, &format!("{label}: no positive"));
    assert!(
        errs.iter()
            .any(|v| matches!(v, IntentViolation::MissingPositiveWitness { .. })),
        "{label}: missing positive produced {errs:?}"
    );

    let mut overlap = spec.clone();
    let mut mn = overlap.must_not.clone().into_inner();
    let first_hold = overlap.must_hold[0].as_str().to_string();
    mn.push(Text::new(format!("{first_hold}!")).expect("overlap"));
    overlap.must_not = spawn_core::coord::NonEmpty::new(mn).expect("must_not");
    let errs = expect_violation(&chain_of(overlap), &format!("{label}: overlap"));
    assert!(
        errs.iter()
            .any(|v| matches!(v, IntentViolation::BoundaryOverlap { .. })),
        "{label}: overlap produced {errs:?}"
    );
}

fn assert_tightness_mutations(label: &str, spec: &IntentSpec) {
    let known_ce = spec
        .witnesses
        .iter()
        .find(|w| !w.is_positive())
        .expect("counterexample")
        .id()
        .clone();
    let mut tight = spec.clone();
    tight.tightness_checks.push(TightnessCheck {
        kind: TightnessCheckKind::AdversarialSpecGaming {},
        author_id: Text::new("claude-3").expect("author"),
        reviewer_id: Text::new("gpt-4").expect("reviewer"),
        surviving_exploits: vec![known_ce],
    });
    verify_intent_chain(&chain_of(tight.clone()), true)
        .unwrap_or_else(|e| panic!("{label}: valid tightness failed: {e:?}"));
    let mut self_review = tight.clone();
    self_review.tightness_checks[0].reviewer_id = Text::new("claude-opus").expect("reviewer");
    let errs = expect_violation(&chain_of(self_review), &format!("{label}: self review"));
    assert!(
        errs.iter()
            .any(|v| matches!(v, IntentViolation::SelfReviewedTightness { .. })),
        "{label}: self review produced {errs:?}"
    );
    let mut unclosed = tight;
    unclosed.tightness_checks[0].surviving_exploits =
        vec![Text::new("c_unknown_exploit").expect("exploit")];
    let errs = expect_violation(&chain_of(unclosed), &format!("{label}: unclosed exploit"));
    assert!(
        errs.iter()
            .any(|v| matches!(v, IntentViolation::UnclosedExploit { .. })),
        "{label}: unclosed exploit produced {errs:?}"
    );
}

#[test]
fn phase4_specs_reject_adversarial_mutations_for_every_witness() {
    for source in &NEW_SPECS {
        let chain = parse_chain(source.source);
        let spec = single_spec(&chain);
        assert_witness_mutations(source.label, &spec);
        assert_boundary_mutations(source.label, &spec);
        assert_tightness_mutations(source.label, &spec);
    }
}

static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

fn scratch_dir(tag: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "spawn-phase4-{tag}-{}-{}",
        std::process::id(),
        TEST_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&path);
    fs::create_dir_all(&path).expect("create scratch dir");
    path
}

fn normalized_ws(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn assert_ops_spool_private_and_rotation(root: &Path) {
    let spool_path = root.join("server-errors.jsonl");
    let record = build_record(
        Service::SpawnServe,
        "/api/master?token=RouteSecret99#frag",
        500,
        "upstream failed Authorization: Bearer SummarySecret99 postgres://user:DbPass99@db.internal:5432/spawn",
        1234,
        None,
    );
    assert!(!record.route.contains("RouteSecret99"));
    assert!(!record.route.contains('?') && !record.route.contains('#'));
    assert!(!record.summary.contains("SummarySecret99"));
    assert!(!record.summary.contains("DbPass99"));
    assert!(record.summary.contains(REDACTED));

    let spool = Spool::new(&spool_path);
    spool.append(&record).expect("append record");
    let active = fs::symlink_metadata(&spool_path).expect("spool metadata");
    assert!(active.is_file());
    assert_eq!(active.permissions().mode() & 0o777, 0o600);
    let lock_meta = fs::symlink_metadata(lock_path(&spool_path)).expect("lock metadata");
    assert!(lock_meta.is_file());
    assert_eq!(lock_meta.permissions().mode() & 0o777, 0o600);
    assert_eq!(
        spool.read_records().expect("read records"),
        vec![record.clone()]
    );

    // Rotation keeps the previous private spool at <path>.1 and recreates active as 0600.
    let backup = backup_path(&spool_path);
    assert_eq!(backup, root.join("server-errors.jsonl.1"));
    let file = fs::OpenOptions::new()
        .write(true)
        .open(&spool_path)
        .expect("open active");
    file.set_len(SPOOL_MAX_BYTES).expect("grow active spool");
    drop(file);
    spool.append(&record).expect("append rotated record");
    assert_eq!(
        fs::metadata(&backup).expect("backup metadata").len(),
        SPOOL_MAX_BYTES
    );
    assert_eq!(
        spool.read_records().expect("read rotated"),
        vec![record.clone()]
    );
    assert_eq!(
        fs::symlink_metadata(&spool_path)
            .expect("active metadata")
            .permissions()
            .mode()
            & 0o777,
        0o600
    );

    // A planted symlink must be refused without touching the target.
    let victim = root.join("victim.txt");
    fs::write(&victim, "KEEP").expect("write victim");
    let link = root.join("planted.jsonl");
    symlink(&victim, &link).expect("plant symlink");
    assert!(Spool::new(&link).append(&record).is_err());
    assert_eq!(fs::read_to_string(&victim).expect("victim bytes"), "KEEP");
}

fn assert_ops_redaction_matrix() {
    let raw = "Authorization: Bearer SuperSecretTok99 password=Hunter2Pass https://alice:UrlPass99@db.internal/x";
    let redacted = redact(raw);
    for secret in ["SuperSecretTok99", "Hunter2Pass", "UrlPass99"] {
        assert!(!redacted.contains(secret), "leaked {secret}: {redacted}");
    }
    assert!(redacted.contains(REDACTED));
    let mut payload = serde_json::json!({
        "note": "Authorization: Bearer SecretJsonTok99",
        "nested": {"url": "https://u:JsonPass99@h/x"}
    });
    redact_strings(&mut payload);
    let rendered = payload.to_string();
    assert!(!rendered.contains("SecretJsonTok99"));
    assert!(!rendered.contains("JsonPass99"));
    let json_text = serde_json::json!({"token": "SecretJsonTok99"}).to_string();
    let redacted_json = redact(&json_text);
    assert!(!redacted_json.contains("SecretJsonTok99"));
    assert!(redacted_json.contains(REDACTED));
}

fn assert_ops_temp_files_and_manifest(root: &Path) {
    let store = Store::open(root.join("cas")).expect("open cas");
    assert!(store.root().join(spawn_cas::CAS_MARKER).is_file());
    let tmp_meta = fs::symlink_metadata(store.tmp_dir()).expect("tmp dir metadata");
    assert!(tmp_meta.is_dir());
    assert_eq!(tmp_meta.permissions().mode() & 0o777, 0o700);
    let (_f1, p1) = store.temp_file("probe").expect("temp file 1");
    let (_f2, p2) = store.temp_file("probe").expect("temp file 2");
    assert_ne!(p1, p2);
    for path in [&p1, &p2] {
        let meta = fs::symlink_metadata(path).expect("temp metadata");
        assert!(meta.is_file());
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        assert!(path.starts_with(store.tmp_dir()));
    }

    // Backup manifests sort entries deterministically and reject malformed inputs.
    let da = sha256_of(b"backup-a");
    let db = sha256_of(b"backup-b");
    let entry = |path: &[u8], digest: &Digest| ManifestEntry {
        path: path.to_vec(),
        digest: digest.clone(),
        size: Some(1),
    };
    let m1 = Manifest::from_entries(vec![entry(b"b.txt", &db), entry(b"a.txt", &da)]).unwrap();
    let m2 = Manifest::from_entries(vec![entry(b"a.txt", &da), entry(b"b.txt", &db)]).unwrap();
    assert_eq!(m1.text(), m2.text());
    assert_eq!(m1.digest(), m2.digest());
    assert_eq!(
        Manifest::parse(&m1.text())
            .expect("parse manifest")
            .digest(),
        m1.digest()
    );
    let unsorted = format!("{}  b.txt\n{}  a.txt\n", da.hex(), db.hex());
    assert!(Manifest::parse(unsorted.as_bytes()).is_err());
    assert!(
        Manifest::from_entries(vec![entry(b"../escape.txt", &da)]).is_err(),
        "escaping manifest paths must be refused"
    );
    assert!(
        Manifest::from_entries(vec![entry(b"dup.txt", &da), entry(b"dup.txt", &db)]).is_err(),
        "duplicate manifest paths must be refused"
    );
}

#[test]
fn phase4_ops_secret_and_backup_hygiene_oracle() {
    let root = scratch_dir("ops");
    assert_ops_spool_private_and_rotation(&root);
    assert_ops_redaction_matrix();
    assert_ops_temp_files_and_manifest(&root);
    let _ = fs::remove_dir_all(&root);
}

fn assert_cas_canonical_tree(store: &Store) -> Digest {
    let (da, db, dc) = (
        sha256_of(b"tree-a"),
        sha256_of(b"tree-b"),
        sha256_of(b"tree-c"),
    );
    let entry = |name: &str, digest: &Digest, size: u64| TreeEntry::file(name, digest, size);
    let forward = Tree::from_entries(vec![
        entry("a.txt", &da, 1),
        entry("b.txt", &db, 1),
        entry("c.txt", &dc, 1),
    ])
    .unwrap();
    let reverse = Tree::from_entries(vec![
        entry("c.txt", &dc, 1),
        entry("a.txt", &da, 1),
        entry("b.txt", &db, 1),
    ])
    .unwrap();
    assert_eq!(forward, reverse);
    assert_eq!(forward.encode().unwrap(), reverse.encode().unwrap());
    let tree_id = store.put_tree(&forward).expect("put tree");
    assert_eq!(
        store.put_tree(&reverse).expect("put reversed tree"),
        tree_id
    );
    assert_eq!(store.read_tree(&tree_id).expect("read tree"), forward);
    assert!(
        Tree::from_entries(vec![entry("dup.txt", &da, 1), entry("dup.txt", &db, 1),]).is_err(),
        "duplicate tree entry names must be refused"
    );
    tree_id
}

fn assert_cas_snapshot_parent_bounds(store: &Store, tree_id: &Digest) {
    let snapshot = Snapshot {
        tree: tree_id.clone(),
        parents: Vec::new(),
        commit_body: b"commit-body\n".to_vec(),
    };
    let encoded_snapshot = snapshot.encode().expect("encode snapshot");
    assert_eq!(
        encoded_snapshot,
        snapshot.encode().expect("encode snapshot again")
    );
    let snap_id = store.put_merkle_snapshot(&snapshot).expect("put snapshot");
    assert_eq!(
        store
            .put_merkle_snapshot(&snapshot)
            .expect("put snapshot again"),
        snap_id
    );
    assert_eq!(
        store.read_merkle_snapshot(&snap_id).expect("read snapshot"),
        snapshot
    );

    let parent = sha256_of(b"parent-1");
    let duplicate_parents = Snapshot {
        tree: tree_id.clone(),
        parents: vec![parent.clone(), parent.clone()],
        commit_body: b"dup\n".to_vec(),
    };
    assert!(matches!(
        duplicate_parents.encode(),
        Err(CasError::BadFormat(_))
    ));
    let over_cap: Vec<Digest> = (0..=1024u32).map(|i| sha256_of(&i.to_be_bytes())).collect();
    let over = Snapshot {
        tree: tree_id.clone(),
        parents: over_cap,
        commit_body: b"over\n".to_vec(),
    };
    assert!(matches!(over.encode(), Err(CasError::BadFormat(_))));
    let max_ok: Vec<Digest> = (0..1024u32).map(|i| sha256_of(&i.to_be_bytes())).collect();
    let max_snapshot = Snapshot {
        tree: tree_id.clone(),
        parents: max_ok,
        commit_body: b"max\n".to_vec(),
    };
    let max_bytes = max_snapshot.encode().expect("1024 parents allowed");
    assert_eq!(
        Snapshot::decode(&max_bytes).expect("decode 1024 parents"),
        max_snapshot
    );

    // Crafted duplicate-parent bytes are rejected by decode before any lineage read.
    let mut bad_raw = format!("spawn-snapshot-v1\ntree {tree_id}\n").into_bytes();
    let _ = writeln!(bad_raw, "parent {parent}");
    let _ = writeln!(bad_raw, "parent {parent}");
    let _ = writeln!(bad_raw, "commit 1");
    bad_raw.push(b'x');
    assert!(matches!(
        Snapshot::decode(&bad_raw),
        Err(CasError::BadFormat(_))
    ));
}

fn assert_cas_cross_namespace_gc(root: &Path) {
    let now = Arc::new(Mutex::new(SystemTime::now()));
    let clk = {
        let now = Arc::clone(&now);
        Arc::new(move || *now.lock().expect("clock lock"))
    };
    let gc_store = Store::open(root.join("cas-gc"))
        .expect("open gc store")
        .with_clock(clk);
    let data = b"shared-between-namespaces";
    let shared = gc_store
        .put_bytes(NS_ARTIFACTS, data)
        .expect("put shared blob");
    gc_store.touch(NS_CONTEXT, &shared).expect("touch context");
    *now.lock().expect("clock lock") += Duration::from_secs(10);
    let rep = gc_store
        .gc(&Quotas::from([(NS_ARTIFACTS.to_string(), 0)]))
        .expect("gc artifacts only");
    assert!(gc_store.has(&shared));
    assert!(rep.evicted.is_empty());
    assert_eq!(rep.freed_bytes, 0);
    assert_eq!(
        gc_store.namespaces_of(&shared).expect("namespaces"),
        vec![NS_CONTEXT.to_string()]
    );
    let rep = gc_store
        .gc(&Quotas::from([
            (NS_ARTIFACTS.to_string(), 0),
            (NS_CONTEXT.to_string(), 0),
        ]))
        .expect("gc both namespaces");
    assert!(!gc_store.has(&shared));
    assert!(rep.evicted.contains(&shared));
    assert_eq!(
        rep.freed_bytes,
        u64::try_from(data.len()).expect("len fits u64")
    );
}

fn assert_cas_gc_lock_blocks_writers(root: &Path) {
    let lock_store = Arc::new(Store::open(root.join("cas-lock")).expect("open lock store"));
    let held = lock_store.lock_gc().expect("exclusive gc lock");
    let (started_tx, started_rx) = mpsc::channel();
    let (done_tx, done_rx) = mpsc::channel();
    let worker_store = Arc::clone(&lock_store);
    let worker = thread::spawn(move || {
        started_tx.send(()).expect("started");
        let ok = worker_store
            .put_bytes(NS_ARTIFACTS, b"blocked-while-gc")
            .is_ok();
        done_tx.send(ok).expect("done");
    });
    started_rx.recv().expect("worker start");
    assert!(
        done_rx.recv_timeout(Duration::from_millis(250)).is_err(),
        "writer must block while exclusive GC holds the shared lock"
    );
    drop(held);
    assert!(
        done_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("writer done")
    );
    worker.join().expect("join worker");
}

fn assert_cas_chunk_caps(store: &Store) {
    assert_eq!(MAX_VERIFIED_CHUNKED_FILE_BYTES, 256 * 1024 * 1024);
    assert_eq!(CAS_JOB_MAX_STAGED_BYTES, 256 * 1024 * 1024);
    assert_eq!(MAX_VERIFIED_CHUNKED_FILE_CHUNKS, 1024);
    let fake_chunk = sha256_of(b"missing-chunk");
    let over_size = ChunkIndex {
        file_id: sha256_of(b"over-size-file"),
        file_size: MAX_VERIFIED_CHUNKED_FILE_BYTES + 1,
        chunker: CHUNKER_FASTCDC_V1,
        chunks: vec![ChunkRef {
            id: fake_chunk.clone(),
            len: 1,
        }],
    };
    assert!(matches!(
        store.verify_chunk_index(&over_size.file_id, &over_size),
        Err(CasError::CorruptIndex { .. })
    ));
    let many_chunks = ChunkIndex {
        file_id: sha256_of(b"too-many-chunks"),
        file_size: u64::try_from(MAX_VERIFIED_CHUNKED_FILE_CHUNKS + 1).expect("fits"),
        chunker: CHUNKER_FASTCDC_V1,
        chunks: vec![
            ChunkRef {
                id: fake_chunk.clone(),
                len: 1,
            };
            MAX_VERIFIED_CHUNKED_FILE_CHUNKS + 1
        ],
    };
    assert!(matches!(
        store.verify_chunk_index(&many_chunks.file_id, &many_chunks),
        Err(CasError::CorruptIndex { .. })
    ));
    assert!(store.put_chunk_index(NS_ARTIFACTS, &many_chunks).is_err());
}

fn assert_scb1_batch_prevalidation() {
    let blob = b"valid-scb1-blob";
    let good_frame = encode_batch_put(&[CasBatchPutEntry {
        digest: sha256_of(blob).as_bytes(),
        kind: CasObjectKind::Blob,
        payload: blob.to_vec(),
    }]);
    let decoded = decode_batch_put(&good_frame).expect("decode good frame");
    assert_eq!(decoded.entries.len(), 1);
    assert_eq!(decoded.entries[0].payload, blob);
    let mut trailing = good_frame.clone();
    trailing.extend_from_slice(b"trailing");
    assert!(decode_batch_put(&trailing).is_err());
    let mut bad_tag = CAS_BATCH_MAGIC.to_vec();
    bad_tag.extend_from_slice(&1u32.to_be_bytes());
    bad_tag.extend_from_slice(&[0_u8; 32]);
    bad_tag.push(99);
    bad_tag.extend_from_slice(&0u32.to_be_bytes());
    assert!(decode_batch_put(&bad_tag).is_err());
    let big_payload = vec![0_u8; CAS_MAX_OBJECT_BYTES + 1];
    let big_frame = encode_batch_put(&[CasBatchPutEntry {
        digest: [0_u8; 32],
        kind: CasObjectKind::Blob,
        payload: big_payload,
    }]);
    assert!(matches!(
        decode_batch_put(&big_frame),
        Err(NodeError::Body(_))
    ));
    let mut too_many_entries = CAS_BATCH_MAGIC.to_vec();
    too_many_entries.extend_from_slice(
        &u32::try_from(CAS_BATCH_MAX_OBJECTS + 1)
            .expect("fits u32")
            .to_be_bytes(),
    );
    assert!(matches!(
        decode_batch_put(&too_many_entries),
        Err(NodeError::Body(_))
    ));
}

#[test]
fn phase4_cas_merkle_and_gc_safety_oracle() {
    let root = scratch_dir("cas");
    let store = Store::open(root.join("cas")).expect("open cas");
    let tree_id = assert_cas_canonical_tree(&store);
    assert_cas_snapshot_parent_bounds(&store, &tree_id);
    assert_cas_cross_namespace_gc(&root);
    assert_cas_gc_lock_blocks_writers(&root);
    assert_cas_chunk_caps(&store);
    assert_scb1_batch_prevalidation();
    let _ = fs::remove_dir_all(&root);
}

fn assert_batch_get_bounds(digest_hex: &str) {
    let valid_batch_get = serde_json::json!({
        "v": 1,
        "job_id": "agent-1",
        "lease_epoch": 1,
        "digests": [digest_hex],
    });
    assert!(
        CasBatchGetRequest::parse(
            serde_json::to_vec(&valid_batch_get)
                .expect("json")
                .as_slice()
        )
        .is_ok()
    );
    let mut too_many = valid_batch_get.clone();
    too_many["digests"] = serde_json::Value::Array(
        (0..=CAS_BATCH_MAX_OBJECTS)
            .map(|_| serde_json::Value::String(digest_hex.to_string()))
            .collect(),
    );
    assert!(matches!(
        CasBatchGetRequest::parse(serde_json::to_vec(&too_many).expect("json").as_slice()),
        Err(NodeError::Body(_))
    ));
    let mut bad_digest = valid_batch_get.clone();
    bad_digest["digests"] = serde_json::json!(["sha256:NOTHEX"]);
    assert!(matches!(
        CasBatchGetRequest::parse(serde_json::to_vec(&bad_digest).expect("json").as_slice()),
        Err(NodeError::Digest)
    ));
    let mut bad_epoch = valid_batch_get.clone();
    bad_epoch["lease_epoch"] = serde_json::json!(0);
    assert!(matches!(
        CasBatchGetRequest::parse(serde_json::to_vec(&bad_epoch).expect("json").as_slice()),
        Err(NodeError::Body(_))
    ));
    let oversize = vec![b' '; Limit::CasBatchGet.bytes() + 1];
    assert!(matches!(
        CasBatchGetRequest::parse(&oversize),
        Err(NodeError::TooLarge {
            limit: Limit::CasBatchGet,
            ..
        })
    ));
}

fn assert_cas_have_and_checkpoint_bounds(digest_hex: &str) {
    let mut have = CasHaveRequest {
        v: Some(1),
        job_id: "agent-1".to_string(),
        lease_epoch: 1,
        digests: vec![digest_hex.to_string(); CAS_HAVE_MAX_DIGESTS + 1],
    };
    assert!(matches!(have.validate(), Err(NodeError::Body(_))));
    have.digests.truncate(CAS_HAVE_MAX_DIGESTS);
    assert!(have.validate().is_ok());
    have.lease_epoch = 0;
    assert!(have.validate().is_err());

    let checkpoint = |summary: Option<String>, event: String| {
        serde_json::json!({
            "v": 1,
            "job_id": "agent-1",
            "lease_epoch": 1,
            "turn_seq": 1,
            "snapshot": format!("sha256:{}", "b".repeat(64)),
            "source_event_id": event,
            "idempotency_key": "idem-1",
            "summary": summary,
        })
    };
    let parse = |value: &serde_json::Value, job: &str| {
        CheckpointRequest::parse_for_job(serde_json::to_vec(value).expect("json").as_slice(), job)
    };
    let valid_ckpt = checkpoint(Some("progress".into()), "evt-1".into());
    assert!(parse(&valid_ckpt, "agent-1").is_ok());
    assert!(
        parse(
            &checkpoint(Some("x".repeat(MAX_SUMMARY_TEXT + 1)), "evt-1".into()),
            "agent-1"
        )
        .is_err()
    );
    assert!(
        parse(
            &checkpoint(None, "e".repeat(MAX_OPTIONAL_TEXT + 1)),
            "agent-1"
        )
        .is_err()
    );
    let mut bad_snapshot = valid_ckpt.clone();
    bad_snapshot["snapshot"] = serde_json::json!("blob:");
    assert!(parse(&bad_snapshot, "agent-1").is_err());
    assert!(
        parse(&valid_ckpt, "agent-2").is_err(),
        "checkpoint job_id must match the path job id"
    );
}

fn assert_web_viewer_role_contract() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let token_ts = normalized_ws(
        &fs::read_to_string(root.join("web/src/token.ts")).expect("read web/src/token.ts"),
    );
    assert!(
        token_ts.contains(
            "if (role) return role; if (readOnly === false) return { kind: \"operator\" }; return { kind: \"viewer\", expiresAtMs: nowMs + TEN_YEARS_MS };"
        ),
        "resolveSessionRole must fail closed to viewer for unknown roles"
    );
    assert!(
        token_ts.contains(
            "if (readOnly === true) { return role?.kind === \"viewer\" ? role : { kind: \"viewer\", expiresAtMs: nowMs + TEN_YEARS_MS }; }"
        ),
        "explicit read-only must force viewer over an operator role"
    );
    let device_auth_ts = normalized_ws(
        &fs::read_to_string(root.join("web/src/deviceAuth.ts"))
            .expect("read web/src/deviceAuth.ts"),
    );
    assert!(
        device_auth_ts.contains(
            "const tokenRole = classifyTokenRole(fallbackToken); return tokenRole.kind === \"viewer\" ? tokenRole : { kind: \"viewer\", expiresAtMs: nowMs + TEN_YEARS_MS };"
        ),
        "sd1 and non-viewer fallback tokens must resolve to read-only viewer"
    );
}

#[test]
fn phase4_serve_auth_and_attach_bounds_oracle() {
    let digest_hex = format!("sha256:{}", "a".repeat(64));
    assert_batch_get_bounds(&digest_hex);
    assert_cas_have_and_checkpoint_bounds(&digest_hex);
    assert_web_viewer_role_contract();
}

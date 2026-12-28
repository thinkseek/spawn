//! Phase-2 executable `.intent` spec-net oracle tests for production invariants:
//! integrate-land, node-gateway-lease, and backup-restore-drill.
//!
//! Every rule is paired with positive and adversarial witnesses anchored to real
//! Rust tests; spec mutations prove the compiler rejects unanchored, duplicated,
//! overlapping, self-reviewed, and unclosed specs.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use spawn_core::coord::{
    FileLockLease, IntentChain, IntentSpec, IntentViolation, LeaseMode, LeasePath, RepoPath, Text,
    TightnessCheck, TightnessCheckKind, Witness, WitnessOracle, leases_conflict,
    parse_intent_document, parse_intent_dsl, verify_intent_chain,
};
use spawn_core::node_proto::lease_fence_verified::{
    SpawnLeaseFenceFailoverPolicyStatus, spawn_lease_fence_effective_self_fence_grace_ns,
    spawn_lease_fence_effective_self_fence_margin_ns, spawn_lease_fence_kill_grace_ns,
    spawn_lease_fence_validate_failover_policy,
};

struct SpecSource {
    label: &'static str,
    node: &'static str,
    source: &'static str,
}

const SPECS: [SpecSource; 3] = [
    SpecSource {
        label: "spec/intent/integrate-land.intent",
        node: "integrate-land",
        source: include_str!("../../../spec/intent/integrate-land.intent"),
    },
    SpecSource {
        label: "spec/intent/node-gateway-lease.intent",
        node: "node-gateway-lease",
        source: include_str!("../../../spec/intent/node-gateway-lease.intent"),
    },
    SpecSource {
        label: "spec/intent/backup-restore-drill.intent",
        node: "backup-restore-drill",
        source: include_str!("../../../spec/intent/backup-restore-drill.intent"),
    },
];

struct RuleMap {
    rule: &'static str,
    positive: &'static [&'static str],
    counterexample: &'static [&'static str],
}

const INTEGRATE_RULES: &[RuleMap] = &[
    RuleMap {
        rule: "Upstream sync advances refs/heads and refs/spawn-upstream in one atomic transaction and recovers partial legacy state",
        positive: &["p_atomic_sync", "p_bare_roundtrip"],
        counterexample: &[],
    },
    RuleMap {
        rule: "A post-sync step failure rolls the advanced main ref back so the next sync re-advances",
        positive: &["p_rollback_retry"],
        counterexample: &[],
    },
    RuleMap {
        rule: "Clean and pruned PR landing commits pin a deterministic commit timestamp so retries keep the same OID",
        positive: &["p_deterministic_pr", "p_pruned_roundtrip"],
        counterexample: &[],
    },
    RuleMap {
        rule: "Accepted two-parent D6 integrate candidates land onto D6 main in ff-only and squash modes",
        positive: &[
            "p_d6_candidate_ff",
            "p_d6_candidate_squash",
            "p_d6_task_land",
            "p_squash_graft",
        ],
        counterexample: &[],
    },
    RuleMap {
        rule: "D6 squash landing requires the accepted candidate to descend from the expected base snapshot and match the squashed tree",
        positive: &["p_d6_candidate_squash", "p_d6_fail_closed"],
        counterexample: &[],
    },
    RuleMap {
        rule: "Landing verifies the contracted chain and refuses tampered, out-of-scope, wrong-base, or unaccepted candidates without advancing main",
        positive: &["p_verify_chain_land", "p_d6_fail_closed", "p_d6_task_land"],
        counterexample: &[],
    },
    RuleMap {
        rule: "Landing candidates that do not descend from their base or base an unknown commit are named and refused",
        positive: &["p_base_named", "p_d6_fail_closed"],
        counterexample: &[],
    },
    RuleMap {
        rule: "Advance one upstream ref without the other or leave main advanced after a failed sync step",
        positive: &[],
        counterexample: &[
            "c_atomic_half_advance",
            "c_partial_recovery",
            "c_rollback_stranded",
        ],
    },
    RuleMap {
        rule: "Mint retry-varying PR commit timestamps that change OIDs and break push retry",
        positive: &[],
        counterexample: &["c_retry_oid_drift"],
    },
    RuleMap {
        rule: "Land an unaccepted, tampered, out-of-scope, wrong-base, or wrong-tree candidate into main",
        positive: &[],
        counterexample: &[
            "c_tampered_or_oob",
            "c_wrong_base_candidate",
            "c_unaccepted_candidate",
            "c_crypto_refusal",
        ],
    },
];

const LEASE_RULES: &[RuleMap] = &[
    RuleMap {
        rule: "Each lease or dispatch fence has a single active owner and fencing epochs advance monotonically across revisions and retries",
        positive: &[
            "p_single_holder",
            "p_dispatch_owner",
            "p_concurrent_claim",
            "p_epoch_monotonic",
        ],
        counterexample: &[],
    },
    RuleMap {
        rule: "Cancellation, terminal task state, or expired lease grace fences the held lease, bumps the epoch, and refuses stale heartbeats or results",
        positive: &["p_cancel_fences", "p_beat_fences", "p_sweep_fences"],
        counterexample: &[],
    },
    RuleMap {
        rule: "A leased agent execution supersedes local execution and stale boot or epoch authority loses its vouch",
        positive: &["p_lease_supersedes", "p_stale_fencing"],
        counterexample: &[],
    },
    RuleMap {
        rule: "Terminal bridge scopes, replay caps, and authorizer expiry isolate terminals and revoke stale stream access across nodes",
        positive: &[
            "p_bridge_auth_expiry",
            "p_bridge_scope_replay",
            "p_bridge_cross_node",
        ],
        counterexample: &[],
    },
    RuleMap {
        rule: "Exclusive file and directory leases reject overlapping worktree paths across concurrent tasks while shared or disjoint leases coexist",
        positive: &[
            "p_lease_overlap",
            "p_contract_lease_conflict",
            "p_objective_lease_collision",
        ],
        counterexample: &[],
    },
    RuleMap {
        rule: "Competing writers cannot acquire a duplicate remote return lock or reservation before the lease is released",
        positive: &["p_return_lock"],
        counterexample: &[],
    },
    RuleMap {
        rule: "Gateway node and admin authentication fails closed on unknown, revoked, replayed, or mismatched tokens and stale boot ids",
        positive: &["p_admin_isolation", "p_node_auth", "p_cas_authz_isolation"],
        counterexample: &[],
    },
    RuleMap {
        rule: "Lease fencing margins, self-fence grace, and failover policy bounds enforce fencing safety",
        positive: &["p_lease_fence_kernel", "p_lease_fence_proof"],
        counterexample: &[],
    },
    RuleMap {
        rule: "Fenced CAS checkpoints and raw archives refuse stale epochs and unsealed plaintext",
        positive: &["p_cas_checkpoint_fence", "p_raw_archive_fail_closed"],
        counterexample: &[],
    },
    RuleMap {
        rule: "Permit two active owners or reuse a fenced lease epoch while a cancelled, expired, or stale holder stays authorized",
        positive: &[],
        counterexample: &[
            "c_dual_owner",
            "c_cancel_stale_epoch",
            "c_past_grace_stale",
            "c_stale_boot_epoch",
            "c_return_lock_competing",
            "c_cas_lease_fenced",
        ],
    },
    RuleMap {
        rule: "Allow overlapping exclusive worktree leases or cross-node terminal stream spoofing",
        positive: &[],
        counterexample: &[
            "c_lease_overlap",
            "c_contract_lease_collision",
            "c_cross_node_spoof",
        ],
    },
    RuleMap {
        rule: "Accept mismatched admin or node auth, replayed sequences, revoked nodes, or plaintext archives pretending to be sealed",
        positive: &[],
        counterexample: &[
            "c_replay_revoked",
            "c_admin_token_mismatch",
            "c_terminal_auth_revoked",
            "c_raw_plaintext",
        ],
    },
    RuleMap {
        rule: "Bypass terminal scope, interactive scope restrictions, or replay capacity caps",
        positive: &[],
        counterexample: &["c_scope_replay_cap"],
    },
    RuleMap {
        rule: "Weaken lease fence margins, kill grace, or failover policy bounds below safe limits",
        positive: &[],
        counterexample: &["c_lease_fence_policy"],
    },
];

const BACKUP_RULES: &[RuleMap] = &[
    RuleMap {
        rule: "Store manifests bind exact file sizes, SHA-256 hashes, generation order, and seal keys while refusing malformed or wrong-version manifests",
        positive: &[
            "p_store_put_verify",
            "p_store_manifest",
            "p_record_key_policy",
            "p_keep_bucket",
        ],
        counterexample: &[],
    },
    RuleMap {
        rule: "Incremental transcript segments record append offsets and deduplicate so rebuild reproduces every byte with ciphertext SHA-256 and HMAC conservation",
        positive: &["p_store_hmac_plan", "p_store_put_verify"],
        counterexample: &[],
    },
    RuleMap {
        rule: "CAS snapshot and restore round-trips conserve file bytes, modes, timestamps, symlinks, rename deltas, and deterministic snapshot keys",
        positive: &[
            "p_cas_roundtrip",
            "p_cas_dedup_rename",
            "p_store_restore_atomic",
        ],
        counterexample: &[],
    },
    RuleMap {
        rule: "Content-addressed blobs, chunks, manifests, and fm graphs verify their digests and affected paths on every read, failing closed on tamper or loss",
        positive: &[
            "p_cas_integrity",
            "p_cas_crafted_manifest",
            "p_cas_rollback",
        ],
        counterexample: &[],
    },
    RuleMap {
        rule: "Incremental restore applies full plus incremental bundles and Git objects to the exact recorded ref heads with fsck passing",
        positive: &["p_drill_restore_repo", "p_drill_fsck_ro"],
        counterexample: &[],
    },
    RuleMap {
        rule: "D6 backup preparation exports full and incremental bundles that restore identical ref heads and refuses missing CAS or read-only ledgers",
        positive: &["p_d6_backup"],
        counterexample: &[],
    },
    RuleMap {
        rule: "Restore drill compares restored transcripts and Git refs against record hashes, live refs, and commit maps and reports every mismatch",
        positive: &["p_drill_transcripts", "p_drill_refs", "p_restore_prefix"],
        counterexample: &[],
    },
    RuleMap {
        rule: "Restore drill enforces chain key isolation, safe member extraction, scratch guards, and disk floor limits",
        positive: &["p_drill_chain", "p_drill_extraction", "p_drill_plain_tree"],
        counterexample: &[],
    },
    RuleMap {
        rule: "Restore drill fsck fails closed on corrupt packs with bounded diagnostics and never hides a corrupt pack",
        positive: &["p_drill_fsck_corrupt", "p_drill_fsck_ro"],
        counterexample: &[],
    },
    RuleMap {
        rule: "Restored PostgreSQL events decode end to end and match the recorded event count and max event id",
        positive: &["p_verify_restored_events"],
        counterexample: &[],
    },
    RuleMap {
        rule: "Silently lose blobs, chunks, transcript bytes, or manifest entries or accept tampered snapshot or manifest bytes",
        positive: &[],
        counterexample: &[
            "c_blob_loss",
            "c_manifest_tamper",
            "c_crafted_manifest",
            "c_wrong_version_manifest",
            "c_restore_partial_raced",
        ],
    },
    RuleMap {
        rule: "Restore across mismatched encryption keys, extract unsafe archive members, or hide corrupt Git packs from fsck",
        positive: &[],
        counterexample: &[
            "c_chain_key_crossing",
            "c_member_escape",
            "c_corrupt_pack",
            "c_symlink_escape",
            "c_record_key_mismatch",
            "c_keep_bucket_refusal",
        ],
    },
    RuleMap {
        rule: "Report restore parity when restored refs, transcripts, or event counts differ from the record or live ledger head",
        positive: &[],
        counterexample: &[
            "c_transcript_mismatch",
            "c_ref_mismatch",
            "c_decode_failure",
        ],
    },
    RuleMap {
        rule: "Proceed with D6 backup when the CAS store is missing or the referenced ledger is read-only",
        positive: &[],
        counterexample: &["c_d6_missing_cas"],
    },
];

fn rule_maps(label: &str) -> &'static [RuleMap] {
    match label {
        "spec/intent/integrate-land.intent" => INTEGRATE_RULES,
        "spec/intent/node-gateway-lease.intent" => LEASE_RULES,
        "spec/intent/backup-restore-drill.intent" => BACKUP_RULES,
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
    let Ok(entries) = std::fs::read_dir(dir) else {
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
        let rel = rel.to_string_lossy();
        let parts: Vec<&str> = rel.split('/').collect();
        if parts.len() == 4
            && parts[0] == "crates"
            && parts[2] == "tests"
            && let Some(stem) = path.file_stem().and_then(|s| s.to_str())
        {
            names.insert(stem.to_string());
        }
        let Ok(source) = std::fs::read_to_string(&path) else {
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
    if let Ok(gate) = std::fs::read_to_string(root.join("gate.toml")) {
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
        let Ok(entries) = std::fs::read_dir(root.join(sub)) else {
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
    spec: &SpecSource,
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
                "{}: test oracle '{}' has no real Rust test or target",
                spec.label,
                name.as_str()
            ),
            Some(WitnessOracle::Check { name }) => assert!(
                real_checks.contains(name.as_str()),
                "{}: check oracle '{}' has no real gate stage or script",
                spec.label,
                name.as_str()
            ),
            Some(WitnessOracle::Scenario { .. } | WitnessOracle::Conservation { .. }) | None => {
                panic!(
                    "{}: witness '{}' must anchor a real test or check",
                    spec.label,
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
fn phase2_specs_verify_strictly_and_anchor_every_rule() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let real_tests = real_test_names(&root);
    let real_checks = real_check_names(&root);
    for spec in &SPECS {
        let chain = parse_chain(spec.source);
        let receipt = verify_intent_chain(&chain, true)
            .unwrap_or_else(|violations| panic!("{}: verify: {violations:?}", spec.label));
        assert_eq!((receipt.node_count, receipt.edge_count), (1, 0));
        let node = &chain.nodes[0];
        assert_eq!(node.id.as_str(), spec.node);

        let json = serde_json::to_vec(&chain).expect("intent chain json");
        assert_eq!(
            parse_intent_document(&json).expect("json decode"),
            chain,
            "{}: JSON round-trip must preserve the chain",
            spec.label
        );
        assert_oracle_anchored(spec, node, &real_tests, &real_checks);
        assert_rule_map(spec, node);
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
fn phase2_specs_reject_adversarial_mutations_for_every_witness() {
    for source in &SPECS {
        let chain = parse_chain(source.source);
        let spec = single_spec(&chain);
        assert_witness_mutations(source.label, &spec);
        assert_boundary_mutations(source.label, &spec);
        assert_tightness_mutations(source.label, &spec);
    }
}

#[test]
fn lease_overlap_positive_and_adversarial_traces() {
    let path = |p: &str| RepoPath::new(p).expect("valid repo path");
    let lease = |p: &str, mode: LeaseMode| FileLockLease {
        path: LeasePath::File(path(p)),
        mode,
    };
    let dir = |p: &str, mode: LeaseMode| FileLockLease {
        path: LeasePath::Dir(path(p)),
        mode,
    };
    let cases = [
        (
            lease("crates/demo/src/a.rs", LeaseMode::Exclusive),
            lease("crates/demo/src/a.rs", LeaseMode::Exclusive),
            true,
            "same exclusive file",
        ),
        (
            lease("crates/demo/src/a.rs", LeaseMode::Exclusive),
            lease("crates/demo/src/a.rs", LeaseMode::Shared),
            true,
            "exclusive file against shared holder",
        ),
        (
            lease("crates/demo/src/a.rs", LeaseMode::Shared),
            lease("crates/demo/src/a.rs", LeaseMode::Shared),
            false,
            "shared file pool",
        ),
        (
            lease("crates/demo/src/a.rs", LeaseMode::Exclusive),
            dir("crates/demo/src", LeaseMode::Exclusive),
            true,
            "directory ancestor covers file",
        ),
        (
            dir("crates/demo/src", LeaseMode::Exclusive),
            dir("crates/demo/src/sub", LeaseMode::Shared),
            true,
            "nested directories overlap",
        ),
        (
            lease("crates/demo/src/a.rs", LeaseMode::Exclusive),
            lease("crates/demo/src/b.rs", LeaseMode::Exclusive),
            false,
            "disjoint files",
        ),
        (
            dir("crates/demo/src", LeaseMode::Shared),
            dir("crates/demo/other", LeaseMode::Exclusive),
            false,
            "disjoint directories",
        ),
    ];
    for (left, right, want, label) in cases {
        assert_eq!(leases_conflict(&left, &right), want, "{label}");
        assert_eq!(
            leases_conflict(&right, &left),
            want,
            "{label}: conflict must be symmetric"
        );
    }
    for bad in [
        "",
        "/abs/path.rs",
        "../escape.rs",
        "a/../b.rs",
        "a//b.rs",
        "a/./b.rs",
        ".git/config",
        "nested/.git/HEAD",
    ] {
        assert!(
            RepoPath::new(bad).is_err(),
            "unsafe worktree lease path must be refused: {bad}"
        );
    }
}

#[test]
fn lease_fence_verified_kernel_positive_and_adversarial_traces() {
    const SEC_NS: i64 = 1_000_000_000;
    assert_eq!(spawn_lease_fence_effective_self_fence_margin_ns(0), 0);
    assert_eq!(spawn_lease_fence_effective_self_fence_margin_ns(-5), 0);
    assert_eq!(
        spawn_lease_fence_effective_self_fence_margin_ns(30 * SEC_NS),
        10 * SEC_NS
    );
    assert_eq!(
        spawn_lease_fence_effective_self_fence_grace_ns(30 * SEC_NS),
        5 * SEC_NS
    );
    let configured = 10 * SEC_NS;
    let ttl = 15 * SEC_NS;
    for (reason, want) in [
        (
            spawn_core::node_proto::lease_fence_verified::SpawnLeaseFenceKillReason::SelfFenced,
            2_500_000_000,
        ),
        (
            spawn_core::node_proto::lease_fence_verified::SpawnLeaseFenceKillReason::Fenced,
            configured,
        ),
        (
            spawn_core::node_proto::lease_fence_verified::SpawnLeaseFenceKillReason::Revoked,
            configured,
        ),
        (
            spawn_core::node_proto::lease_fence_verified::SpawnLeaseFenceKillReason::Unknown,
            configured,
        ),
        (
            spawn_core::node_proto::lease_fence_verified::SpawnLeaseFenceKillReason::DrainTimeout,
            ttl / 3,
        ),
    ] {
        assert_eq!(
            spawn_lease_fence_kill_grace_ns(reason, configured, ttl),
            want,
            "{reason:?}"
        );
    }
    assert_eq!(
        spawn_lease_fence_validate_failover_policy(10_000, 15_000, 5_000),
        SpawnLeaseFenceFailoverPolicyStatus::Valid
    );
    for (lost, lease_ttl, grace) in [
        (9_999, 15_000, 5_000),
        (30_000, 14_999, 5_000),
        (30_000, 30_000, 4_999),
        (30_000, 300_001, 5_000),
    ] {
        assert!(
            spawn_lease_fence_validate_failover_policy(lost, lease_ttl, grace)
                != SpawnLeaseFenceFailoverPolicyStatus::Valid,
            "invalid failover policy must be refused: {lost}/{lease_ttl}/{grace}"
        );
    }
    assert!(
        spawn_core::node_proto::lease_fence_verified::SpawnLeaseFenceKillReason::from_i32(5)
            .is_none()
    );
}

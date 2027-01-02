//! Phase-2 executable `.intent` spec-net oracle tests for production invariants:
//! integrate-land, node-gateway-lease, and backup-restore-drill.
//!
//! Every rule is paired with positive and adversarial witnesses anchored to real
//! Rust tests; spec mutations prove the compiler rejects unanchored, duplicated,
//! overlapping, self-reviewed, and unclosed specs.

#[path = "common/intent_spec_net.rs"]
mod intent_spec_net;

use intent_spec_net::{RuleMap, SpecSource, assert_phase_mutations, verify_phase_specs};
use spawn_core::coord::{FileLockLease, LeaseMode, LeasePath, RepoPath, leases_conflict};
use spawn_core::node_proto::lease_fence_verified::{
    SpawnLeaseFenceFailoverPolicyStatus, spawn_lease_fence_effective_self_fence_grace_ns,
    spawn_lease_fence_effective_self_fence_margin_ns, spawn_lease_fence_kill_grace_ns,
    spawn_lease_fence_validate_failover_policy,
};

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

#[test]
fn phase2_specs_verify_strictly_and_anchor_every_rule() {
    verify_phase_specs(&SPECS, rule_maps, false);
}

#[test]
fn phase2_specs_reject_adversarial_mutations_for_every_witness() {
    assert_phase_mutations(&SPECS);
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

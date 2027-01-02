//! Phase-6 executable `.intent` spec-net oracle tests for production invariants:
//! bridge-cursor-and-scoped-memory, host-cas-merkle-depth-and-gc-isolation,
//! and cli-mission-push-and-scratch-fencing.
//!
//! Verifies all 64 workspace `.intent` specifications through the real
//! `spawn-core` DSL compiler/verifier, asserts every witness anchors a real
//! test or gate check, enforces real `fn` test oracles for the new specs,
//! rejects adversarial mutations of the three new specs, and exercises their
//! invariants against real source contracts.

#[path = "common/intent_spec_net.rs"]
mod intent_spec_net;

use std::fs;
use std::path::Path;

use intent_spec_net::{RuleMap, SpecSource, assert_phase_mutations, verify_phase_specs};

const NEW_SPECS: [SpecSource; 3] = [
    SpecSource {
        label: "spec/intent/bridge-cursor-and-scoped-memory.intent",
        node: "bridge-cursor-and-scoped-memory",
        source: include_str!("../../../spec/intent/bridge-cursor-and-scoped-memory.intent"),
    },
    SpecSource {
        label: "spec/intent/host-cas-merkle-depth-and-gc-isolation.intent",
        node: "host-cas-merkle-depth-and-gc-isolation",
        source: include_str!("../../../spec/intent/host-cas-merkle-depth-and-gc-isolation.intent"),
    },
    SpecSource {
        label: "spec/intent/cli-mission-push-and-scratch-fencing.intent",
        node: "cli-mission-push-and-scratch-fencing",
        source: include_str!("../../../spec/intent/cli-mission-push-and-scratch-fencing.intent"),
    },
];

const BRIDGE_MEMORY_RULES: &[RuleMap] = &[
    RuleMap {
        rule: "Transcript replacement resets the line cursor while preserving native session identity, ending or unmounting executions fail closed on input and keys, and delivery marks normalize moved and retry suffixes to the base key",
        positive: &[
            "p_transcript_cursor",
            "p_gemini_cursor",
            "p_ending_input_guard",
            "p_delivery_mark_base_key",
            "p_behavioral_oracle",
        ],
        counterexample: &[],
    },
    RuleMap {
        rule: "Scoped memory reads accept only bounded regular UTF-8 notes while rejecting symlinks and FIFOs, and Bridge drop detaches hung mount workers after the bounded mount drain",
        positive: &["p_scoped_memory_regular_files", "p_bounded_mount_drain"],
        counterexample: &[],
    },
    RuleMap {
        rule: "Resume a replaced transcript from a stale line cursor, accept input or keys on an ending execution, create suffixed delivery marks, read symlink FIFO or oversized notes, or hang Bridge drop on a stuck mount worker",
        positive: &[],
        counterexample: &[
            "c_transcript_stale_cursor",
            "c_ending_input_leak",
            "c_delivery_mark_suffix",
            "c_scoped_memory_special_file",
            "c_mount_drop_hang",
        ],
    },
];

const HOST_CAS_RULES: &[RuleMap] = &[
    RuleMap {
        rule: "The large-file trailer check scans bytes without panicking on UTF-8, Merkle walkers and git imports bound tree depth at 128 and git object bodies at CHUNK_MAX, and glob matching uses iterative DP with bounded ignore files",
        positive: &[
            "p_utf8_trailer",
            "p_merkle_depth_bound",
            "p_tree_mutation_depth",
            "p_git_import_bounds",
            "p_git_object_size_bound",
            "p_glob_dp_and_ignore_bounds",
            "p_behavioral_oracle",
        ],
        counterexample: &[],
    },
    RuleMap {
        rule: "Persistent GC protects the chunk index of blobs stored in the ephemeral artifacts namespace so cross-namespace sweeps never delete live chunk indices",
        positive: &["p_ephemeral_gc_protection"],
        counterexample: &[],
    },
    RuleMap {
        rule: "Panic on UTF-8 trailer prefixes, bypass depth 128 or object size bounds, backtrack exponentially on glob stars, read unbounded ignore files, or garbage-collect a live ephemeral-namespace chunk index",
        positive: &[],
        counterexample: &[
            "c_utf8_trailer_panic",
            "c_merkle_depth_bypass",
            "c_oversized_git_object",
            "c_glob_backtracking",
            "c_ephemeral_chunk_gc",
        ],
    },
];

const CLI_FENCING_RULES: &[RuleMap] = &[
    RuleMap {
        rule: "mission push authenticates the source mission before mutating the source repository, disables repository hooks, withdraws pending requests on git failure, bounds wait, and mission moved accepts only canonical lowercase 40-hex commits",
        positive: &[
            "p_push_auth_before_mutation",
            "p_push_hooks_disabled",
            "p_push_withdraw_on_failure",
            "p_push_wait_bounded",
            "p_moved_canonical_sha",
            "p_behavioral_oracle",
        ],
        counterexample: &[],
    },
    RuleMap {
        rule: "TempDirGuard creates fresh private 0700 random directories refusing pre-created symlinks, handoff goals preserve initial_prompt over legacy prompt and summary, and scratch owner claims serialize under an exclusive flock",
        positive: &[
            "p_temp_dir_guard_private",
            "p_handoff_goal_prompt",
            "p_scratch_owner_flock",
        ],
        counterexample: &[],
    },
    RuleMap {
        rule: "Mutate a source repository before authorization, run repo hooks, leak an unwithdrawn push request, accept non-canonical move commits or unbounded wait, follow pre-created temp symlinks, drop initial_prompt on handoff, or race concurrent scratch claims",
        positive: &[],
        counterexample: &[
            "c_push_pre_auth_mutation",
            "c_push_hook_execution",
            "c_push_request_leak",
            "c_moved_noncanonical_sha",
            "c_temp_dir_symlink_follow",
            "c_handoff_prompt_loss",
            "c_scratch_claim_race",
        ],
    },
];

fn rule_maps(label: &str) -> &'static [RuleMap] {
    match label {
        "spec/intent/bridge-cursor-and-scoped-memory.intent" => BRIDGE_MEMORY_RULES,
        "spec/intent/host-cas-merkle-depth-and-gc-isolation.intent" => HOST_CAS_RULES,
        "spec/intent/cli-mission-push-and-scratch-fencing.intent" => CLI_FENCING_RULES,
        other => panic!("unexpected spec {other}"),
    }
}

#[test]
fn phase6_new_specs_verify_and_anchor_every_rule() {
    verify_phase_specs(&NEW_SPECS, rule_maps, true);
}

#[test]
fn phase6_specs_reject_adversarial_mutations_for_every_witness() {
    assert_phase_mutations(&NEW_SPECS);
}

fn normalized_ws(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn read_normalized(root: &Path, rel: &str) -> String {
    normalized_ws(&fs::read_to_string(root.join(rel)).unwrap_or_else(|e| panic!("read {rel}: {e}")))
}

fn assert_contract(root: &Path, rel: &str, needles: &[&str]) {
    let source = read_normalized(root, rel);
    for needle in needles {
        assert!(
            source.contains(needle),
            "{rel} must contain contract anchor: {needle}"
        );
    }
}

#[test]
fn phase6_intent_spec_net_contract_oracle() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    assert_contract(
        &root,
        "crates/spawn-core/src/bridge/output.rs",
        &[
            "active.follow.cursor = LineCursor { native: active.follow.cursor.native.clone(), ..LineCursor::default() };",
        ],
    );
    assert_contract(
        &root,
        "crates/spawn-core/src/bridge/handling.rs",
        &["Settled::Ending(format!(", "input and keys cannot reach it"],
    );
    assert_contract(
        &root,
        "crates/spawn-cli/src/deliver/reports.rs",
        &["let mark = delivery_mark(delivery_base_key(&order.key));"],
    );
    assert_contract(
        &root,
        "crates/spawn-cli/src/deliver/scoped_memory.rs",
        &[
            "read_regular(root, &TreePath::from(relative.as_str()), limit)",
            "if truncated {",
        ],
    );
    assert_contract(
        &root,
        "crates/spawn-core/src/bridge/state.rs",
        &[
            "while !pending.handle.is_finished() && std::time::Instant::now() < deadline {",
            "left detached",
        ],
    );
    assert_contract(
        &root,
        "crates/spawn-host/src/cas_merkle.rs",
        &[
            "t.get(..pb.len()) .is_some_and(|p| p.eq_ignore_ascii_case(pb))",
            "const MAX_IGNORE_FILE_BYTES: u64 = 1 << 20;",
        ],
    );
    assert_contract(
        &root,
        "crates/spawn-host/src/merkle_merge.rs",
        &["let mut dp = vec![false; n + 1];"],
    );
    assert_contract(
        &root,
        "crates/spawn-cas/src/merkle.rs",
        &["pub const MAX_TREE_DEPTH: usize = 128;"],
    );
    assert_contract(
        &root,
        "crates/spawn-host/src/git_border.rs",
        &[
            "const MAX_GIT_OBJECT_BYTES: u64 = spawn_cas::CHUNK_MAX as u64;",
            "if size > MAX_GIT_OBJECT_BYTES {",
        ],
    );
    assert_contract(
        &root,
        "crates/spawn-cas/src/gc_fence.rs",
        &["let protection = if pinned.contains(&idx.digest) || ephemeral_hit {"],
    );
    assert_contract(
        &root,
        "crates/spawn-cli/src/missions.rs",
        &[
            "core.hooksPath=/dev/null",
            "withdraw(store, request)",
            "--{name} is a full commit id",
            "const PUSH_WAIT_MAX_SECS: u64 = 86_400;",
        ],
    );
    assert_contract(
        &root,
        "crates/spawn-cli/src/missions/task_land.rs",
        &["std::fs::DirBuilder::new().mode(0o700).create(&path)"],
    );
    assert_contract(
        &root,
        "crates/spawn-cli/src/remote_agent/handoff.rs",
        &["inputs[\"initial_prompt\"]"],
    );
    assert_contract(
        &root,
        "crates/spawn-cli/src/scratch_owner.rs",
        &["rustix::fs::flock(&file, FlockOperation::LockExclusive)"],
    );
}

//! Issue #350: the per-node rollout status the control plane derives from
//! the single active `spawn_node_release` ledger row and each v1 node's
//! latest beat — its reported `build_sha` and the validated `upgrade` block
//! (`upgrading` / `rolled_back`).
//!
//! One closed ADT feeds every surface: `spawn node list` (table and
//! `--json`), `/api/nodes` and `/api/hardware` (both emit [`rollout_json`]),
//! and the web UI, which mirrors the wording. The exact human strings are
//! part of the contract: `current`, `upgrading to <tag>`,
//! `rolled back from <tag>: <reason>` (with `no_beat` expanded to
//! `no beat within 120 s`) and `behind`.
//!
//! The SHA comparison mirrors `spawn_build_sha_same` in
//! `crates/spawn-postgres/sql/schema.sql`: both sides are 7..=64 lowercase
//! hex and they are equal or a prefix of one another in either direction.

use serde_json::{Value, json};
use spawn_postgres::{NodeRelease, NodeUpgradeReason, NodeUpgradeState, NodeV1};

/// The rollout status of one v1 node against the active release.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Rollout {
    /// The node's reported build is the active release target.
    Current { tag: String },
    /// The node's latest beat reports an in-flight upgrade. `tag` names the
    /// active release when the block's seq is its ordinal; for a block of
    /// an older ordinal (a newer release was published mid-upgrade) the
    /// target build SHA is the name instead.
    Upgrading {
        seq: u64,
        tag: Option<String>,
        build_sha: String,
    },
    /// The node's latest beat reports that the active release's upgrade
    /// rolled back, with the closed failure reason.
    RolledBack {
        seq: u64,
        tag: String,
        build_sha: String,
        reason: NodeUpgradeReason,
    },
    /// An active release exists with a different target build and the node
    /// has no `upgrading`/`rolled_back` block for its seq: it is waiting
    /// for the offer.
    Behind { tag: String },
}

/// The first 12 hex chars of a build SHA for compact fallback names.
pub(crate) fn short_sha(sha: &str) -> String {
    sha.chars().take(12).collect()
}

/// Whether `reported` and `target` name the same build, mirroring
/// `spawn_build_sha_same` (equality or a 7..=64-hex prefix either way).
pub(crate) fn build_matches(reported: &str, target: &str) -> bool {
    is_lower_hex_sha(reported)
        && is_lower_hex_sha(target)
        && (reported == target || target.starts_with(reported) || reported.starts_with(target))
}

pub(crate) fn is_lower_hex_sha(value: &str) -> bool {
    (7..=64).contains(&value.len())
        && value
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Derive a node's rollout status. `None` when no release is active (the
/// ledger row is absent after `spawn node release off`); stale upgrade
/// blocks for older monotonic seqs do not dominate the current release.
pub(crate) fn rollout_for(node: &NodeV1, release: Option<&NodeRelease>) -> Option<Rollout> {
    let release = release?;
    let active_seq = u64::try_from(release.seq).unwrap_or(u64::MAX);
    let on_target = node
        .build_sha
        .as_deref()
        .is_some_and(|reported| build_matches(reported, &release.build_sha));

    if let Some(upgrade) = &node.upgrade {
        if upgrade.seq == active_seq {
            match upgrade.state {
                NodeUpgradeState::Upgrading => {
                    return Some(Rollout::Upgrading {
                        seq: upgrade.seq,
                        tag: Some(release.tag.clone()),
                        build_sha: upgrade.build_sha.clone(),
                    });
                }
                NodeUpgradeState::RolledBack => {
                    // The SQL projection only keeps a rolled_back block that
                    // carries a closed reason, and the proto validator
                    // requires one; a missing reason is unreachable from the
                    // store, so fall through to the build comparison.
                    if let Some(reason) = upgrade.reason {
                        return Some(Rollout::RolledBack {
                            seq: upgrade.seq,
                            tag: release.tag.clone(),
                            build_sha: upgrade.build_sha.clone(),
                            reason,
                        });
                    }
                }
            }
        } else if upgrade.state == NodeUpgradeState::Upgrading {
            // The fleet-wide one-at-a-time halt keys on any `upgrading`
            // beat regardless of seq; show the in-flight upgrade with its
            // target build as the name until the newer release's seq matches.
            return Some(Rollout::Upgrading {
                seq: upgrade.seq,
                tag: None,
                build_sha: upgrade.build_sha.clone(),
            });
        }
        // A stale `rolled_back` for an older seq leaves the node on its old
        // build; the build comparison below decides current vs behind.
    }

    Some(if on_target {
        Rollout::Current {
            tag: release.tag.clone(),
        }
    } else {
        Rollout::Behind {
            tag: release.tag.clone(),
        }
    })
}

/// The exact one-line human wording for a rollout status (the web mirrors
/// these strings in `web/src/nodes.ts`).
pub(crate) fn rollout_text(rollout: &Rollout) -> String {
    match rollout {
        Rollout::Current { .. } => "current".to_string(),
        Rollout::Upgrading { tag: Some(tag), .. } => format!("upgrading to {tag}"),
        Rollout::Upgrading {
            tag: None,
            build_sha,
            ..
        } => format!("upgrading to {}", short_sha(build_sha)),
        Rollout::RolledBack { tag, reason, .. } => {
            format!("rolled back from {tag}: {}", reason.human())
        }
        Rollout::Behind { .. } => "behind".to_string(),
    }
}

/// The JSON object every node surface embeds as its `rollout` key; `null`
/// without an active release. The `text` field carries the exact wording
/// for JSON consumers; the web derives its own identical text.
pub(crate) fn rollout_json(rollout: Option<&Rollout>) -> Value {
    let Some(rollout) = rollout else {
        return Value::Null;
    };
    let text = rollout_text(rollout);
    match rollout {
        Rollout::Current { tag } => json!({
            "state": "current",
            "tag": tag,
            "text": text,
        }),
        Rollout::Upgrading {
            seq,
            tag,
            build_sha,
        } => json!({
            "state": "upgrading",
            "seq": seq,
            "tag": tag,
            "build_sha": build_sha,
            "text": text,
        }),
        Rollout::RolledBack {
            seq,
            tag,
            build_sha,
            reason,
        } => json!({
            "state": "rolled_back",
            "seq": seq,
            "tag": tag,
            "build_sha": build_sha,
            "reason": reason.as_wire(),
            "reason_text": reason.human(),
            "text": text,
        }),
        Rollout::Behind { tag } => json!({
            "state": "behind",
            "tag": tag,
            "text": text,
        }),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::disallowed_methods)]
    use super::*;
    use spawn_postgres::NodeUpgrade;
    use std::collections::BTreeMap;

    const TARGET: &str = "0123456789abcdef0123456789abcdef01234567";
    const OLD: &str = "fedcba9876543210fedcba9876543210fedcba98";
    const SHORT: &str = "0123456789ab";

    fn rel(seq: i64, tag: &str) -> NodeRelease {
        NodeRelease {
            seq,
            tag: tag.into(),
            build_sha: TARGET.into(),
            assets: BTreeMap::from([("linux/amd64".into(), format!("sha256:{}", "a".repeat(64)))]),
            updated_at_ms: 1,
        }
    }
    fn node(sha: Option<&str>, up: Option<NodeUpgrade>) -> NodeV1 {
        let mut raw = json!({"name":"n1","node_id":null,"cell_id":"c0","status":"pending","drained":false,"degraded":false,"lost_recorded":false,"host_fault_strikes":0,"boot_id":null,"beat_seq":1,"last_beat_ms":1_796_233_000_000_i64,"spec_sha256":null,"spec":null,"warm_bases":[]});
        if let Some(s) = sha {
            raw["build_sha"] = json!(s);
        }
        if let Some(u) = up {
            raw["upgrade"] = serde_json::to_value(u).unwrap();
        }
        serde_json::from_value(raw).unwrap()
    }
    fn upg(seq: u64, state: NodeUpgradeState, reason: Option<NodeUpgradeReason>) -> NodeUpgrade {
        NodeUpgrade {
            seq,
            state,
            build_sha: TARGET.into(),
            reason,
        }
    }

    #[test]
    fn rollout_build_prefix_and_state_transition_matrix() {
        for (a, b, ok) in [
            (TARGET, TARGET, true),
            (SHORT, TARGET, true),
            (TARGET, SHORT, true),
            ("0123456", TARGET, true),
            (OLD, TARGET, false),
            ("012345", TARGET, false),
            ("0123456789ABCDEF", TARGET, false),
            ("", TARGET, false),
        ] {
            assert_eq!(build_matches(a, b), ok, "{a} vs {b}");
        }
        assert!(rollout_for(&node(Some(TARGET), None), None).is_none());
        assert_eq!(rollout_json(None), Value::Null);

        let r1 = rel(1, "v0.7.0");
        let cur = rollout_for(&node(Some(SHORT), None), Some(&r1)).unwrap();
        assert_eq!(
            (
                rollout_text(&cur).as_str(),
                &rollout_json(Some(&cur))["state"]
            ),
            ("current", &json!("current"))
        );
        for sha in [Some(OLD), None] {
            let beh = rollout_for(&node(sha, None), Some(&r1)).unwrap();
            assert_eq!(
                (
                    rollout_text(&beh).as_str(),
                    &rollout_json(Some(&beh))["state"]
                ),
                ("behind", &json!("behind"))
            );
        }

        let r7 = rel(7, "v0.8.0");
        let u_act = rollout_for(
            &node(Some(OLD), Some(upg(7, NodeUpgradeState::Upgrading, None))),
            Some(&r7),
        )
        .unwrap();
        assert_eq!(
            (
                rollout_text(&u_act).as_str(),
                &rollout_json(Some(&u_act))["tag"]
            ),
            ("upgrading to v0.8.0", &json!("v0.8.0"))
        );
        let u_stale = rollout_for(
            &node(Some(OLD), Some(upg(4, NodeUpgradeState::Upgrading, None))),
            Some(&rel(9, "v0.9.0")),
        )
        .unwrap();
        assert_eq!(rollout_text(&u_stale), "upgrading to 0123456789ab");
    }

    #[test]
    fn rollout_rollback_and_stale_seq_contract() {
        let r1 = rel(1, "v0.7.0");
        let r2 = rel(2, "v0.7.1");
        for (reason, txt) in [
            (
                NodeUpgradeReason::FetchFailed,
                "rolled back from v0.7.1: fetch failed",
            ),
            (
                NodeUpgradeReason::VerifyFailed,
                "rolled back from v0.7.1: verify failed",
            ),
            (
                NodeUpgradeReason::CrashLoop,
                "rolled back from v0.7.1: crash loop",
            ),
            (
                NodeUpgradeReason::NoBeat,
                "rolled back from v0.7.1: no beat within 120 s",
            ),
        ] {
            let rb = rollout_for(
                &node(
                    Some(OLD),
                    Some(upg(2, NodeUpgradeState::RolledBack, Some(reason))),
                ),
                Some(&r2),
            )
            .unwrap();
            assert_eq!(
                (
                    rollout_text(&rb).as_str(),
                    &rollout_json(Some(&rb))["reason"]
                ),
                (txt, &json!(reason.as_wire()))
            );
        }
        // Stale seq or missing reason falls through to behind.
        assert_eq!(
            rollout_text(
                &rollout_for(
                    &node(
                        Some(OLD),
                        Some(upg(
                            1,
                            NodeUpgradeState::RolledBack,
                            Some(NodeUpgradeReason::CrashLoop)
                        ))
                    ),
                    Some(&rel(3, "v0.9.0"))
                )
                .unwrap()
            ),
            "behind"
        );
        assert_eq!(
            rollout_text(
                &rollout_for(
                    &node(Some(OLD), Some(upg(1, NodeUpgradeState::RolledBack, None))),
                    Some(&r1)
                )
                .unwrap()
            ),
            "behind"
        );
    }
}

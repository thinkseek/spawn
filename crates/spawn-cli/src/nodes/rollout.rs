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

    const TARGET_SHA: &str = "0123456789abcdef0123456789abcdef01234567";
    const OLD_SHA: &str = "fedcba9876543210fedcba9876543210fedcba98";
    const SHORT_TARGET: &str = "0123456789ab";

    fn release(seq: i64, tag: &str, build_sha: &str) -> NodeRelease {
        NodeRelease {
            seq,
            tag: tag.to_string(),
            build_sha: build_sha.to_string(),
            assets: BTreeMap::from([(
                "linux/amd64".to_string(),
                format!("sha256:{}", "a".repeat(64)),
            )]),
            updated_at_ms: 1_796_233_000_000,
        }
    }

    /// A minimal v1 node built through the same serde projection the store
    /// returns. Every field without `#[serde(default)]` is supplied here;
    /// telemetry (`build_sha`, `upgrade`, ...) is layered on per case.
    fn node(build_sha: Option<&str>, upgrade: Option<NodeUpgrade>) -> NodeV1 {
        let mut raw = json!({
            "name": "n1",
            "node_id": Value::Null,
            "cell_id": "c0",
            "status": "pending",
            "drained": false,
            "degraded": false,
            "lost_recorded": false,
            "host_fault_strikes": 0,
            "boot_id": Value::Null,
            "beat_seq": 1,
            "last_beat_ms": 1_796_233_000_000_i64,
            "spec_sha256": Value::Null,
            "spec": Value::Null,
            "warm_bases": [],
        });
        if let Some(sha) = build_sha {
            raw["build_sha"] = json!(sha);
        }
        if let Some(upgrade) = upgrade {
            raw["upgrade"] = serde_json::to_value(upgrade).unwrap();
        }
        serde_json::from_value(raw).expect("a valid NodeV1 projection")
    }

    fn upgrade(
        seq: u64,
        state: NodeUpgradeState,
        reason: Option<NodeUpgradeReason>,
    ) -> NodeUpgrade {
        NodeUpgrade {
            seq,
            state,
            build_sha: TARGET_SHA.to_string(),
            reason,
        }
    }

    use std::collections::BTreeMap;

    #[test]
    fn build_matches_mirrors_the_sql_prefix_rule() {
        assert!(build_matches(TARGET_SHA, TARGET_SHA));
        // Short reported against full target (the common node case).
        assert!(build_matches(SHORT_TARGET, TARGET_SHA));
        // Full reported against a short target (ledger holds a short sha).
        assert!(build_matches(TARGET_SHA, SHORT_TARGET));
        // A 7-char prefix is the minimum accepted length.
        assert!(build_matches("0123456", TARGET_SHA));
        assert!(!build_matches(OLD_SHA, TARGET_SHA));
        assert!(!build_matches("012345", TARGET_SHA)); // too short
        assert!(!build_matches(&"g".repeat(40), TARGET_SHA)); // non-hex
        assert!(!build_matches("0123456789ABCDEF", TARGET_SHA)); // uppercase
        assert!(!build_matches("", TARGET_SHA));
    }

    #[test]
    fn no_active_release_means_no_rollout() {
        assert!(rollout_for(&node(Some(TARGET_SHA), None), None).is_none());
    }

    #[test]
    fn matching_build_is_current_and_different_build_is_behind() {
        let rel = release(1, "v0.7.0", TARGET_SHA);
        let current = rollout_for(&node(Some(SHORT_TARGET), None), Some(&rel)).unwrap();
        assert_eq!(
            current,
            Rollout::Current {
                tag: "v0.7.0".into()
            }
        );
        assert_eq!(rollout_text(&current), "current");
        assert_eq!(rollout_json(Some(&current))["state"], "current");
        assert_eq!(rollout_json(Some(&current))["tag"], "v0.7.0");

        let behind = rollout_for(&node(Some(OLD_SHA), None), Some(&rel)).unwrap();
        assert_eq!(
            behind,
            Rollout::Behind {
                tag: "v0.7.0".into()
            }
        );
        assert_eq!(rollout_text(&behind), "behind");
        assert_eq!(rollout_json(Some(&behind))["state"], "behind");

        // An old daemon with no build SHA at all is behind, not current.
        let unknown = rollout_for(&node(None, None), Some(&rel)).unwrap();
        assert_eq!(
            unknown,
            Rollout::Behind {
                tag: "v0.7.0".into()
            }
        );
        assert_eq!(rollout_json(None), Value::Null);
    }

    #[test]
    fn an_active_seq_upgrading_block_renders_upgrading_to_tag() {
        let rel = release(7, "v0.8.0", TARGET_SHA);
        let n = node(
            Some(OLD_SHA),
            Some(upgrade(7, NodeUpgradeState::Upgrading, None)),
        );
        let rollout = rollout_for(&n, Some(&rel)).unwrap();
        assert_eq!(
            rollout,
            Rollout::Upgrading {
                seq: 7,
                tag: Some("v0.8.0".into()),
                build_sha: TARGET_SHA.into(),
            }
        );
        assert_eq!(rollout_text(&rollout), "upgrading to v0.8.0");
        let json = rollout_json(Some(&rollout));
        assert_eq!(json["state"], "upgrading");
        assert_eq!(json["seq"], 7);
        assert_eq!(json["tag"], "v0.8.0");
        assert_eq!(json["text"], "upgrading to v0.8.0");
    }

    #[test]
    fn a_stale_seq_upgrading_block_falls_back_to_the_short_sha_name() {
        // Active release is seq 9; the node is still upgrading seq 4 from
        // an earlier publish.
        let rel = release(9, "v0.9.0", TARGET_SHA);
        let n = node(
            Some(OLD_SHA),
            Some(upgrade(4, NodeUpgradeState::Upgrading, None)),
        );
        let rollout = rollout_for(&n, Some(&rel)).unwrap();
        assert_eq!(
            rollout,
            Rollout::Upgrading {
                seq: 4,
                tag: None,
                build_sha: TARGET_SHA.into(),
            }
        );
        assert_eq!(rollout_text(&rollout), "upgrading to 0123456789ab");
    }

    #[test]
    fn rolled_back_for_the_active_seq_renders_the_exact_reason_texts() {
        let rel = release(2, "v0.7.1", TARGET_SHA);
        let expected = [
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
        ];
        for (reason, text) in expected {
            let n = node(
                Some(OLD_SHA),
                Some(upgrade(2, NodeUpgradeState::RolledBack, Some(reason))),
            );
            let rollout = rollout_for(&n, Some(&rel)).unwrap();
            assert_eq!(
                rollout,
                Rollout::RolledBack {
                    seq: 2,
                    tag: "v0.7.1".into(),
                    build_sha: TARGET_SHA.into(),
                    reason,
                }
            );
            assert_eq!(rollout_text(&rollout), text);
            let json = rollout_json(Some(&rollout));
            assert_eq!(json["state"], "rolled_back");
            assert_eq!(json["reason"], reason.as_wire());
            assert_eq!(json["reason_text"], reason.human());
            assert_eq!(json["text"], text);
        }
    }

    #[test]
    fn a_stale_rolled_back_block_does_not_halt_the_current_view() {
        // The rollback was for seq 1; the active release is seq 3 with a
        // build the node still lacks -> behind.
        let rel = release(3, "v0.9.0", TARGET_SHA);
        let n = node(
            Some(OLD_SHA),
            Some(upgrade(
                1,
                NodeUpgradeState::RolledBack,
                Some(NodeUpgradeReason::CrashLoop),
            )),
        );
        let rollout = rollout_for(&n, Some(&rel)).unwrap();
        assert_eq!(
            rollout,
            Rollout::Behind {
                tag: "v0.9.0".into()
            }
        );
        assert_eq!(rollout_text(&rollout), "behind");
    }

    #[test]
    fn a_rolled_back_block_without_reason_falls_through_to_build_state() {
        let rel = release(1, "v0.7.0", TARGET_SHA);
        let n = node(
            Some(OLD_SHA),
            Some(upgrade(1, NodeUpgradeState::RolledBack, None)),
        );
        let rollout = rollout_for(&n, Some(&rel)).unwrap();
        assert_eq!(
            rollout,
            Rollout::Behind {
                tag: "v0.7.0".into()
            }
        );
    }
}

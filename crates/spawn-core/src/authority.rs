//! Execution authority is scoped to one execution. Every driver identifies
//! the holder, its incarnation and its grant, on the same clock as the vouch.

use serde::{Deserialize, Serialize};

/// A node and one incarnation of its execution service.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeAuthority {
    /// Stable node identity, independent of deployment location.
    pub node_id: String,
    /// Changes on restart, even when the node keeps its name.
    pub boot_id: String,
}

impl NodeAuthority {
    /// Reject missing or ambiguous identities without assuming an ID format.
    pub fn is_valid(&self) -> bool {
        [&self.node_id, &self.boot_id]
            .into_iter()
            .all(|id| !id.is_empty() && !id.chars().any(|c| c.is_control() || c.is_whitespace()))
    }
}

/// The exact grant a report must name within its execution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FencingToken {
    /// The grant holder.
    #[serde(flatten)]
    pub holder: NodeAuthority,
    /// Generation assigned by the authority store.
    pub lease_epoch: u64,
}

/// Compare node first, then incarnation, then generation. An unissued
/// future generation is just as invalid as a superseded one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum FencingVerdict {
    /// The report names the current grant.
    Accepted {},
    /// The report names another grant.
    StaleEpoch {
        /// Current generation.
        current_epoch: u64,
        /// Claimed generation.
        reported_epoch: u64,
    },
    /// The node has restarted.
    StaleBoot {
        /// Current incarnation.
        current_boot_id: String,
        /// Claimed incarnation.
        reported_boot_id: String,
    },
    /// A different node holds the grant.
    NodeMismatch {
        /// Current holder.
        holder_node_id: String,
        /// Claimed holder.
        reported_node_id: String,
    },
}

impl FencingToken {
    /// Judge a report against this grant, failing closed on malformed IDs.
    pub fn verdict(&self, reported: &Self) -> FencingVerdict {
        let current = &self.holder;
        let claim = &reported.holder;
        if current.node_id != claim.node_id || !current.is_valid() {
            FencingVerdict::NodeMismatch {
                holder_node_id: current.node_id.clone(),
                reported_node_id: claim.node_id.clone(),
            }
        } else if current.boot_id != claim.boot_id {
            FencingVerdict::StaleBoot {
                current_boot_id: current.boot_id.clone(),
                reported_boot_id: claim.boot_id.clone(),
            }
        } else if self.lease_epoch != reported.lease_epoch {
            FencingVerdict::StaleEpoch {
                current_epoch: self.lease_epoch,
                reported_epoch: reported.lease_epoch,
            }
        } else {
            FencingVerdict::Accepted {}
        }
    }
}

/// The source of the evidence. Runtime policy is independent of this tag.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "driver", rename_all = "snake_case")]
pub enum ExecutionDriver {
    /// Bridge engine check under a live worker lock.
    HerdrLocal {},
    /// Sandbox heartbeat under a live node grant.
    RemoteSandbox {},
}

/// An execution's active grant together with the driver that backs it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutionAuthority {
    /// Grant held by the node incarnation.
    #[serde(flatten)]
    pub token: FencingToken,
    /// Evidence source for this grant.
    #[serde(flatten)]
    pub driver: ExecutionDriver,
}

/// A driver's evidence, with an exclusive expiry on the store's clock.
/// A driver withdraws evidence immediately when the holder loses its lock.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutionVouch {
    /// Grant for which the evidence was collected.
    pub authority: FencingToken,
    /// Evidence source.
    #[serde(flatten)]
    pub driver: ExecutionDriver,
    /// Time of the last check, when known.
    pub vouched_at_ms: Option<i64>,
    /// First instant the evidence no longer vouches for execution.
    pub expires_at_ms: i64,
}

/// Whether the evidence still vouches for the execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum VouchFreshness {
    /// The execution can be reached.
    Fresh {},
    /// The execution is no longer vouched for.
    Expired {},
}

impl ExecutionVouch {
    /// The grant and driver named by this vouch.
    pub fn execution_authority(&self) -> ExecutionAuthority {
        ExecutionAuthority {
            token: self.authority.clone(),
            driver: self.driver,
        }
    }

    /// Evaluate at the instant of the read, without consulting a host clock.
    pub fn freshness(&self, now_ms: i64) -> VouchFreshness {
        if self.authority.holder.is_valid() && now_ms < self.expires_at_ms {
            VouchFreshness::Fresh {}
        } else {
            VouchFreshness::Expired {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn grant(node: &str, boot: &str, lease_epoch: u64) -> FencingToken {
        FencingToken {
            holder: NodeAuthority {
                node_id: node.into(),
                boot_id: boot.into(),
            },
            lease_epoch,
        }
    }

    #[test]
    fn only_the_issued_grant_can_report() {
        let current = grant("n252", "b", 4);
        assert_eq!(current.verdict(&current), FencingVerdict::Accepted {});
        for reported_epoch in [3, 5] {
            assert_eq!(
                current.verdict(&grant("n252", "b", reported_epoch)),
                FencingVerdict::StaleEpoch {
                    current_epoch: 4,
                    reported_epoch
                }
            );
        }
        assert!(matches!(
            current.verdict(&grant("n252", "a", 3)),
            FencingVerdict::StaleBoot { .. }
        ));
        assert!(matches!(
            current.verdict(&grant("orb", "a", 3)),
            FencingVerdict::NodeMismatch { .. }
        ));
        for invalid in ["", " ", "bad\nnode"] {
            let token = grant(invalid, "b", 4);
            assert_ne!(token.verdict(&token), FencingVerdict::Accepted {});
            assert!(!grant("orb", invalid, 4).holder.is_valid());
        }
    }

    #[test]
    fn drivers_share_wire_identity_and_exclusive_expiry() {
        for driver in ["herdr_local", "remote_sandbox"] {
            let wire = json!({
                "driver": driver,
                "authority": {"node_id":"n199", "boot_id":"b", "lease_epoch":4},
                "vouched_at_ms":null, "expires_at_ms":42
            });
            let vouch: ExecutionVouch = serde_json::from_value(wire.clone()).unwrap();
            assert_eq!(json!(vouch), wire);
            let authority_wire = json!({
                "node_id": "n199",
                "boot_id": "b",
                "lease_epoch": 4,
                "driver": driver
            });
            let authority = vouch.execution_authority();
            assert_eq!(json!(authority), authority_wire);
            assert_eq!(
                serde_json::from_value::<ExecutionAuthority>(authority_wire).unwrap(),
                authority
            );
            assert_eq!(vouch.freshness(41), VouchFreshness::Fresh {});
            assert_eq!(vouch.freshness(42), VouchFreshness::Expired {});
            assert_eq!(vouch.freshness(43), VouchFreshness::Expired {});
        }
    }
}

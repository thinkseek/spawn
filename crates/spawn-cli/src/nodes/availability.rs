//! Whether a node is expected online around the clock (issue #622).
//!
//! A server (`orb`, `n252`) is always on; a workstation or laptop that
//! sleeps with its lid closed is intermittent. A `spawn-node` v1 node says
//! it is intermittent with the spec label [`INTERMITTENT_LABEL`] (its
//! registration descriptor, set in its config's `labels`); a legacy P1 node
//! with `"always_on": false` in its join record. Every other node, older
//! ones included, is always on.
//!
//! The class is read, never recorded, and changes no scheduling: it only
//! decides whether a lost node pins the cluster's health (Home's
//! `node_offline`). The API says it as `always_on` (`/api/nodes`,
//! `/api/hardware`, `/api/home` `cluster.nodes[]`).

use serde_json::Value;

/// The spec label of an intermittent `spawn-node` v1 node.
pub(crate) const INTERMITTENT_LABEL: &str = "availability:intermittent";

/// Whether a node is expected online around the clock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NodeAvailability {
    /// A server: its loss is an outage.
    AlwaysOn,
    /// A machine that sleeps: its loss is expected while an always-on
    /// node is live.
    Intermittent,
}

impl NodeAvailability {
    /// A v1 node's, from its spec labels.
    pub(crate) fn from_labels<'a>(labels: impl IntoIterator<Item = &'a str>) -> Self {
        if labels
            .into_iter()
            .any(|label| label.trim() == INTERMITTENT_LABEL)
        {
            Self::Intermittent
        } else {
            Self::AlwaysOn
        }
    }

    /// An `/api/nodes` entry's, by its `always_on`: only `false` is
    /// intermittent (absent or malformed is always on).
    pub(crate) fn of_node(node: &Value) -> Self {
        if node.get("always_on") == Some(&Value::Bool(false)) {
            Self::Intermittent
        } else {
            Self::AlwaysOn
        }
    }

    /// As the API says it (`always_on`).
    pub(crate) const fn always_on(self) -> bool {
        matches!(self, Self::AlwaysOn)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_the_intermittent_label_makes_a_v1_node_intermittent() {
        assert_eq!(
            NodeAvailability::from_labels(["linux", "x86_64"]),
            NodeAvailability::AlwaysOn
        );
        assert_eq!(
            NodeAvailability::from_labels(["darwin", " availability:intermittent "]),
            NodeAvailability::Intermittent
        );
        // A near miss is not the label.
        assert_eq!(
            NodeAvailability::from_labels(["availability:intermittently", "intermittent"]),
            NodeAvailability::AlwaysOn
        );
        assert_eq!(
            NodeAvailability::from_labels(std::iter::empty()),
            NodeAvailability::AlwaysOn
        );
    }

    #[test]
    fn only_always_on_false_makes_a_listed_node_intermittent() {
        assert!(!NodeAvailability::of_node(&json!({"always_on": false})).always_on());
        assert!(NodeAvailability::of_node(&json!({"always_on": true})).always_on());
        assert!(NodeAvailability::of_node(&json!({})).always_on());
        assert!(NodeAvailability::of_node(&json!({"always_on": "false"})).always_on());
        assert!(NodeAvailability::of_node(&json!({"always_on": 0})).always_on());
    }
}

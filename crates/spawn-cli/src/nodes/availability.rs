//! Node availability classification (`availability:intermittent` vs always-on).

use serde_json::Value;

pub(crate) const INTERMITTENT_LABEL: &str = "availability:intermittent";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NodeAvailability {
    AlwaysOn,
    Intermittent,
}

impl NodeAvailability {
    pub(crate) fn from_labels<'a>(labels: impl IntoIterator<Item = &'a str>) -> Self {
        if labels.into_iter().any(|l| l.trim() == INTERMITTENT_LABEL) {
            Self::Intermittent
        } else {
            Self::AlwaysOn
        }
    }

    pub(crate) fn of_node(node: &Value) -> Self {
        if node.get("always_on") == Some(&Value::Bool(false)) {
            Self::Intermittent
        } else {
            Self::AlwaysOn
        }
    }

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

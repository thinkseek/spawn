//! Deterministic ASCII tree of one coordination DAG.
//!
//! Pure values only. The caller hands in a plan and the outcomes it already
//! knows; nothing here touches a filesystem, a clock, a network or another
//! spawn crate. Children of one parent always print in lexicographic id order,
//! so two plans with the same nodes print the same tree whatever order the
//! plan stored them in.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;

use super::types::{DagPlan, NodeOutcome, NodeSpec};

/// One line's status word and attempt count. A node the outcomes map does not
/// name is pending and has spent nothing.
fn status_of(outcomes: &BTreeMap<String, NodeOutcome>, id: &str) -> (&'static str, u32) {
    match outcomes.get(id) {
        Some(outcome) => (outcome.status_name(), outcome.attempts()),
        None => ("pending", 0),
    }
}

/// `node` and its descendants, one line each, under the prefix its parent
/// already printed. `visited` stops a cyclic parent link from walking forever.
fn write_branch<'a>(
    out: &mut String,
    node: &'a NodeSpec,
    outcomes: &BTreeMap<String, NodeOutcome>,
    children: &BTreeMap<&str, Vec<&'a NodeSpec>>,
    prefix: &str,
    child_prefix: &str,
    visited: &mut BTreeSet<&'a str>,
) {
    if !visited.insert(node.id.as_str()) {
        return;
    }
    let (status, attempts) = status_of(outcomes, &node.id);
    let _ = writeln!(
        out,
        "{prefix}{} layer={} status={status} attempts={attempts}",
        node.id, node.layer
    );
    let kids = children
        .get(node.id.as_str())
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let last = kids.len().saturating_sub(1);
    for (index, child) in kids.iter().enumerate() {
        let (branch, next) = if index == last {
            ("└─ ", "   ")
        } else {
            ("├─ ", "│  ")
        };
        write_branch(
            out,
            child,
            outcomes,
            children,
            &format!("{child_prefix}{branch}"),
            &format!("{child_prefix}{next}"),
            visited,
        );
    }
}

/// The plan as a deterministic ASCII tree.
///
/// Roots (`parent` absent) print first, in lexicographic id order, and each
/// parent's children follow in the same order. A line is
/// `id layer=<layer> status=<status> attempts=<attempts>`. A node with no
/// outcome entry prints `status=pending` and `attempts=0`. A parent link that
/// returns to a node already printed is skipped, so a cycle still terminates.
pub fn render_dag_tree(plan: &DagPlan, outcomes: &BTreeMap<String, NodeOutcome>) -> String {
    let mut children: BTreeMap<&str, Vec<&NodeSpec>> = BTreeMap::new();
    for node in &plan.nodes {
        if let Some(parent) = node.parent.as_deref() {
            children.entry(parent).or_default().push(node);
        }
    }
    for siblings in children.values_mut() {
        siblings.sort_by(|left, right| left.id.cmp(&right.id));
    }
    let mut roots: Vec<&NodeSpec> = plan
        .nodes
        .iter()
        .filter(|node| node.parent.is_none())
        .collect();
    roots.sort_by(|left, right| left.id.cmp(&right.id));
    let mut out = String::new();
    let mut visited = BTreeSet::new();
    for root in roots {
        write_branch(&mut out, root, outcomes, &children, "", "", &mut visited);
    }
    out
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::super::types::{DagBudget, DagPlan, NodeKind, NodeOutcome, NodeSpec};
    use super::render_dag_tree;
    use crate::id::CommitId;

    fn node(id: &str, parent: Option<&str>, layer: u32) -> NodeSpec {
        NodeSpec {
            id: id.to_owned(),
            parent: parent.map(str::to_owned),
            layer,
            kind: NodeKind::LeafUnit,
            depends_on: Vec::new(),
            leases: Vec::new(),
            base_commit: CommitId::new("abc").expect("commit"),
        }
    }

    fn plan(nodes: Vec<NodeSpec>) -> DagPlan {
        DagPlan {
            schema_version: "spawn-dag-v1".to_owned(),
            plan_id: "plan-1".to_owned(),
            root_base: CommitId::new("abc").expect("commit"),
            budget: DagBudget {
                max_depth: 7,
                max_fanout: 64,
                max_nodes: 256,
                max_rework: 8,
            },
            nodes,
        }
    }

    #[test]
    fn shuffled_children_print_in_lexicographic_order() {
        let stored = plan(vec![
            node("root", None, 1),
            node("m", Some("root"), 2),
            node("a", Some("root"), 2),
            node("z", Some("a"), 3),
            node("b", Some("a"), 3),
        ]);
        let rendered = render_dag_tree(&stored, &BTreeMap::new());
        assert_eq!(
            rendered,
            "\
root layer=1 status=pending attempts=0
├─ a layer=2 status=pending attempts=0
│  ├─ b layer=3 status=pending attempts=0
│  └─ z layer=3 status=pending attempts=0
└─ m layer=2 status=pending attempts=0
"
        );
    }

    #[test]
    fn mixed_statuses_and_a_missing_outcome_default_to_pending() {
        let stored = plan(vec![
            node("root", None, 1),
            node("run", Some("root"), 2),
            node("gap", Some("root"), 2),
        ]);
        let mut outcomes = BTreeMap::new();
        outcomes.insert(
            "root".to_owned(),
            NodeOutcome::Escalated {
                attempts_used: 3,
                reason: "stuck".to_owned(),
            },
        );
        outcomes.insert(
            "run".to_owned(),
            NodeOutcome::Running {
                attempt: 1,
                worker: "w".to_owned(),
            },
        );
        let rendered = render_dag_tree(&stored, &outcomes);
        assert!(rendered.contains("root layer=1 status=escalated attempts=3\n"));
        assert!(rendered.contains("├─ gap layer=2 status=pending attempts=0\n"));
        assert!(rendered.contains("└─ run layer=2 status=running attempts=1\n"));
    }

    #[test]
    fn a_cycle_stops_at_the_node_already_printed() {
        let stored = plan(vec![
            node("root", None, 1),
            node("a", Some("root"), 2),
            node("root", Some("a"), 3),
        ]);
        let rendered = render_dag_tree(&stored, &BTreeMap::new());
        assert_eq!(
            rendered,
            "\
root layer=1 status=pending attempts=0
└─ a layer=2 status=pending attempts=0
"
        );
    }
}

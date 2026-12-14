//! Pure in-memory check that a [`DagPlan`] is one rooted DAG of its declared
//! layers, inside its budget, with a deterministic topological order.
//!
//! No filesystem, clock, network or process: the plan arrives already parsed,
//! and every refusal is a [`DagError`].

use std::collections::{BTreeMap, BTreeSet};

use super::types::{
    DAG_ID_CAP, DAG_SCHEMA_VERSION, DagError, DagPlan, NodeKind, NodeSpec, check_ascii_token,
    validate_commit_id,
};

/// Every node this one must follow: its parent, if it has one, and every entry
/// of `depends_on`.
pub fn node_dependencies(node: &NodeSpec) -> BTreeSet<String> {
    let mut dependencies = BTreeSet::new();
    if let Some(parent) = &node.parent {
        dependencies.insert(parent.clone());
    }
    dependencies.extend(node.depends_on.iter().cloned());
    dependencies
}

fn invalid(reason: impl Into<String>) -> DagError {
    DagError::InvalidTopology {
        reason: reason.into(),
    }
}

fn index_nodes(plan: &DagPlan) -> Result<BTreeMap<&str, &NodeSpec>, DagError> {
    let mut by_id = BTreeMap::new();
    for node in &plan.nodes {
        check_ascii_token("node id", &node.id, DAG_ID_CAP)?;
        validate_commit_id("base_commit", &node.base_commit)?;
        for lease in &node.leases {
            lease.to_file_lock_lease()?;
        }
        if by_id.insert(node.id.as_str(), node).is_some() {
            return Err(DagError::DuplicateNode {
                node_id: node.id.clone(),
            });
        }
    }
    Ok(by_id)
}

/// The one root: no parent, layer 0, a contract root, on the plan's base.
fn check_root<'a>(
    plan: &'a DagPlan,
    by_id: &BTreeMap<&str, &'a NodeSpec>,
) -> Result<&'a NodeSpec, DagError> {
    let mut roots = by_id.values().filter(|node| node.parent.is_none());
    let Some(root) = roots.next() else {
        return Err(invalid("plan has no root"));
    };
    if roots.next().is_some() {
        return Err(invalid("plan has more than one root"));
    }
    if root.layer != 0 {
        return Err(invalid(format!(
            "root {} is layer {}, not 0",
            root.id, root.layer
        )));
    }
    if root.kind != NodeKind::ContractRoot {
        return Err(invalid(format!("root {} is not a contract root", root.id)));
    }
    if root.base_commit != plan.root_base {
        return Err(invalid(format!("root {} is not on the plan base", root.id)));
    }
    Ok(*root)
}

/// Parent edge, layer and depth of one non-root node.
fn check_child(
    plan: &DagPlan,
    node: &NodeSpec,
    by_id: &BTreeMap<&str, &NodeSpec>,
) -> Result<(), DagError> {
    let parent_id = node.parent.as_deref().expect("caller passes a non-root");
    if parent_id == node.id {
        return Err(DagError::CycleDetected {
            node_id: node.id.clone(),
        });
    }
    let Some(parent) = by_id.get(parent_id) else {
        return Err(invalid(format!(
            "node {} names missing parent {parent_id}",
            node.id
        )));
    };
    if node.layer != parent.layer + 1 {
        return Err(invalid(format!(
            "node {} is layer {}, not one past parent {}",
            node.id, node.layer, parent.id
        )));
    }
    if node.layer > plan.budget.max_depth {
        return Err(DagError::BudgetExceeded {
            what: "depth",
            actual: usize::try_from(node.layer).unwrap_or(usize::MAX),
            limit: usize::try_from(plan.budget.max_depth).unwrap_or(usize::MAX),
        });
    }
    Ok(())
}

/// No parent has more direct children than `max_fanout`.
fn check_fanout(plan: &DagPlan) -> Result<(), DagError> {
    let mut children: BTreeMap<&str, usize> = BTreeMap::new();
    for node in &plan.nodes {
        if let Some(parent) = node.parent.as_deref() {
            *children.entry(parent).or_insert(0) += 1;
        }
    }
    for count in children.values() {
        if *count > plan.budget.max_fanout {
            return Err(DagError::BudgetExceeded {
                what: "fanout",
                actual: *count,
                limit: plan.budget.max_fanout,
            });
        }
    }
    Ok(())
}

/// Every `depends_on` names another node of this plan.
fn check_dependencies(node: &NodeSpec, by_id: &BTreeMap<&str, &NodeSpec>) -> Result<(), DagError> {
    for dependency in &node.depends_on {
        if dependency == &node.id {
            return Err(DagError::CycleDetected {
                node_id: node.id.clone(),
            });
        }
        if !by_id.contains_key(dependency.as_str()) {
            return Err(DagError::UnknownNode {
                node_id: dependency.clone(),
            });
        }
    }
    Ok(())
}

/// Edges a node blocks on: its parent, then each dependency, both pointing at it.
fn incoming(node: &NodeSpec, by_id: &BTreeMap<&str, &NodeSpec>) -> BTreeSet<String> {
    let mut edges = BTreeSet::new();
    if let Some(parent) = &node.parent
        && by_id.contains_key(parent.as_str())
    {
        edges.insert(parent.clone());
    }
    for dependency in &node.depends_on {
        if by_id.contains_key(dependency.as_str()) {
            edges.insert(dependency.clone());
        }
    }
    edges
}

/// Kahn over parent and dependency edges, ties broken by ascending node id.
fn topological_order(
    plan: &DagPlan,
    by_id: &BTreeMap<&str, &NodeSpec>,
) -> Result<Vec<String>, DagError> {
    let mut indegree: BTreeMap<String, usize> = BTreeMap::new();
    let mut children: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for node in &plan.nodes {
        indegree.insert(node.id.clone(), 0);
    }
    for node in &plan.nodes {
        for predecessor in incoming(node, by_id) {
            *indegree.get_mut(&node.id).expect("node indexed") += 1;
            children
                .entry(predecessor)
                .or_default()
                .insert(node.id.clone());
        }
    }
    let mut ready: BTreeSet<String> = indegree
        .iter()
        .filter(|(_, degree)| **degree == 0)
        .map(|(id, _)| id.clone())
        .collect();
    let mut order = Vec::with_capacity(plan.nodes.len());
    while let Some(id) = ready.pop_first() {
        order.push(id.clone());
        for child in children.get(&id).into_iter().flatten() {
            let degree = indegree.get_mut(child).expect("child indexed");
            *degree -= 1;
            if *degree == 0 {
                ready.insert(child.clone());
            }
        }
    }
    if order.len() < plan.nodes.len() {
        let node_id = indegree
            .iter()
            .find(|(_, degree)| **degree > 0)
            .map(|(id, _)| id.clone())
            .expect("a node remains when the order is short");
        return Err(DagError::CycleDetected { node_id });
    }
    Ok(order)
}

/// Whether `plan` is one rooted DAG of its declared layers, inside its budget.
///
/// On success the node ids are in a topological order of parent and dependency
/// edges together, ties broken by ascending id.
pub fn validate_plan_topology(plan: &DagPlan) -> Result<Vec<String>, DagError> {
    if plan.schema_version != DAG_SCHEMA_VERSION {
        return Err(DagError::InvalidInput {
            what: "schema_version",
            reason: format!("expected {DAG_SCHEMA_VERSION}"),
        });
    }
    check_ascii_token("plan_id", &plan.plan_id, DAG_ID_CAP)?;
    validate_commit_id("root_base", &plan.root_base)?;
    plan.budget.validate()?;
    if plan.nodes.is_empty() {
        return Err(DagError::InvalidInput {
            what: "nodes",
            reason: "plan has no nodes".to_owned(),
        });
    }
    if plan.nodes.len() > plan.budget.max_nodes {
        return Err(DagError::BudgetExceeded {
            what: "nodes",
            actual: plan.nodes.len(),
            limit: plan.budget.max_nodes,
        });
    }
    let by_id = index_nodes(plan)?;
    check_root(plan, &by_id)?;
    for node in &plan.nodes {
        if node.parent.is_some() {
            check_child(plan, node, &by_id)?;
        }
        check_dependencies(node, &by_id)?;
    }
    check_fanout(plan)?;
    topological_order(plan, &by_id)
}

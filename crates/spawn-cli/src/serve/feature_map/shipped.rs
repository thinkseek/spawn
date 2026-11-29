//! Whether a deploy ships a mission's source ([`shipped_by_deploy`]).

use std::collections::BTreeSet;

use serde_json::{Value, json};

/// The source path ending a deploy ships when the deployed missions are
/// not read (a mission row without `shipped_by_deploy`): the one
/// deploy/on-landing.sh deploys, as the store's `UNDEPLOYED_MISSIONS` names
/// it. Anything else (a broader suffix, `.../spawn.git.bak`, a bare
/// `spawn.git`) is another source.
const DEPLOYED_SOURCE_SUFFIX: &str = "/missions/spawn.git";

/// Whether a deploy ships the mission's source. The store's own answer
/// when the row carries it ([`with_deployed`], from the scorecard's
/// `UNDEPLOYED_MISSIONS` predicate, so a mission is never "deployed" here
/// that the scorecard counts as undeployed); else the same predicate over
/// the row's `sources` ([`DEPLOYED_SOURCE_SUFFIX`]).
pub(super) fn shipped_by_deploy(mission: &Value) -> bool {
    if let Some(known) = mission["shipped_by_deploy"].as_bool() {
        return known;
    }
    mission["sources"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .any(|source| source.ends_with(DEPLOYED_SOURCE_SUFFIX))
}

/// Mark each mission row with `shipped_by_deploy` from the store's
/// undeployed missions (`undeployed`, a JSON array of ids): a mission with
/// at least one source that is not among them is shipped by a deploy; one
/// with no source ships nothing known.
pub(super) fn with_deployed(missions: &mut [Value], undeployed: &Value) {
    let undeployed: BTreeSet<i64> = undeployed
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_i64)
        .collect();
    for mission in missions {
        let sourced = mission["sources"]
            .as_array()
            .is_some_and(|sources| !sources.is_empty());
        let shipped = sourced
            && mission["id"]
                .as_i64()
                .is_some_and(|id| !undeployed.contains(&id));
        if let Some(fields) = mission.as_object_mut() {
            fields.insert("shipped_by_deploy".to_string(), json!(shipped));
        }
    }
}

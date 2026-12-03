//! `spawn project up --source <S> [--gate <G>] [--placement local|remote]`
//! (Phase 3): one objective mission and one resident per FeatureMap domain
//! of a source, from the source's own feature registry.
//!
//! The registry is read at the source's `main`, from its mirror under the
//! workspace root (`docs/feature-map/registry.json`, through
//! [`crate::sources::main_blob`]), never from a checkout on this host. For
//! each `domain` node, in the registry's order:
//!
//! - a resident named `<project>_<domain>` ([`resident_name`]: always
//!   `^[a-z][a-z0-9_]{0,30}$`, as `mission_residents.name` requires), proposed
//!   and approved as the owner once, here (never per pass);
//! - an objective mission on the source (`accept = gate`, the `--gate`
//!   directory) whose backlog is the source's `rsi/backlog/<domain>/` at main
//!   ([`super::BacklogAt::Mirror`]), its resident that one, and its
//!   `placement` as given (`local` unless `--placement remote`,
//!   [`crate::supervise::Placement`]);
//! - while main holds no backlog there, the resident's first task: the
//!   planner objective ([`PLANNER`]), whose brief carries the domain's
//!   capabilities as a deterministic skeleton ([`plan`]: ids in the
//!   registry's order, `after` from the `depends_on` edges inside the
//!   domain, each capability's files as the paths its work may touch) to
//!   write and land through the gate as `rsi/backlog/<domain>/*.json`.
//!
//! Running it again changes nothing that is already there: a resident
//! that exists is kept (a proposal is approved), a mission whose resident
//! is the domain's (or an unconfigured one with the domain's text on the
//! source) is kept, and a planner task in flight, or a backlog on main,
//! queues no other. Every check that can refuse runs before the first
//! write. Prints what it did as one JSON object.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde::Serialize;
use serde_json::{Value, json};
use spawn_core::feature_coverage::{FeatureKind, FeatureNode, FeatureRegistry, RelationKind};
use spawn_postgres::PostgresStore;

use crate::feature_inventory::DEFAULT_REGISTRY_REL;

/// `spawn project`'s usage.
pub(crate) const USAGE: &str = "usage: spawn project up --source <path|url> [--gate <dir>] \
                                [--placement local|remote] [--root <dir>]";

/// The objective number of a domain's planner task: no backlog objective
/// is numbered 0 (the planner numbers them from 1), so its landing closes
/// nothing a backlog holds.
pub(crate) const PLANNER: u32 = 0;

/// The longest resident name `mission_residents.name` takes.
const NAME_MAX: usize = 31;

/// Missions of the board read to find a domain's mission again.
const BOARD_LIMIT: i64 = 1000;

/// Where a domain's resident runs (`objectives.placement`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PlacementFlag {
    Local,
    Remote,
}

impl PlacementFlag {
    fn parse(text: Option<&str>) -> Result<Self, String> {
        match text {
            None | Some("local") => Ok(Self::Local),
            Some("remote") => Ok(Self::Remote),
            Some(other) => Err(format!("--placement is local or remote, not {other}")),
        }
    }

    const fn word(self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::Remote => "remote",
        }
    }
}

/// One objective of a domain's planned backlog.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct PlannedObjective {
    pub(crate) id: u32,
    /// The capability it advances.
    pub(crate) feature: String,
    pub(crate) title: String,
    pub(crate) summary: String,
    /// The objectives of this domain it comes after: its capability's
    /// `depends_on` targets inside the domain.
    pub(crate) after: Vec<u32>,
    /// The paths its work may touch: its capability's files (its leases).
    pub(crate) files: Vec<String>,
    /// Its capability's `depends_on` targets in other domains: another
    /// mission's work, never an `after` here (an id this backlog does not
    /// hold would wait for ever).
    pub(crate) depends_elsewhere: Vec<String>,
}

/// One FeatureMap domain, planned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DomainPlan {
    /// The domain node's id.
    pub(crate) id: String,
    pub(crate) title: String,
    /// Its resident's name ([`resident_name`]).
    pub(crate) resident: String,
    /// Its backlog: a directory of the source's main.
    pub(crate) backlog: String,
    pub(crate) objectives: Vec<PlannedObjective>,
}

/// `spawn project <verb> ...`.
pub(crate) fn command(rest: &[String]) -> Result<i32, String> {
    let Some((verb, tail)) = rest.split_first() else {
        return Err(USAGE.to_string());
    };
    if verb != "up" {
        return Err(format!("unknown verb {verb}\n{USAGE}"));
    }
    let flags = crate::Flags::parse(tail)?;
    let source = flags
        .get("source")
        .ok_or_else(|| format!("--source is required\n{USAGE}"))?;
    let placement = PlacementFlag::parse(flags.get("placement").as_deref())?;
    let gate = flags.get("gate");
    if let Some(gate) = &gate
        && !Path::new(gate).is_absolute()
    {
        return Err(format!("--gate is an absolute directory, not {gate}"));
    }
    let root = crate::config::workspace_root(&flags)
        .map(PathBuf::from)
        .ok_or_else(|| {
            format!("no workspace root: give --root or set SPAWN_WORKSPACE_ROOT\n{USAGE}")
        })?;
    let mirror = crate::sources::mission_mirror(&root, &source).map_err(String::from)?;
    crate::sources::refresh(&mirror, &source).map_err(String::from)?;
    let text = crate::sources::main_blob(&mirror, DEFAULT_REGISTRY_REL)?
        .ok_or_else(|| format!("{source}'s main holds no {DEFAULT_REGISTRY_REL}"))?;
    let registry: FeatureRegistry = serde_json::from_str(&text)
        .map_err(|error| format!("parse main:{DEFAULT_REGISTRY_REL}: {error}"))?;
    let project = project_name(&registry, &source);
    let plans = plan(&registry, &project)?;
    let store = crate::open_store()?;
    let report = up(
        &store,
        &Up {
            source: &source,
            gate: gate.as_deref(),
            placement,
            mirror: &mirror,
            project: &project,
        },
        &plans,
    )?;
    println!(
        "{}",
        serde_json::to_string_pretty(&report).map_err(|error| error.to_string())?
    );
    Ok(0)
}

/// What `project up` acts on, besides the plans.
struct Up<'a> {
    source: &'a str,
    gate: Option<&'a str>,
    placement: PlacementFlag,
    mirror: &'a Path,
    project: &'a str,
}

/// The project's name: the registry's `boundary.project_name`, else the
/// source's last path segment (without `.git`).
pub(crate) fn project_name(registry: &FeatureRegistry, source: &str) -> String {
    let named = registry.boundary.project_name.trim();
    if named.is_empty() {
        source
            .trim_end_matches('/')
            .trim_end_matches(".git")
            .rsplit(['/', ':'])
            .next()
            .unwrap_or_default()
            .to_string()
    } else {
        named.to_string()
    }
}

/// The resident of `domain` (a registry node id) of `project`:
/// `<project>_<domain>` without a leading `domain-`, lowercased, `-` (and
/// any other separator) as `_`, every other character dropped, starting
/// with a letter (`p` put first when it would not); longer than 31
/// characters, cut and ended with `_` and six hex digits of the whole
/// unshortened text's hash, so two long names that share their first
/// characters stay two. Always matches `^[a-z][a-z0-9_]{0,30}$`.
pub(crate) fn resident_name(project: &str, domain: &str) -> String {
    let domain = domain.strip_prefix("domain-").unwrap_or(domain);
    let whole = format!("{project}_{domain}");
    let mut name: String = whole
        .chars()
        .filter_map(|character| {
            let character = character.to_ascii_lowercase();
            if character.is_ascii_lowercase() || character.is_ascii_digit() || character == '_' {
                Some(character)
            } else if matches!(character, '-' | '.' | ' ' | '/') {
                Some('_')
            } else {
                None
            }
        })
        .collect();
    if !name.starts_with(|first: char| first.is_ascii_lowercase()) {
        name.insert(0, 'p');
    }
    if name.len() > NAME_MAX {
        let suffix = format!("_{:06x}", crate::sources::fnv(&whole) & 0x00ff_ffff);
        name.truncate(NAME_MAX - suffix.len());
        name.push_str(&suffix);
    }
    name
}

/// A domain's backlog directory in the source: `rsi/backlog/<domain>`,
/// the domain's id without a leading `domain-`.
pub(crate) fn backlog_dir(domain: &str) -> Result<String, String> {
    let short = domain.strip_prefix("domain-").unwrap_or(domain);
    super::mirror_directory(&format!("rsi/backlog/{short}"))
}

/// Every FeatureMap domain of `registry`, in its order, planned for
/// `project`. Refused: a registry with no domain, and two domains whose
/// residents would share a name.
pub(crate) fn plan(registry: &FeatureRegistry, project: &str) -> Result<Vec<DomainPlan>, String> {
    let nodes: BTreeMap<&str, &FeatureNode> = registry
        .features
        .iter()
        .map(|node| (node.id.as_str(), node))
        .collect();
    let mut plans: Vec<DomainPlan> = Vec::new();
    for domain in registry
        .features
        .iter()
        .filter(|node| node.kind == FeatureKind::Domain)
    {
        let resident = resident_name(project, &domain.id);
        if let Some(other) = plans.iter().find(|plan| plan.resident == resident) {
            return Err(format!(
                "domains {} and {} would share the resident {resident}: rename one",
                other.id, domain.id
            ));
        }
        let inside = members(&nodes, &registry.features, domain);
        plans.push(DomainPlan {
            id: domain.id.clone(),
            title: domain.title.clone(),
            resident,
            backlog: backlog_dir(&domain.id)?,
            objectives: objectives(&nodes, domain, &inside),
        });
    }
    if plans.is_empty() {
        return Err("the feature registry names no domain".to_string());
    }
    Ok(plans)
}

/// The nodes `domain` holds, in the registry's order: its descendants by
/// `parent` and by `contains`, at any depth, never another domain's (nor
/// another domain itself).
fn members<'a>(
    nodes: &BTreeMap<&str, &'a FeatureNode>,
    features: &'a [FeatureNode],
    domain: &FeatureNode,
) -> Vec<&'a FeatureNode> {
    let mut held: BTreeSet<&str> = BTreeSet::new();
    let mut queue: Vec<&str> = vec![domain.id.as_str()];
    while let Some(at) = queue.pop() {
        let contained = nodes.get(at).into_iter().flat_map(|node| {
            node.relations
                .iter()
                .filter(|relation| relation.kind == RelationKind::Contains)
                .map(|relation| relation.target.as_str())
        });
        let children = features
            .iter()
            .filter(|node| node.parent.as_deref() == Some(at))
            .map(|node| node.id.as_str());
        for child in contained.chain(children).collect::<Vec<_>>() {
            let other_domain = nodes
                .get(child)
                .is_none_or(|node| node.kind == FeatureKind::Domain);
            if child != domain.id && !other_domain && held.insert(child) {
                queue.push(child);
            }
        }
    }
    features
        .iter()
        .filter(|node| held.contains(node.id.as_str()))
        .collect()
}

/// A domain's planned objectives: one per member, numbered from 1 in the
/// registry's order (the domain itself when it holds none).
fn objectives(
    nodes: &BTreeMap<&str, &FeatureNode>,
    domain: &FeatureNode,
    members: &[&FeatureNode],
) -> Vec<PlannedObjective> {
    let planned: Vec<&FeatureNode> = if members.is_empty() {
        vec![domain]
    } else {
        members.to_vec()
    };
    let ids: BTreeMap<&str, u32> = planned
        .iter()
        .zip(1..)
        .map(|(node, id)| (node.id.as_str(), id))
        .collect();
    planned
        .iter()
        .map(|node| {
            let mut after = Vec::new();
            let mut elsewhere = Vec::new();
            for relation in node
                .relations
                .iter()
                .filter(|relation| relation.kind == RelationKind::DependsOn)
            {
                match ids.get(relation.target.as_str()) {
                    Some(id) => after.push(*id),
                    None if nodes.contains_key(relation.target.as_str()) => {
                        elsewhere.push(relation.target.clone());
                    }
                    None => {}
                }
            }
            after.sort_unstable();
            after.dedup();
            PlannedObjective {
                id: ids[node.id.as_str()],
                feature: node.id.clone(),
                title: node.title.clone(),
                summary: node.summary.clone(),
                after,
                files: node.files.clone(),
                depends_elsewhere: elsewhere,
            }
        })
        .collect()
}

/// The charter of a domain's resident.
fn charter(plan: &DomainPlan, project: &str) -> String {
    format!(
        "You are the resident of {project}'s FeatureMap domain `{}` ({}). You own its \
         objective mission: you plan the domain's capabilities into objectives in \
         `{}/` of the source (one JSON file each), and you land them through the gate, \
         one task at a time, keeping each capability's work inside its files.",
        plan.id, plan.title, plan.backlog
    )
}

/// The planner task's brief: the skeleton to write as the backlog.
pub(crate) fn planner_brief(plan: &DomainPlan) -> Result<String, String> {
    let skeleton =
        serde_json::to_string_pretty(&plan.objectives).map_err(|error| error.to_string())?;
    Ok(format!(
        "Objective {PLANNER}: plan the backlog of FeatureMap domain `{id}` ({title})\n\n\
         Write the domain's backlog as `{dir}/NNN.json`, one file per objective below \
         (NNN its id, three digits), and nothing else. Each file is an object with `id`, \
         `title`, `prompt`, `feature` and `after` exactly as below; `prompt` says what \
         is done when the capability is done, in words a worker can check, and keeps the \
         work inside the capability's `files` (its leases). A capability that depends on \
         another domain's (`depends_elsewhere`) names it in its prompt. Keep the ids and \
         the `after` lists as they are: they are the registry's `depends_on` edges inside \
         this domain.\n\nThe objectives, from main's {registry}:\n{skeleton}\n",
        id = plan.id,
        title = plan.title,
        dir = plan.backlog,
        registry = DEFAULT_REGISTRY_REL,
    ))
}

/// What one domain's step found or did.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Resident {
    Proposed,
    Approved,
    Kept,
}

/// What the planner of one domain is.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Planner {
    /// Main holds the domain's backlog already.
    HasBacklog,
    /// A planner task is in flight.
    InFlight(i64),
    /// This run queued it.
    Queued(i64),
}

/// The board's open mission of `plan`: the one whose resident is the
/// domain's, else an unconfigured one with the domain's text on `source`
/// (a run that stopped between adding and configuring it).
fn mission_of<'a>(
    missions: &'a [Value],
    plan: &DomainPlan,
    text: &str,
    source: &str,
) -> Option<&'a Value> {
    let open = |mission: &&Value| matches!(mission["state"].as_str(), Some("open" | "active"));
    missions
        .iter()
        .filter(open)
        .find(|mission| {
            mission
                .pointer("/objectives/resident")
                .and_then(Value::as_str)
                == Some(plan.resident.as_str())
        })
        .or_else(|| {
            missions.iter().filter(open).find(|mission| {
                mission["objectives"].is_null()
                    && mission["text"].as_str() == Some(text)
                    && mission.pointer("/sources/0").and_then(Value::as_str) == Some(source)
            })
        })
}

/// The mission text of a domain.
fn mission_text(plan: &DomainPlan, project: &str) -> String {
    format!("{project}: {} (FeatureMap domain {})", plan.title, plan.id)
}

/// The mission's objectives setting for a domain.
fn objectives_setting(plan: &DomainPlan, placement: PlacementFlag) -> Value {
    json!({
        "backlog": plan.backlog,
        "resident": plan.resident,
        "workers": 1,
        "placement": placement.word(),
    })
}

/// The open planner task of a board mission, if one.
fn planner_in_flight(mission: &Value) -> Option<i64> {
    mission["tasks"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|task| !matches!(task["state"].as_str(), Some("landed" | "cancelled")))
        .filter(|task| task["objective"].as_u64() == Some(u64::from(PLANNER)))
        .find_map(|task| task["id"].as_i64())
}

/// The roster's state of `plan`'s resident, if it is on the roster.
fn resident_state<'a>(roster: &'a [Value], plan: &DomainPlan) -> Option<&'a str> {
    roster
        .iter()
        .find(|row| row["name"].as_str() == Some(plan.resident.as_str()))
        .and_then(|row| row["state"].as_str())
}

/// What `project up` reads before it writes: the resident roster and the
/// board's missions.
struct Found {
    roster: Vec<Value>,
    missions: Vec<Value>,
}

/// Every refusal `project up` can make, before its first write: a retired
/// resident is never brought back, and a domain with no configured mission
/// needs `--gate`.
fn check(found: &Found, at: &Up<'_>, plans: &[DomainPlan]) -> Result<(), String> {
    for plan in plans {
        if resident_state(&found.roster, plan) == Some("retired") {
            return Err(format!(
                "resident {} of domain {} is retired: not brought back",
                plan.resident, plan.id
            ));
        }
        let text = mission_text(plan, at.project);
        let configured = mission_of(&found.missions, plan, &text, at.source)
            .is_some_and(|mission| !mission["objectives"].is_null());
        if !configured && at.gate.is_none() {
            return Err(format!(
                "domain {} has no mission yet, and one needs --gate\n{USAGE}",
                plan.id
            ));
        }
    }
    Ok(())
}

/// Every domain's resident, mission and planner, made once: [`check`]
/// first, then the writes, domain by domain. The report: `{project,
/// source, placement, domains: [{domain, resident, resident_step, mission,
/// mission_step, backlog, planner}]}`.
fn up(store: &PostgresStore, at: &Up<'_>, plans: &[DomainPlan]) -> Result<Value, String> {
    let roster = match store.resident_roster().map_err(|error| error.to_string())? {
        Value::Array(rows) => rows,
        _ => Vec::new(),
    };
    let board = store
        .mission_board(BOARD_LIMIT)
        .map_err(|error| error.to_string())?;
    let found = Found {
        roster,
        missions: board["missions"].as_array().cloned().unwrap_or_default(),
    };
    check(&found, at, plans)?;
    let domains = plans
        .iter()
        .map(|plan| domain_up(store, at, &found, plan))
        .collect::<Result<Vec<Value>, String>>()?;
    Ok(json!({
        "project": at.project,
        "source": at.source,
        "placement": at.placement.word(),
        "domains": domains,
    }))
}

/// One domain's resident, mission and planner ([`up`]).
fn domain_up(
    store: &PostgresStore,
    at: &Up<'_>,
    found: &Found,
    plan: &DomainPlan,
) -> Result<Value, String> {
    let error = |error: spawn_core::port::StoreError| error.to_string();
    let resident = match resident_state(&found.roster, plan) {
        None => {
            store
                .resident_propose(&plan.resident, &charter(plan, at.project))
                .map_err(error)?;
            store.resident_approve(&plan.resident).map_err(error)?;
            Resident::Proposed
        }
        Some("proposed") => {
            store.resident_approve(&plan.resident).map_err(error)?;
            Resident::Approved
        }
        Some(_) => Resident::Kept,
    };
    let text = mission_text(plan, at.project);
    let existing = mission_of(&found.missions, plan, &text, at.source);
    let configured = existing.is_some_and(|mission| !mission["objectives"].is_null());
    let (mission, added) = match existing.and_then(|mission| mission["id"].as_i64()) {
        Some(id) => (id, false),
        None => (
            store
                .mission_add(&text, &json!([at.source]), "human")
                .map_err(error)?,
            true,
        ),
    };
    if !configured {
        store
            .mission_configure(
                mission,
                at.gate,
                "gate",
                None,
                Some(&objectives_setting(plan, at.placement)),
            )
            .map_err(error)?;
    }
    let has_backlog = !crate::sources::main_blobs(at.mirror, &plan.backlog, ".json")?.is_empty();
    let planner = if has_backlog {
        Planner::HasBacklog
    } else if let Some(task) = existing.and_then(planner_in_flight) {
        Planner::InFlight(task)
    } else {
        let objective = i32::try_from(PLANNER).map_err(|error| error.to_string())?;
        let brief = planner_brief(plan)?;
        Planner::Queued(
            store
                .objective_assign(mission, objective, None, &brief)
                .map_err(error)?,
        )
    };
    let resident_step = match resident {
        Resident::Proposed => "proposed_and_approved",
        Resident::Approved => "approved",
        Resident::Kept => "kept",
    };
    let mission_step = if added {
        "added"
    } else if configured {
        "kept"
    } else {
        "configured"
    };
    let planner = match planner {
        Planner::HasBacklog => json!({"state": "has_backlog"}),
        Planner::InFlight(task) => json!({"state": "in_flight", "task": task}),
        Planner::Queued(task) => json!({"state": "queued", "task": task}),
    };
    Ok(json!({
        "domain": plan.id,
        "resident": plan.resident,
        "resident_step": resident_step,
        "mission": mission,
        "mission_step": mission_step,
        "backlog": plan.backlog,
        "planner": planner,
    }))
}

#[cfg(test)]
mod tests {
    use super::{PLANNER, PlacementFlag, Up, backlog_dir, plan, planner_brief, resident_name, up};
    use serde_json::{Value, json};
    use spawn_core::feature_coverage::FeatureRegistry;

    /// Whether `name` is a resident name `mission_residents.name` takes:
    /// `^[a-z][a-z0-9_]{0,30}$`.
    fn valid(name: &str) -> bool {
        (1..=31).contains(&name.len())
            && name.starts_with(|first: char| first.is_ascii_lowercase())
            && name
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_')
    }

    fn registry_json(project: &str) -> Value {
        json!({
            "schema_version": 1,
            "initiative_id": "acme",
            "boundary": {"project_name": project, "description": "acme",
                         "included_categories": [], "exclusions": []},
            "features": [
                {"id": "domain-core-runtime", "title": "Core", "kind": "domain",
                 "summary": "the core",
                 "relations": [{"kind": "contains", "target": "cap-engine"}]},
                {"id": "cap-engine", "title": "Engine", "kind": "capability",
                 "summary": "runs", "files": ["src/engine.rs"],
                 "relations": [{"kind": "depends_on", "target": "cap-store"},
                               {"kind": "depends_on", "target": "cap-page"}]},
                {"id": "cap-store", "title": "Store", "kind": "capability",
                 "parent": "domain-core-runtime", "summary": "keeps", "files": ["src/store.rs"]},
                {"id": "slice-store-gc", "title": "Store GC", "kind": "slice",
                 "parent": "cap-store", "summary": "sweeps",
                 "relations": [{"kind": "depends_on", "target": "cap-store"}]},
                {"id": "domain-web", "title": "Web", "kind": "domain", "summary": "pages"},
                {"id": "cap-page", "title": "Page", "kind": "capability",
                 "parent": "domain-web", "summary": "draws", "files": ["web/page.ts"]},
                {"id": "domain-empty", "title": "Empty", "kind": "domain", "summary": "nothing yet"}
            ]
        })
    }

    fn registry(project: &str) -> FeatureRegistry {
        serde_json::from_value(registry_json(project)).expect("a registry")
    }

    /// A resident's name always matches `^[a-z][a-z0-9_]{0,30}$`, is the
    /// same for the same project and domain, and a long one is cut with a
    /// hash of the whole, so two long names sharing their start differ.
    #[test]
    fn a_resident_name_is_always_valid_deterministic_and_short() {
        assert_eq!(
            resident_name("Acme", "domain-core-runtime"),
            "acme_core_runtime"
        );
        assert_eq!(resident_name("acme", "web"), "acme_web");
        assert_eq!(resident_name("9lives", "domain-x"), "p9lives_x");
        assert_eq!(resident_name("", "domain-"), "p_");
        let long = resident_name(
            "a-very-long-project-name",
            "domain-observability-and-operations",
        );
        let other = resident_name(
            "a-very-long-project-name",
            "domain-observability-and-operators",
        );
        assert_eq!(long.len(), 31, "{long}");
        assert_ne!(long, other);
        assert_eq!(
            long,
            resident_name(
                "a-very-long-project-name",
                "domain-observability-and-operations"
            )
        );
        for (project, domain) in [
            ("Acme", "domain-core-runtime"),
            ("Ünïcode Proj", "domain-日本"),
            ("x", "domain-Mixed.Case/Path With Spaces"),
            ("_", "-"),
            ("", ""),
            (
                "acme",
                "domain-observability-and-operations-with-a-very-long-tail",
            ),
        ] {
            let name = resident_name(project, domain);
            assert!(valid(&name), "{project:?} {domain:?} -> {name:?}");
        }
        assert_eq!(
            backlog_dir("domain-core-runtime"),
            Ok("rsi/backlog/core-runtime".to_string())
        );
        assert!(backlog_dir("domain-../x").is_err());
    }

    /// Each domain is planned in the registry's order: its members by
    /// `parent` and `contains` at any depth, numbered from 1; `after` from
    /// the `depends_on` edges inside the domain, the others named as
    /// another domain's; a domain with no member is its own objective.
    #[test]
    fn a_domain_is_planned_from_its_members_and_their_edges() {
        let plans = plan(&registry("Acme"), "acme").expect("planned");
        let shape: Vec<(&str, &str, &str)> = plans
            .iter()
            .map(|plan| {
                (
                    plan.id.as_str(),
                    plan.resident.as_str(),
                    plan.backlog.as_str(),
                )
            })
            .collect();
        assert_eq!(
            shape,
            [
                (
                    "domain-core-runtime",
                    "acme_core_runtime",
                    "rsi/backlog/core-runtime"
                ),
                ("domain-web", "acme_web", "rsi/backlog/web"),
                ("domain-empty", "acme_empty", "rsi/backlog/empty"),
            ]
        );
        let core: Vec<(u32, &str, Vec<u32>, Vec<String>)> = plans[0]
            .objectives
            .iter()
            .map(|objective| {
                (
                    objective.id,
                    objective.feature.as_str(),
                    objective.after.clone(),
                    objective.depends_elsewhere.clone(),
                )
            })
            .collect();
        assert_eq!(
            core,
            [
                (1, "cap-engine", vec![2], vec!["cap-page".to_string()]),
                (2, "cap-store", vec![], vec![]),
                (3, "slice-store-gc", vec![2], vec![]),
            ]
        );
        assert_eq!(plans[0].objectives[0].files, ["src/engine.rs"]);
        assert_eq!(plans[1].objectives.len(), 1);
        assert_eq!(plans[1].objectives[0].feature, "cap-page");
        assert_eq!(plans[2].objectives.len(), 1);
        assert_eq!(plans[2].objectives[0].feature, "domain-empty");
        let brief = planner_brief(&plans[0]).expect("a brief");
        assert!(
            brief.starts_with(&format!("Objective {PLANNER}: ")),
            "{brief}"
        );
        assert!(
            brief.contains("`rsi/backlog/core-runtime/NNN.json`"),
            "{brief}"
        );
        assert!(brief.contains("\"feature\": \"cap-engine\""), "{brief}");
        // Two domains whose residents would share a name are refused.
        let mut clash = registry_json("Acme");
        clash["features"].as_array_mut().expect("features").push(
            json!({"id": "domain-core_runtime", "title": "Again", "kind": "domain",
                         "summary": "the same name"}),
        );
        let clash: FeatureRegistry = serde_json::from_value(clash).expect("a registry");
        let error = plan(&clash, "acme").expect_err("one resident name for two domains");
        assert!(error.contains("acme_core_runtime"), "{error}");
        let mut none = registry_json("Acme");
        none["features"] = json!([]);
        let none: FeatureRegistry = serde_json::from_value(none).expect("a registry");
        assert!(plan(&none, "acme").is_err(), "no domain");
    }

    /// A source repository at `dir/acme` whose main holds the registry and
    /// a backlog for the web domain only: its path, and its git directory
    /// (what a mirror is to the reads).
    fn source_with_registry(dir: &std::path::Path) -> (String, std::path::PathBuf) {
        use crate::sources::test_git;
        let work = dir.join("acme");
        std::fs::create_dir_all(work.join("docs/feature-map")).expect("the registry's place");
        std::fs::create_dir_all(work.join("rsi/backlog/web")).expect("the web backlog");
        std::fs::write(
            work.join("docs/feature-map/registry.json"),
            serde_json::to_string_pretty(&registry_json("Acme")).expect("json"),
        )
        .expect("the registry");
        std::fs::write(
            work.join("rsi/backlog/web/001.json"),
            r#"{"id": 1, "title": "Page", "prompt": "Draw it.", "feature": "cap-page"}"#,
        )
        .expect("a planned objective");
        let path = work.display().to_string();
        test_git(&["init", "-q", "-b", "main", &path]).expect("init");
        test_git(&["-C", &path, "add", "-A"]).expect("add");
        test_git(&["-C", &path, "commit", "-q", "-m", "registry"]).expect("commit");
        (path, work.join(".git"))
    }

    /// Each domain's `key` in a report, as text.
    fn steps(report: &Value, key: &str) -> Vec<String> {
        report["domains"]
            .as_array()
            .expect("domains")
            .iter()
            .map(|domain| {
                domain[key]
                    .as_str()
                    .map_or_else(|| domain[key].to_string(), str::to_string)
            })
            .collect()
    }

    /// Each domain's planner state in a report.
    fn planners(report: &Value) -> Vec<String> {
        report["domains"]
            .as_array()
            .expect("domains")
            .iter()
            .map(|domain| {
                domain["planner"]["state"]
                    .as_str()
                    .unwrap_or("?")
                    .to_string()
            })
            .collect()
    }

    /// The core domain's mission after a first run: configured as planned,
    /// with one task, the planner `planner`, the resident's.
    fn assert_core_mission(missions: &[Value], path: &str, gate: &str, planner: &Value) {
        let core = missions
            .iter()
            .find(|mission| mission["objectives"]["resident"] == "acme_core_runtime")
            .expect("the core mission");
        assert_eq!(
            core["objectives"],
            json!({"backlog": "rsi/backlog/core-runtime", "resident": "acme_core_runtime",
                   "workers": 1, "placement": "remote"})
        );
        assert_eq!(core["accept"], "gate");
        assert_eq!(core["gate"], gate);
        assert_eq!(core["sources"], json!([path]));
        let tasks = core["tasks"].as_array().expect("tasks");
        assert_eq!(tasks.len(), 1, "{tasks:#?}");
        assert_eq!(tasks[0]["objective"], json!(PLANNER));
        assert_eq!(tasks[0]["kind"], "resident");
        assert_eq!(&tasks[0]["id"], planner);
        assert!(
            tasks[0]["brief"]
                .as_str()
                .is_some_and(|brief| brief.contains("rsi/backlog/core-runtime")),
            "{tasks:#?}"
        );
    }

    /// `project up` against a real store and a real repository: one
    /// approved resident and one gated objective mission per domain, placed
    /// as asked, its backlog the source's `rsi/backlog/<domain>`; a planner
    /// task queued only where main holds no backlog yet. Run again, it adds
    /// nothing: the residents and missions are kept and the planner in
    /// flight is the one already queued.
    #[test]
    fn project_up_is_idempotent_and_queues_a_planner_only_where_no_backlog_is() {
        let schema = spawn_postgres::testing::TestSchema::new("project_up");
        let store = schema.store();
        let dir = std::env::temp_dir().join(format!(
            "spawn-project-up-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let (path, mirror) = source_with_registry(&dir);
        let gate = dir.join("gate").display().to_string();
        let plans = plan(&registry("Acme"), "acme").expect("planned");
        let at = Up {
            source: &path,
            gate: Some(&gate),
            placement: PlacementFlag::Remote,
            mirror: &mirror,
            project: "acme",
        };
        let first = up(&store, &at, &plans).expect("the first run");
        assert_eq!(
            steps(&first, "resident_step"),
            ["proposed_and_approved"; 3],
            "{first:#}"
        );
        assert_eq!(steps(&first, "mission_step"), ["added"; 3], "{first:#}");
        assert_eq!(
            planners(&first),
            ["queued", "has_backlog", "queued"],
            "{first:#}"
        );
        let roster = store.resident_roster().expect("the roster");
        let approved: Vec<(&str, &str)> = roster
            .as_array()
            .expect("residents")
            .iter()
            .map(|row| {
                (
                    row["name"].as_str().unwrap_or(""),
                    row["state"].as_str().unwrap_or(""),
                )
            })
            .collect();
        assert_eq!(
            approved,
            [
                ("acme_core_runtime", "approved"),
                ("acme_empty", "approved"),
                ("acme_web", "approved"),
            ]
        );
        let missions = store.objective_missions().expect("the missions");
        let missions = missions.as_array().expect("missions");
        assert_eq!(missions.len(), 3, "{missions:#?}");
        let core_planner = first["domains"][0]["planner"]["task"].clone();
        assert_core_mission(missions, &path, &gate, &core_planner);

        // Again: nothing new.
        let second = up(&store, &at, &plans).expect("the second run");
        assert_eq!(steps(&second, "resident_step"), ["kept"; 3], "{second:#}");
        assert_eq!(steps(&second, "mission_step"), ["kept"; 3], "{second:#}");
        assert_eq!(
            planners(&second),
            ["in_flight", "has_backlog", "in_flight"],
            "{second:#}"
        );
        assert_eq!(second["domains"][0]["planner"]["task"], core_planner);
        assert_eq!(steps(&second, "mission"), steps(&first, "mission"));
        let again = store.objective_missions().expect("the missions");
        assert_eq!(again.as_array().map(Vec::len), Some(3), "{again:#}");
        let roster = store.resident_roster().expect("the roster");
        assert_eq!(roster.as_array().map(Vec::len), Some(3), "{roster:#}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Phase 3's schema rules: a mission with a source takes a backlog
    /// that is a directory of it (relative, no `..`, no `-` first); one
    /// without a source still needs an absolute backlog; `placement` is
    /// `local` or `remote`, nothing else.
    #[test]
    fn a_mission_takes_a_source_relative_backlog_and_a_checked_placement() {
        let schema = spawn_postgres::testing::TestSchema::new("project_configure");
        let store = schema.store();
        let sourced = store
            .mission_add("acme: Core", &json!(["/srv/acme"]), "human")
            .expect("a mission with a source");
        let bare = store
            .mission_add("scratch", &json!([]), "human")
            .expect("a mission without one");
        let configure = |mission: i64, backlog: &str, placement: Option<&str>| {
            let mut objectives = json!({"backlog": backlog, "resident": "acme_core"});
            if let Some(placement) = placement {
                objectives["placement"] = json!(placement);
            }
            store.mission_configure(mission, Some("/srv/gate"), "gate", None, Some(&objectives))
        };
        for backlog in ["rsi/backlog/core", "rsi/backlog/core/", "backlog"] {
            assert!(
                configure(sourced, backlog, Some("remote")).is_ok(),
                "{backlog}"
            );
        }
        assert!(configure(sourced, "rsi/backlog/core", Some("local")).is_ok());
        assert!(configure(sourced, "rsi/backlog/core", None).is_ok());
        for refused in [
            "../core",
            "rsi/../core",
            "rsi/./core",
            "-core",
            "rsi//core",
            "",
        ] {
            assert!(configure(sourced, refused, None).is_err(), "{refused:?}");
        }
        assert!(configure(sourced, "rsi/backlog/core", Some("elsewhere")).is_err());
        assert!(
            configure(bare, "rsi/backlog/core", None).is_err(),
            "no source"
        );
        assert!(configure(bare, "/srv/acme/rsi/backlog", None).is_ok());
    }
}

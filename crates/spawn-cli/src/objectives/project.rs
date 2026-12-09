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
//!   directory) whose backlog is the source's
//!   `docs/feature-map/backlog/<domain>/` at main
//!   ([`super::BacklogAt::Mirror`], [`backlog_dir`]: a path the gate's
//!   `rsi/scenarios/protected` leaves to a candidate, which `rsi/` is not),
//!   its resident that one, and its `placement` as given (`local` unless
//!   `--placement remote`, [`crate::supervise::Placement`]);
//! - while main holds no backlog there, the resident's first task: the
//!   planner objective ([`PLANNER`]), whose brief names the domain's
//!   capabilities as a deterministic index ([`plan`]: ids in the
//!   registry's order, `after` from the `depends_on` edges inside the
//!   domain) and sends the planner to the registry in its checkout for
//!   each one's title, summary and files, to write and land through the
//!   gate as `docs/feature-map/backlog/<domain>/*.json`.
//!
//! Running it again changes nothing that is already there: a resident
//! that exists is kept (a proposal is approved), a mission whose resident
//! is the domain's (or an unconfigured one with the domain's text, both on
//! this source) is kept, and a planner task in flight, or a backlog on
//! main, queues no other. Every check that can refuse runs before the
//! first write, for every domain: the source is an absolute directory, no
//! resident of this plan already works another source, each domain has a
//! mission or a `--gate`, and every planner brief fits a prompt. Prints
//! what it did as one JSON object.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde::Serialize;
use serde_json::{Value, json};
use spawn_core::feature_coverage::{FeatureKind, FeatureNode, FeatureRegistry, RelationKind};
use spawn_postgres::PostgresStore;

use crate::feature_inventory::DEFAULT_REGISTRY_REL;

/// `spawn project`'s usage.
pub(crate) const USAGE: &str = "usage: spawn project up --source <dir> [--gate <dir>] \
                                [--placement local|remote] [--root <dir>]";

/// The objective number of a domain's planner task: no backlog objective
/// is numbered 0 (the planner numbers them from 1), so its landing closes
/// nothing a backlog holds.
pub(crate) const PLANNER: u32 = 0;

/// The longest resident name `mission_residents.name` takes.
const NAME_MAX: usize = 31;

/// Missions of the board read to find a domain's mission again.
const BOARD_LIMIT: i64 = 1000;

/// The longest planner brief that still carries its objectives one by one
/// ([`planner_brief`]): past it the brief carries the numbering rule
/// instead, so a domain of any size has a brief that fits a prompt
/// ([`crate::agent_jobs::MAX_PROMPT_BYTES`], the footer and a revise note
/// besides).
const BRIEF_MAX: usize = 3500;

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
    check_source(&source)?;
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

/// A source `project up` takes: an absolute path on this host. The source
/// is the key every later pass matches a mission by ([`mission_of`]) and
/// the workspace every resident of the plan is mounted from, so it is one
/// unambiguous text; a URL (or a relative path) is refused here, not
/// halfway through the writes.
fn check_source(source: &str) -> Result<(), String> {
    if source.starts_with('/') {
        Ok(())
    } else {
        Err(format!(
            "--source is an absolute directory on this host, not {source}\n{USAGE}"
        ))
    }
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

/// A domain's backlog directory in the source:
/// `docs/feature-map/backlog/<domain>`, the domain's id without a leading
/// `domain-`. It sits beside the feature registry the backlog is planned
/// from, and under a path the gate leaves to a candidate: a planner is a
/// candidate like any other, and `rsi/` (the gate's own backlog and
/// scenarios) is protected from one by `rsi/scenarios/protected`.
pub(crate) fn backlog_dir(domain: &str) -> Result<String, String> {
    let short = domain.strip_prefix("domain-").unwrap_or(domain);
    super::mirror_directory(&format!("docs/feature-map/backlog/{short}"))
}

/// Every FeatureMap domain of `registry`, in its order, planned for
/// `project`. Refused: a registry with no domain, two domains whose
/// residents would share a name, `depends_on` edges that no plan can
/// order ([`check_edges`]), and planned objectives whose capability has no
/// `verification` spec (the integrator contracts none of them: it would
/// fail on each, every pass, and dispatch nothing), all named at once.
pub(crate) fn plan(registry: &FeatureRegistry, project: &str) -> Result<Vec<DomainPlan>, String> {
    let nodes: BTreeMap<&str, &FeatureNode> = registry
        .features
        .iter()
        .map(|node| (node.id.as_str(), node))
        .collect();
    check_edges(&nodes)?;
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
            objectives: objectives(domain, &inside),
        });
    }
    if plans.is_empty() {
        return Err("the feature registry names no domain".to_string());
    }
    let unverified: Vec<&str> = plans
        .iter()
        .flat_map(|plan| &plan.objectives)
        .map(|objective| objective.feature.as_str())
        .filter(|id| {
            nodes
                .get(id)
                .is_none_or(|node| node.verification().is_none())
        })
        .collect();
    if !unverified.is_empty() {
        return Err(format!(
            "no verification spec on the planned capabilities {}: give each a `verification` \
             in {DEFAULT_REGISTRY_REL} before project up",
            unverified.join(", ")
        ));
    }
    Ok(plans)
}

/// The `depends_on` targets of the node `at`, in its own order.
fn depends_on<'a>(nodes: &BTreeMap<&str, &'a FeatureNode>, at: &str) -> Vec<&'a str> {
    nodes
        .get(at)
        .into_iter()
        .flat_map(|node| {
            node.relations
                .iter()
                .filter(|relation| relation.kind == RelationKind::DependsOn)
                .map(|relation| relation.target.as_str())
        })
        .collect()
}

/// Where a node stands in the depth-first walk of [`check_edges`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mark {
    /// On the path being walked.
    Open,
    /// Walked, with no cycle through it.
    Done,
}

/// Every `depends_on` edge of the registry is one a backlog can order: its
/// target is a node the registry holds, never the node itself, and the
/// edges hold no cycle (a three-colour depth-first search; the error names
/// the cycle). A plan of unorderable edges is a backlog whose objectives
/// wait for each other for ever, so `project up` refuses the registry
/// instead of writing it.
fn check_edges(nodes: &BTreeMap<&str, &FeatureNode>) -> Result<(), String> {
    for node in nodes.values() {
        for target in depends_on(nodes, node.id.as_str()) {
            if target == node.id {
                return Err(format!("{} depends on itself", node.id));
            }
            if !nodes.contains_key(target) {
                return Err(format!(
                    "{} depends on {target}, which the feature registry does not hold",
                    node.id
                ));
            }
        }
    }
    let mut marks: BTreeMap<&str, Mark> = BTreeMap::new();
    for start in nodes.keys().copied() {
        if marks.contains_key(start) {
            continue;
        }
        marks.insert(start, Mark::Open);
        let mut path: Vec<(&str, usize)> = vec![(start, 0)];
        while let Some((at, next)) = path.pop() {
            let edges = depends_on(nodes, at);
            let Some(target) = edges.get(next).copied() else {
                marks.insert(at, Mark::Done);
                continue;
            };
            path.push((at, next + 1));
            match marks.get(target) {
                Some(Mark::Done) => {}
                Some(Mark::Open) => {
                    let mut cycle: Vec<&str> = path
                        .iter()
                        .map(|(id, _)| *id)
                        .skip_while(|id| *id != target)
                        .collect();
                    cycle.push(target);
                    return Err(format!(
                        "the feature registry's depends_on edges hold a cycle: {}",
                        cycle.join(" -> ")
                    ));
                }
                None => {
                    marks.insert(target, Mark::Open);
                    path.push((target, 0));
                }
            }
        }
    }
    Ok(())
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
/// registry's order (the domain itself when it holds none). Every
/// `depends_on` target the numbering does not hold is another domain's
/// ([`check_edges`] left no unknown one).
fn objectives(domain: &FeatureNode, members: &[&FeatureNode]) -> Vec<PlannedObjective> {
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
                    None => elsewhere.push(relation.target.clone()),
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

/// One line per planned objective: its number, the capability it
/// advances, the objectives of this backlog it comes after and the
/// capabilities of other domains it depends on, each part left out when it
/// is empty.
fn index(plan: &DomainPlan) -> String {
    use std::fmt::Write as _;
    let mut text = String::new();
    for objective in &plan.objectives {
        let _ = write!(text, "{:03} {}", objective.id, objective.feature);
        if !objective.after.is_empty() {
            let after: Vec<String> = objective
                .after
                .iter()
                .map(|id| format!("{id:03}"))
                .collect();
            let _ = write!(text, " | after: {}", after.join(" "));
        }
        if !objective.depends_elsewhere.is_empty() {
            let _ = write!(
                text,
                " | elsewhere: {}",
                objective.depends_elsewhere.join(" ")
            );
        }
        text.push('\n');
    }
    text
}

/// The rule the planner numbers a domain's objectives by, for a domain too
/// large to index objective by objective ([`BRIEF_MAX`]): the same walk
/// [`members`] and [`objectives`] make, so the backlog it writes carries
/// the same ids.
fn numbering(plan: &DomainPlan) -> String {
    format!(
        "This domain holds {count} capabilities, too many to name here. Number them from 1 in \
         the order `{registry}` lists them, taking every node this domain reaches by `parent` \
         or by a `contains` relation, at any depth, and never a domain nor a node another \
         domain holds (a domain that reaches none is its own single objective, numbered 1). \
         Each objective's `after` is its capability's `depends_on` targets that this numbering \
         holds; a target outside this domain is another mission's work, named in the prompt \
         instead of waited for.",
        count = plan.objectives.len(),
        registry = DEFAULT_REGISTRY_REL,
    )
}

/// The planner task's brief: what to write as the domain's backlog, and
/// the objectives to write, as an index ([`index`]) or, past
/// [`BRIEF_MAX`], as the rule that numbers them ([`numbering`]). The
/// capabilities themselves stay in the registry the planner has in its
/// checkout: a brief carries no copy of them, so it fits a prompt for a
/// domain of any size.
pub(crate) fn planner_brief(plan: &DomainPlan) -> String {
    let head = format!(
        "Objective {PLANNER}: plan the backlog of FeatureMap domain `{id}` ({title})\n\n\
         Write this domain's backlog as `{dir}/NNN.json`, one file per objective, NNN its id \
         in three digits, and nothing else. Each file is an object with `id`, `title`, \
         `prompt`, `feature` and `after`. Read every objective's capability in `{registry}` \
         of this checkout, under the `feature` id: its title, its summary and its `files`. \
         `prompt` says what is done when that capability is done, in words a worker can \
         check, and keeps the work inside that capability's `files` (its leases). `after` \
         holds only ids of this backlog: a capability that depends on another domain's is \
         named in the prompt, never waited for. Add every file you write to the `files` of \
         `{id}` in `{registry}`, each by its exact repository-relative path and never as a \
         pattern (the feature check counts a file no feature lists as wild, and a listed \
         path that is no file as stale), in the same commit.\n\n",
        id = plan.id,
        title = plan.title,
        dir = plan.backlog,
        registry = DEFAULT_REGISTRY_REL,
    );
    let indexed = format!("{head}The objectives:\n{}", index(plan));
    if indexed.len() <= BRIEF_MAX {
        return indexed;
    }
    format!("{head}{}\n", numbering(plan))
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

/// Whether `mission` is a board mission still taking work.
fn open(mission: &Value) -> bool {
    matches!(mission["state"].as_str(), Some("open" | "active"))
}

/// The board's open mission of `plan` **on `source`**: the one whose
/// resident is the domain's, else an unconfigured one with the domain's
/// text (a run that stopped between adding and configuring it). Both ask
/// for `sources[0]`, so a domain's mission on another source is never
/// taken for this one: it would be reconfigured onto a backlog its own
/// source does not hold.
fn mission_of<'a>(
    missions: &'a [Value],
    plan: &DomainPlan,
    text: &str,
    source: &str,
) -> Option<&'a Value> {
    let here = |mission: &&Value| {
        open(mission) && mission.pointer("/sources/0").and_then(Value::as_str) == Some(source)
    };
    missions
        .iter()
        .filter(here)
        .find(|mission| {
            mission
                .pointer("/objectives/resident")
                .and_then(Value::as_str)
                == Some(plan.resident.as_str())
        })
        .or_else(|| {
            missions
                .iter()
                .filter(here)
                .find(|mission| mission["objectives"].is_null() && mission["text"] == text)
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

/// The roster's row of `plan`'s resident, if it is on the roster.
fn resident_row<'a>(roster: &'a [Value], plan: &DomainPlan) -> Option<&'a Value> {
    roster
        .iter()
        .find(|row| row["name"].as_str() == Some(plan.resident.as_str()))
}

/// The roster's state of `plan`'s resident, if it is on the roster.
fn resident_state<'a>(roster: &'a [Value], plan: &DomainPlan) -> Option<&'a str> {
    resident_row(roster, plan).and_then(|row| row["state"].as_str())
}

/// What `project up` reads before it writes: the resident roster and the
/// board's missions.
struct Found {
    roster: Vec<Value>,
    missions: Vec<Value>,
}

/// Every refusal `project up` can make, before its first write: the source
/// is an absolute directory ([`check_source`]); a retired resident is never
/// brought back; a resident of this plan already works another source,
/// either by an open mission of its own or by where its agent's workspace
/// came from, so `project up` never moves one between projects; and a
/// domain with no configured mission needs `--gate`.
fn check(
    store: &PostgresStore,
    found: &Found,
    at: &Up<'_>,
    plans: &[DomainPlan],
) -> Result<(), String> {
    check_source(at.source)?;
    for plan in plans {
        if resident_state(&found.roster, plan) == Some("retired") {
            return Err(format!(
                "resident {} of domain {} is retired: not brought back",
                plan.resident, plan.id
            ));
        }
        if let Some(other) = found
            .missions
            .iter()
            .filter(|mission| {
                open(mission)
                    && mission
                        .pointer("/objectives/resident")
                        .and_then(Value::as_str)
                        == Some(plan.resident.as_str())
            })
            .find_map(|mission| {
                mission
                    .pointer("/sources/0")
                    .and_then(Value::as_str)
                    .filter(|source| *source != at.source)
            })
        {
            return Err(format!(
                "resident {} of domain {} already has an open mission on {other}, not {}: give \
                 that source, or rename the project",
                plan.resident, plan.id, at.source
            ));
        }
        let agent = resident_row(&found.roster, plan).and_then(|row| row["agent_id"].as_str());
        if let Some(agent) = agent
            && let Some(Some(other)) = store
                .agent_source(agent)
                .map_err(|error| error.to_string())?
            && other != at.source
        {
            return Err(format!(
                "resident {} of domain {} works {other}, not {}: its workspace never moves \
                 between sources",
                plan.resident, plan.id, at.source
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

/// What main holds of a domain's backlog, read before any write.
enum Backlog {
    /// Main holds it: nothing to plan.
    OnMain,
    /// Main holds none: the planner brief to queue, which fits a prompt
    /// ([`crate::agent_jobs::prompt_with`]).
    ToPlan(String),
}

/// A domain whose reads are done, before any write. Every domain is made
/// ready before the first one is written, so a mirror that cannot be read,
/// or a brief too long for a prompt, refuses the whole run.
struct Ready<'a> {
    plan: &'a DomainPlan,
    backlog: Backlog,
}

/// One domain, read ([`Ready`]).
///
/// The brief is measured against the longest footer a delivery of it can
/// carry ([`crate::agent_jobs::Footer::Handoff`]), so a brief that fits
/// here fits whichever footer its delivery ends up with.
fn ready_of<'a>(at: &Up<'_>, plan: &'a DomainPlan) -> Result<Ready<'a>, String> {
    let on_main = !crate::sources::main_blobs(at.mirror, &plan.backlog, ".json")?.is_empty();
    let backlog = if on_main {
        Backlog::OnMain
    } else {
        let brief = planner_brief(plan);
        crate::agent_jobs::prompt_with(&brief, crate::agent_jobs::Footer::Handoff)?;
        Backlog::ToPlan(brief)
    };
    Ok(Ready { plan, backlog })
}

/// Every domain's resident, mission and planner, made once: [`check`] and
/// [`ready_of`] first, for every domain, then the writes, domain by
/// domain. The report: `{project, source, placement, domains: [{domain,
/// resident, resident_step, mission, mission_step, backlog, planner}]}`.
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
    check(store, &found, at, plans)?;
    let ready = plans
        .iter()
        .map(|plan| ready_of(at, plan))
        .collect::<Result<Vec<Ready<'_>>, String>>()?;
    let domains = ready
        .iter()
        .map(|ready| domain_up(store, at, &found, ready))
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
    ready: &Ready<'_>,
) -> Result<Value, String> {
    let plan = ready.plan;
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
    let planner = match &ready.backlog {
        Backlog::OnMain => Planner::HasBacklog,
        Backlog::ToPlan(brief) => {
            if let Some(task) = existing.and_then(planner_in_flight) {
                Planner::InFlight(task)
            } else {
                let objective = i32::try_from(PLANNER).map_err(|error| error.to_string())?;
                Planner::Queued(
                    store
                        .objective_assign(mission, objective, None, brief)
                        .map_err(error)?,
                )
            }
        }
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
    use super::{
        PLANNER, PlacementFlag, Up, backlog_dir, plan, planner_brief, project_name, resident_name,
        up,
    };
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
        let verified = json!({"check": {"kind": "check", "name": "clippy"}});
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
                 "summary": "runs", "files": ["src/engine.rs"], "verification": verified,
                 "relations": [{"kind": "depends_on", "target": "cap-store"},
                               {"kind": "depends_on", "target": "cap-page"}]},
                {"id": "cap-store", "title": "Store", "kind": "capability",
                 "parent": "domain-core-runtime", "summary": "keeps", "files": ["src/store.rs"],
                 "verification": verified},
                {"id": "slice-store-gc", "title": "Store GC", "kind": "slice",
                 "parent": "cap-store", "summary": "sweeps", "verification": verified,
                 "relations": [{"kind": "depends_on", "target": "cap-store"}]},
                {"id": "domain-web", "title": "Web", "kind": "domain", "summary": "pages"},
                {"id": "cap-page", "title": "Page", "kind": "capability",
                 "parent": "domain-web", "summary": "draws", "files": ["web/page.ts"],
                 "verification": verified},
                {"id": "domain-empty", "title": "Empty", "kind": "domain", "summary": "nothing yet",
                 "verification": verified}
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
            Ok("docs/feature-map/backlog/core-runtime".to_string())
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
                    "docs/feature-map/backlog/core-runtime"
                ),
                ("domain-web", "acme_web", "docs/feature-map/backlog/web"),
                (
                    "domain-empty",
                    "acme_empty",
                    "docs/feature-map/backlog/empty"
                ),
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
        let brief = planner_brief(&plans[0]);
        assert!(
            brief.starts_with(&format!("Objective {PLANNER}: ")),
            "{brief}"
        );
        assert!(
            brief.contains("`docs/feature-map/backlog/core-runtime/NNN.json`"),
            "{brief}"
        );
        // The objectives are an index, never a copy of the registry: one
        // line each, and the planner reads the capabilities themselves in
        // the checkout.
        assert!(
            brief.ends_with(concat!(
                "The objectives:\n",
                "001 cap-engine | after: 002 | elsewhere: cap-page\n",
                "002 cap-store\n",
                "003 slice-store-gc | after: 002\n",
            )),
            "{brief}"
        );
        assert!(!brief.contains("the core"), "{brief}");
        assert!(brief.contains("docs/feature-map/registry.json"), "{brief}");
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

    /// The same registry with one `depends_on` edge added, from `from` to
    /// `to`.
    fn with_edge(from: &str, to: &str) -> FeatureRegistry {
        let mut json = registry_json("Acme");
        for node in json["features"].as_array_mut().expect("features") {
            if node["id"] == from {
                let mut relations = node["relations"].as_array().cloned().unwrap_or_default();
                relations.push(json!({"kind": "depends_on", "target": to}));
                node["relations"] = Value::Array(relations);
            }
        }
        serde_json::from_value(json).expect("a registry")
    }

    /// A `depends_on` edge no backlog can order is refused before anything
    /// is planned: a target the registry does not hold, a node that
    /// depends on itself, and a cycle (named in the error).
    #[test]
    fn depends_on_edges_no_backlog_can_order_are_refused() {
        let error = plan(&with_edge("cap-store", "cap-ghost"), "acme")
            .expect_err("a target the registry does not hold");
        assert!(error.contains("cap-ghost"), "{error}");
        let error =
            plan(&with_edge("cap-store", "cap-store"), "acme").expect_err("a self dependency");
        assert!(error.contains("depends on itself"), "{error}");
        // `cap-engine` already depends on `cap-store`.
        let error = plan(&with_edge("cap-store", "cap-engine"), "acme").expect_err("a cycle");
        assert!(
            error.contains("cycle") && error.contains("cap-engine") && error.contains("cap-store"),
            "{error}"
        );
    }

    /// A planned capability with no `verification` spec is refused before
    /// anything is written, every such one named: the integrator would
    /// contract none of them.
    #[test]
    fn planned_capabilities_without_a_verification_spec_are_refused() {
        let mut json = registry_json("Acme");
        for node in json["features"].as_array_mut().expect("features") {
            if node["id"] == "cap-store" || node["id"] == "cap-page" {
                node.as_object_mut().expect("a node").remove("verification");
            }
        }
        let registry: FeatureRegistry = serde_json::from_value(json).expect("a registry");
        let error = plan(&registry, "acme").expect_err("unverified capabilities");
        assert!(
            error.contains("no verification spec")
                && error.contains("cap-store")
                && error.contains("cap-page")
                && !error.contains("cap-engine"),
            "{error}"
        );
    }

    /// A domain of more capabilities than a brief can name one by one
    /// carries the rule that numbers them instead, so its brief still fits
    /// a remote agent's prompt.
    #[test]
    fn a_large_domains_brief_carries_the_numbering_rule() {
        let mut json = registry_json("Acme");
        let features = json["features"].as_array_mut().expect("features");
        for id in 0..400u32 {
            features.push(json!({"id": format!("cap-wide-{id:03}"), "title": "Wide",
                                 "kind": "capability", "parent": "domain-web",
                                 "summary": "one of many",
                                 "verification": {"check": {"kind": "check", "name": "clippy"}}}));
        }
        let registry: FeatureRegistry = serde_json::from_value(json).expect("a registry");
        let plans = plan(&registry, "acme").expect("planned");
        let web = plans
            .iter()
            .find(|plan| plan.id == "domain-web")
            .expect("the web domain");
        assert_eq!(web.objectives.len(), 401);
        let brief = planner_brief(web);
        assert!(brief.contains("401 capabilities"), "{brief}");
        assert!(brief.contains("Number them from 1"), "{brief}");
        assert!(!brief.contains("cap-wide-399"), "{brief}");
        crate::agent_jobs::prompt_with(&brief, crate::agent_jobs::Footer::Handoff)
            .expect("a prompt the brief fits");
    }

    /// This project's own feature registry: every domain plans, with a
    /// valid resident name, a backlog under `docs/feature-map/backlog/`,
    /// at least one objective, and a planner brief that fits a remote
    /// agent's prompt.
    #[test]
    fn this_projects_registry_plans_briefs_that_fit_a_prompt() {
        let text = include_str!("../../../../docs/feature-map/registry.json");
        let registry: FeatureRegistry =
            serde_json::from_str(text).expect("this project's feature registry");
        let project = project_name(&registry, "/srv/spawn");
        assert_eq!(project, "Spawn");
        let plans = plan(&registry, &project).expect("this project planned");
        assert!(plans.len() > 1, "{} domains", plans.len());
        for plan in &plans {
            assert!(valid(&plan.resident), "{}: {}", plan.id, plan.resident);
            assert!(
                plan.backlog.starts_with("docs/feature-map/backlog/"),
                "{}: {}",
                plan.id,
                plan.backlog
            );
            assert!(!plan.objectives.is_empty(), "{} plans nothing", plan.id);
            let brief = planner_brief(plan);
            crate::agent_jobs::prompt_with(&brief, crate::agent_jobs::Footer::Handoff)
                .unwrap_or_else(|error| panic!("{}: {error}", plan.id));
        }
    }

    /// Whether `path` is protected from a candidate by the text of
    /// `rsi/scenarios/protected`, as `scripts/rsi/gate.sh` reads it: `#`
    /// comments and blank lines dropped, a `!` line an exception (which
    /// wins), every other line a prefix.
    fn is_protected(rules: &str, path: &str) -> bool {
        let lines = || {
            rules
                .lines()
                .map(|line| line.trim_end_matches('\r'))
                .filter(|line| !line.is_empty() && !line.starts_with('#'))
        };
        if lines()
            .filter_map(|line| line.strip_prefix('!'))
            .any(|exception| path.starts_with(exception))
        {
            return false;
        }
        lines()
            .filter(|line| !line.starts_with('!'))
            .any(|prefix| path.starts_with(prefix))
    }

    /// A planner is a candidate like any other, so the backlog it writes
    /// has to be a path the gate leaves to one: `docs/feature-map/backlog/`
    /// is, and `rsi/backlog/` (under the gate's own `rsi/`) is not.
    #[test]
    fn a_planned_backlog_is_a_path_a_candidate_may_write() {
        let rules = include_str!("../../../../rsi/scenarios/protected");
        // The rules are read as the gate reads them.
        assert!(is_protected(rules, "rsi/scenarios/protected"));
        assert!(is_protected(rules, "scripts/rsi/gate.sh"));
        assert!(is_protected(rules, "web/vite.config.js"));
        assert!(!is_protected(rules, "web/src/app.tsx"));
        assert!(!is_protected(rules, "crates/spawn-cli/src/objectives.rs"));
        let dir = backlog_dir("domain-core-runtime").expect("a backlog directory");
        assert!(!is_protected(rules, &format!("{dir}/001.json")), "{dir}");
        assert!(!is_protected(rules, "docs/feature-map/registry.json"));
        assert!(is_protected(rules, "rsi/backlog/core-runtime/001.json"));
    }

    /// A source repository at `dir/acme` whose main holds the registry and
    /// a backlog for the web domain only: its path, and its git directory
    /// (what a mirror is to the reads).
    fn source_with_registry(dir: &std::path::Path) -> (String, std::path::PathBuf) {
        use crate::sources::test_git;
        let work = dir.join("acme");
        std::fs::create_dir_all(work.join("docs/feature-map")).expect("the registry's place");
        std::fs::create_dir_all(work.join("docs/feature-map/backlog/web"))
            .expect("the web backlog");
        std::fs::write(
            work.join("docs/feature-map/registry.json"),
            serde_json::to_string_pretty(&registry_json("Acme")).expect("json"),
        )
        .expect("the registry");
        std::fs::write(
            work.join("docs/feature-map/backlog/web/001.json"),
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
            json!({"backlog": "docs/feature-map/backlog/core-runtime",
                   "resident": "acme_core_runtime", "workers": 1, "placement": "remote"})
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
                .is_some_and(|brief| brief.contains("docs/feature-map/backlog/core-runtime")),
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

    /// A scratch directory of this test's own.
    fn scratch(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "spawn-{name}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    /// How many residents and objective missions the store holds.
    fn counts(store: &spawn_postgres::PostgresStore) -> (usize, usize) {
        let roster = store.resident_roster().expect("the roster");
        let missions = store.objective_missions().expect("the missions");
        (
            roster.as_array().map_or(0, Vec::len),
            missions.as_array().map_or(0, Vec::len),
        )
    }

    /// A resident works one source: a second checkout of the same project
    /// is refused (its open missions name the first), and the run writes
    /// nothing.
    #[test]
    fn a_resident_never_moves_from_the_source_it_works() {
        let schema = spawn_postgres::testing::TestSchema::new("project_source");
        let store = schema.store();
        let dir = scratch("project-source");
        let (path, mirror) = source_with_registry(&dir);
        let (other, other_mirror) = source_with_registry(&dir.join("other"));
        let gate = dir.join("gate").display().to_string();
        let plans = plan(&registry("Acme"), "acme").expect("planned");
        let here = Up {
            source: &path,
            gate: Some(&gate),
            placement: PlacementFlag::Local,
            mirror: &mirror,
            project: "acme",
        };
        up(&store, &here, &plans).expect("the first run");
        let before = counts(&store);
        assert_eq!(before, (3, 3), "{before:?}");
        let elsewhere = Up {
            source: &other,
            gate: Some(&gate),
            placement: PlacementFlag::Local,
            mirror: &other_mirror,
            project: "acme",
        };
        let error = up(&store, &elsewhere, &plans).expect_err("the same project elsewhere");
        assert!(
            error.contains(&path) && error.contains("acme_core_runtime"),
            "{error}"
        );
        assert_eq!(counts(&store), before, "{error}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Everything a run reads is read before its first write: a source
    /// that is no absolute directory, and a mirror that is no sound
    /// mirror, each refuse the run with no resident and no mission added.
    #[test]
    fn a_run_that_cannot_read_its_source_writes_nothing() {
        let schema = spawn_postgres::testing::TestSchema::new("project_reads");
        let store = schema.store();
        let dir = scratch("project-reads");
        let (path, mirror) = source_with_registry(&dir);
        let gate = dir.join("gate").display().to_string();
        let plans = plan(&registry("Acme"), "acme").expect("planned");
        let url = Up {
            source: "https://example.invalid/acme.git",
            gate: Some(&gate),
            placement: PlacementFlag::Local,
            mirror: &mirror,
            project: "acme",
        };
        let error = up(&store, &url, &plans).expect_err("a url source");
        assert!(error.contains("absolute directory"), "{error}");
        assert_eq!(counts(&store), (0, 0), "{error}");
        let missing = dir.join("acme/.git/objects");
        std::fs::remove_dir_all(&missing).expect("a mirror with no objects");
        let broken = Up {
            source: &path,
            gate: Some(&gate),
            placement: PlacementFlag::Local,
            mirror: &mirror,
            project: "acme",
        };
        let error = up(&store, &broken, &plans).expect_err("a mirror that is not one");
        assert!(!error.is_empty(), "{error}");
        assert_eq!(counts(&store), (0, 0), "{error}");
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

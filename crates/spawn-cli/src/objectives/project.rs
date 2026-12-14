//! `spawn project up|plan`: provision one objective mission and resident per FeatureMap domain.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use spawn_core::feature_coverage::{FeatureKind, FeatureNode, FeatureRegistry, RelationKind};
use spawn_postgres::PostgresStore;

use crate::feature_inventory::DEFAULT_REGISTRY_REL;
use crate::sources::main_blobs;

pub(crate) const USAGE: &str = "usage: spawn project up --source <dir> [--gate <dir>] \
    [--placement local|remote] [--root <dir>]\n       \
    spawn project plan --mission <N> [--dry-run]";

const NAME_MAX: usize = 31;
const BOARD_LIMIT: i64 = 1000;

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
            Some(o) => Err(format!("--placement is local or remote, not {o}")),
        }
    }
    const fn word(self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::Remote => "remote",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DomainPlan {
    pub(crate) id: String,
    pub(crate) title: String,
    pub(crate) resident: String,
    pub(crate) backlog: String,
}

pub(crate) fn command(
    rest: &[String],
    read_map: super::frontier::MapReader,
) -> Result<i32, String> {
    let Some((verb, tail)) = rest.split_first() else {
        return Err(USAGE.to_string());
    };
    if verb == "plan" {
        let flags = crate::Flags::parse_with_switches(tail, &["dry-run"])?;
        let mission = flags
            .get("mission")
            .and_then(|t| t.parse().ok())
            .ok_or(USAGE)?;
        let answer = super::frontier::plan_mission(
            &crate::open_store()?,
            mission,
            flags.switch("dry-run"),
            read_map,
        )?;
        println!("{answer:#}");
        return Ok(0);
    }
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
    if let Some(g) = &gate
        && !Path::new(g).is_absolute()
    {
        return Err(format!("--gate is an absolute directory, not {g}"));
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
        .map_err(|e| format!("parse main:{DEFAULT_REGISTRY_REL}: {e}"))?;
    let project = project_name(&registry, &source);
    let plans = plan(&registry, &project)?;
    let report = up(
        &crate::open_store()?,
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
        serde_json::to_string_pretty(&report).map_err(|e| e.to_string())?
    );
    Ok(0)
}

struct Up<'a> {
    source: &'a str,
    gate: Option<&'a str>,
    placement: PlacementFlag,
    mirror: &'a Path,
    project: &'a str,
}

fn check_source(source: &str) -> Result<(), String> {
    if source.starts_with('/') {
        Ok(())
    } else {
        Err(format!(
            "--source is an absolute directory on this host, not {source}\n{USAGE}"
        ))
    }
}

pub(crate) fn project_name(registry: &FeatureRegistry, source: &str) -> String {
    let n = registry.boundary.project_name.trim();
    if n.is_empty() {
        source
            .trim_end_matches('/')
            .trim_end_matches(".git")
            .rsplit(['/', ':'])
            .next()
            .unwrap_or_default()
            .to_string()
    } else {
        n.to_string()
    }
}

pub(crate) fn resident_name(project: &str, domain: &str) -> String {
    let whole = format!(
        "{project}_{}",
        domain.strip_prefix("domain-").unwrap_or(domain)
    );
    let mut name: String = whole
        .chars()
        .filter_map(|c| {
            let c = c.to_ascii_lowercase();
            if c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' {
                Some(c)
            } else if matches!(c, '-' | '.' | ' ' | '/') {
                Some('_')
            } else {
                None
            }
        })
        .collect();
    if !name.starts_with(|c: char| c.is_ascii_lowercase()) {
        name.insert(0, 'p');
    }
    if name.len() > NAME_MAX {
        let suffix = format!("_{:06x}", crate::sources::fnv(&whole) & 0x00ff_ffff);
        name.truncate(NAME_MAX - suffix.len());
        name.push_str(&suffix);
    }
    name
}

pub(crate) fn backlog_dir(domain: &str) -> Result<String, String> {
    super::mirror_directory(&format!(
        "docs/feature-map/backlog/{}",
        domain.strip_prefix("domain-").unwrap_or(domain)
    ))
}

pub(crate) fn plan(registry: &FeatureRegistry, project: &str) -> Result<Vec<DomainPlan>, String> {
    let problems = spawn_core::feature_coverage::intent_problems(registry);
    if !problems.is_empty() {
        return Err(format!(
            "the feature registry's root intent is discontinuous:\n  {}",
            problems.join("\n  ")
        ));
    }
    let nodes: BTreeMap<&str, &FeatureNode> = registry
        .features
        .iter()
        .map(|n| (n.id.as_str(), n))
        .collect();
    check_edges(&nodes)?;
    let mut plans: Vec<DomainPlan> = Vec::new();
    for d in registry
        .features
        .iter()
        .filter(|n| n.kind == FeatureKind::Domain)
    {
        let resident = resident_name(project, &d.id);
        if let Some(o) = plans.iter().find(|p| p.resident == resident) {
            return Err(format!(
                "domains {} and {} would share the resident {resident}: rename one",
                o.id, d.id
            ));
        }
        plans.push(DomainPlan {
            id: d.id.clone(),
            title: d.title.clone(),
            resident,
            backlog: backlog_dir(&d.id)?,
        });
    }
    if plans.is_empty() {
        return Err("the feature registry names no domain".to_string());
    }
    Ok(plans)
}

fn depends_on<'a>(nodes: &BTreeMap<&str, &'a FeatureNode>, at: &str) -> Vec<&'a str> {
    nodes
        .get(at)
        .into_iter()
        .flat_map(|n| {
            n.relations
                .iter()
                .filter(|r| r.kind == RelationKind::DependsOn)
                .map(|r| r.target.as_str())
        })
        .collect()
}

fn check_edges(nodes: &BTreeMap<&str, &FeatureNode>) -> Result<(), String> {
    for n in nodes.values() {
        for t in depends_on(nodes, n.id.as_str()) {
            if t == n.id {
                return Err(format!("{} depends on itself", n.id));
            }
            if !nodes.contains_key(t) {
                return Err(format!(
                    "{} depends on {t}, which the feature registry does not hold",
                    n.id
                ));
            }
        }
    }
    let mut marks: BTreeMap<&str, bool> = BTreeMap::new(); // false = Open, true = Done
    for &start in nodes.keys() {
        if marks.contains_key(start) {
            continue;
        }
        marks.insert(start, false);
        let mut path = vec![(start, 0usize)];
        while let Some((at, next)) = path.pop() {
            let edges = depends_on(nodes, at);
            let Some(&target) = edges.get(next) else {
                marks.insert(at, true);
                continue;
            };
            path.push((at, next + 1));
            match marks.get(target) {
                Some(true) => {}
                Some(false) => {
                    let mut cyc: Vec<&str> = path
                        .iter()
                        .map(|&(id, _)| id)
                        .skip_while(|&id| id != target)
                        .collect();
                    cyc.push(target);
                    return Err(format!(
                        "the feature registry's depends_on edges hold a cycle: {}",
                        cyc.join(" -> ")
                    ));
                }
                None => {
                    marks.insert(target, false);
                    path.push((target, 0));
                }
            }
        }
    }
    Ok(())
}

fn open(m: &Value) -> bool {
    matches!(m["state"].as_str(), Some("open" | "active"))
}

fn mission_of<'a>(
    missions: &'a [Value],
    plan: &DomainPlan,
    text: &str,
    source: &str,
) -> Option<&'a Value> {
    let here =
        |m: &&Value| open(m) && m.pointer("/sources/0").and_then(Value::as_str) == Some(source);
    missions
        .iter()
        .filter(here)
        .find(|m| {
            m.pointer("/objectives/resident").and_then(Value::as_str)
                == Some(plan.resident.as_str())
        })
        .or_else(|| {
            missions
                .iter()
                .filter(here)
                .find(|m| m["objectives"].is_null() && m["text"] == text)
        })
}

fn mission_text(plan: &DomainPlan, project: &str) -> String {
    format!("{project}: {} (FeatureMap domain {})", plan.title, plan.id)
}
fn obj_setting(plan: &DomainPlan, p: PlacementFlag) -> Value {
    json!({ "backlog": plan.backlog, "resident": plan.resident, "workers": 1, "placement": p.word() })
}
fn res_row<'a>(roster: &'a [Value], plan: &DomainPlan) -> Option<&'a Value> {
    roster
        .iter()
        .find(|r| r["name"].as_str() == Some(plan.resident.as_str()))
}

fn validate_up_plans(
    store: &PostgresStore,
    at: &Up<'_>,
    plans: &[DomainPlan],
    roster: &[Value],
    missions: &[Value],
) -> Result<(), String> {
    check_source(at.source)?;
    for p in plans {
        let row = res_row(roster, p);
        if row.and_then(|r| r["state"].as_str()) == Some("retired") {
            return Err(format!(
                "resident {} of domain {} is retired: not brought back",
                p.resident, p.id
            ));
        }
        if let Some(other) = missions
            .iter()
            .filter(|m| {
                open(m)
                    && m.pointer("/objectives/resident").and_then(Value::as_str)
                        == Some(p.resident.as_str())
            })
            .find_map(|m| {
                m.pointer("/sources/0")
                    .and_then(Value::as_str)
                    .filter(|&s| s != at.source)
            })
        {
            return Err(format!(
                "resident {} of domain {} already has an open mission on {other}, not {}: give that source, or rename the project",
                p.resident, p.id, at.source
            ));
        }
        if let Some(agent) = row.and_then(|r| r["agent_id"].as_str())
            && let Some(Some(other)) = store.agent_source(agent).map_err(|e| e.to_string())?
            && other != at.source
        {
            return Err(format!(
                "resident {} of domain {} works {other}, not {}: its workspace never moves between sources",
                p.resident, p.id, at.source
            ));
        }
        let configured = mission_of(missions, p, &mission_text(p, at.project), at.source)
            .is_some_and(|m| !m["objectives"].is_null());
        if !configured && at.gate.is_none() {
            return Err(format!(
                "domain {} has no mission yet, and one needs --gate\n{USAGE}",
                p.id
            ));
        }
    }
    Ok(())
}

fn up(store: &PostgresStore, at: &Up<'_>, plans: &[DomainPlan]) -> Result<Value, String> {
    let roster = match store.resident_roster().map_err(|e| e.to_string())? {
        Value::Array(rows) => rows,
        _ => Vec::new(),
    };
    let board = store
        .mission_board(BOARD_LIMIT)
        .map_err(|e| e.to_string())?;
    let missions = board["missions"].as_array().cloned().unwrap_or_default();
    validate_up_plans(store, at, plans, &roster, &missions)?;
    let ready: Vec<(&DomainPlan, usize)> = plans
        .iter()
        .map(|p| Ok((p, main_blobs(at.mirror, &p.backlog, ".json")?.len())))
        .collect::<Result<_, String>>()?;
    let err = |e: spawn_core::port::StoreError| e.to_string();
    let mut domains = Vec::with_capacity(ready.len());
    for (p, held) in ready {
        let charter = format!(
            "You are the resident of {}'s FeatureMap domain `{}` ({}). You own its objective mission: you land the objectives in `{}/` of the source through the gate, one task at a time, keeping each capability's work inside its files.",
            at.project, p.id, p.title, p.backlog
        );
        let resident_step = match res_row(&roster, p).and_then(|r| r["state"].as_str()) {
            None => {
                store.resident_propose(&p.resident, &charter).map_err(err)?;
                store.resident_approve(&p.resident).map_err(err)?;
                "proposed_and_approved"
            }
            Some("proposed") => {
                store.resident_approve(&p.resident).map_err(err)?;
                "approved"
            }
            Some(_) => "kept",
        };
        let text = mission_text(p, at.project);
        let existing = mission_of(&missions, p, &text, at.source);
        let configured = existing.is_some_and(|m| !m["objectives"].is_null());
        let setting = obj_setting(p, at.placement);
        let (mission, added) = match existing.and_then(|m| m["id"].as_i64()) {
            Some(id) => (id, false),
            None => (
                store
                    .mission_add_configured(
                        &text,
                        &json!([at.source]),
                        &json!({ "gate": at.gate, "accept": "gate", "objectives": setting }),
                    )
                    .map_err(err)?,
                true,
            ),
        };
        if !added && !configured {
            store
                .mission_configure(mission, at.gate, "gate", None, Some(&setting), &[])
                .map_err(err)?;
        }
        domains.push(json!({
            "domain": p.id, "resident": p.resident, "resident_step": resident_step,
            "mission": mission, "mission_step": if added { "added" } else if configured { "kept" } else { "configured" },
            "backlog": p.backlog, "backlog_objectives": held,
        }));
    }
    Ok(
        json!({ "project": at.project, "source": at.source, "placement": at.placement.word(), "domains": domains }),
    )
}

#[cfg(test)]
mod tests {
    use super::{PlacementFlag, Up, backlog_dir, plan, project_name, resident_name, up};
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

    /// Each domain is planned in the registry's order, with its resident
    /// and its backlog directory.
    #[test]
    fn each_domain_is_planned_with_its_resident_and_backlog() {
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

    /// `registry_json` with one root intent clause every non-root feature
    /// derives from.
    fn intent_registry_json() -> Value {
        let mut json = registry_json("Acme");
        json["intent"] = json!([{
            "id": "intent-x",
            "statement": "Ship the product.",
            "examples": ["a capability with a live proof"],
            "counterexamples": ["an unowned internal shell"]
        }]);
        for node in json["features"].as_array_mut().expect("features") {
            if !matches!(
                node["kind"].as_str(),
                Some("domain" | "initiative" | "research-initiative")
            ) {
                node["derives_from"] = json!(["intent-x"]);
            }
        }
        json
    }

    /// Rule ① is a preflight: a registry whose root intent and
    /// `derives_from` links are discontinuous in either direction is
    /// refused before `project up` plans or writes anything.
    #[test]
    fn broken_root_intent_continuity_is_refused() {
        let valid: FeatureRegistry =
            serde_json::from_value(intent_registry_json()).expect("a registry");
        assert_eq!(plan(&valid, "acme").expect("planned").len(), 3);

        let mut orphan = intent_registry_json();
        orphan["features"]
            .as_array_mut()
            .expect("features")
            .iter_mut()
            .find(|node| node["id"] == "cap-engine")
            .expect("cap-engine")
            .as_object_mut()
            .expect("a node")
            .remove("derives_from");
        let orphan: FeatureRegistry = serde_json::from_value(orphan).expect("a registry");
        let error = plan(&orphan, "acme").expect_err("an orphaned capability");
        assert!(
            error.contains("root intent is discontinuous")
                && error.contains("orphaned")
                && error.contains("cap-engine"),
            "{error}"
        );

        let mut undeclared = intent_registry_json();
        let engine = undeclared["features"]
            .as_array_mut()
            .expect("features")
            .iter_mut()
            .find(|node| node["id"] == "cap-engine")
            .expect("cap-engine");
        engine["derives_from"] = json!(["intent-ghost"]);
        let undeclared: FeatureRegistry = serde_json::from_value(undeclared).expect("a registry");
        let error = plan(&undeclared, "acme").expect_err("an undeclared intent");
        assert!(
            error.contains("undeclared intent `intent-ghost`"),
            "{error}"
        );

        let mut unused = intent_registry_json();
        unused["intent"]
            .as_array_mut()
            .expect("intent")
            .push(json!({"id": "intent-unused", "statement": "never derived"}));
        let unused: FeatureRegistry = serde_json::from_value(unused).expect("a registry");
        let error = plan(&unused, "acme").expect_err("an unused intent clause");
        assert!(
            error.contains("intent-unused") && error.contains("not derived"),
            "{error}"
        );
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

    /// A capability with no `verification` spec yet is no refusal: it is
    /// the frontier the planner defines.
    #[test]
    fn unverified_capabilities_are_the_frontier_not_a_refusal() {
        let mut json = registry_json("Acme");
        for node in json["features"].as_array_mut().expect("features") {
            node.as_object_mut().expect("a node").remove("verification");
        }
        let registry: FeatureRegistry = serde_json::from_value(json).expect("a registry");
        assert_eq!(plan(&registry, "acme").expect("planned").len(), 3);
    }

    /// This project's own feature registry: every domain plans, with a
    /// valid resident name and a backlog under `docs/feature-map/backlog/`.
    #[test]
    fn this_projects_registry_plans_every_domain() {
        let text = include_str!("../../../../docs/feature-map/registry.json");
        let registry: FeatureRegistry =
            serde_json::from_str(text).expect("this project's feature registry");
        assert_eq!(
            spawn_core::feature_coverage::intent_problems(&registry),
            Vec::<String>::new(),
            "this project's root intent is continuous in both directions"
        );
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

    /// The core domain's mission after a run: configured as planned, with
    /// no task (no planner objective is queued into the resident).
    fn assert_core_mission(missions: &[Value], path: &str, gate: &str) {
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
        assert!(tasks.is_empty(), "{tasks:#?}");
    }

    /// `project up` against a real store and a real repository: one
    /// approved resident and one gated objective mission per domain, placed
    /// as asked, its backlog the source's `docs/feature-map/backlog/<domain>`
    /// counted at main, and no task queued, though the web domain's
    /// capability has no verification. Run again, it adds nothing.
    #[test]
    fn project_up_is_idempotent_and_queues_no_planner_objective() {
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
        let mut unverified = registry_json("Acme");
        unverified["features"][5]
            .as_object_mut()
            .expect("cap-page")
            .remove("verification");
        let unverified: FeatureRegistry = serde_json::from_value(unverified).expect("registry");
        let plans = plan(&unverified, "acme").expect("planned");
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
        assert_eq!(steps(&first, "backlog_objectives"), ["0", "1", "0"]);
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
        assert_core_mission(missions, &path, &gate);

        // Again: nothing new.
        let second = up(&store, &at, &plans).expect("the second run");
        assert_eq!(steps(&second, "resident_step"), ["kept"; 3], "{second:#}");
        assert_eq!(steps(&second, "mission_step"), ["kept"; 3], "{second:#}");
        assert_eq!(steps(&second, "backlog_objectives"), ["0", "1", "0"]);
        assert_eq!(steps(&second, "mission"), steps(&first, "mission"));
        let again = store.objective_missions().expect("the missions");
        assert_eq!(again.as_array().map(Vec::len), Some(3), "{again:#}");
        assert_core_mission(again.as_array().expect("missions"), &path, &gate);
        let roster = store.resident_roster().expect("the roster");
        assert_eq!(roster.as_array().map(Vec::len), Some(3), "{roster:#}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `project plan --mission N --dry-run` on a mission `project up` made:
    /// the planner's snapshot and contract, and no task assigned.
    #[test]
    fn project_plan_dry_run_shows_the_snapshot_and_assigns_nothing() {
        let schema = spawn_postgres::testing::TestSchema::new("project_plan_dry");
        let store = schema.store();
        let dir = scratch("project-plan-dry");
        let (work, _) = source_with_registry(&dir);
        let bare = dir.join("acme.git").display().to_string();
        crate::sources::test_git(&["clone", "-q", "--bare", &work, &bare]).expect("bare");
        let gate = dir.join("gate");
        std::fs::create_dir_all(&gate).expect("the gate");
        std::fs::write(gate.join("check-features.sh"), "#!/bin/sh\n").expect("the check");
        let gate = gate.display().to_string();
        let plans = plan(&registry("Acme"), "acme").expect("planned");
        let at = Up {
            source: &bare,
            gate: Some(&gate),
            placement: PlacementFlag::Local,
            mirror: std::path::Path::new(&bare),
            project: "acme",
        };
        let report = up(&store, &at, &plans).expect("project up");
        let mission = report["domains"][0]["mission"]
            .as_i64()
            .expect("the core mission");
        let dry = super::super::frontier::plan_mission(
            &store,
            mission,
            true,
            crate::serve::feature_map::read_map,
        )
        .expect("dry run");
        assert_eq!(dry["mission"], mission, "{dry:#}");
        assert_eq!(dry["head"].as_str().map(str::len), Some(40), "{dry:#}");
        let brief = dry["snapshot"].as_str().expect("a snapshot");
        assert!(brief.len() <= 3500, "{brief}");
        assert!(brief.contains("from 1 on"), "{brief}");
        assert!(
            brief.contains("docs/feature-map/backlog/core-runtime"),
            "{brief}"
        );
        let contract = dry["contract"].to_string();
        assert!(
            contract.contains("features") && contract.contains("registry.json"),
            "{contract}"
        );
        let missions = store.objective_missions().expect("the missions");
        for mission in missions.as_array().expect("missions") {
            assert_eq!(mission["tasks"], json!([]), "{mission:#}");
        }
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
            let resident = if mission == bare {
                "scratch"
            } else {
                "acme_core"
            };
            let mut objectives = json!({"backlog": backlog, "resident": resident});
            if let Some(placement) = placement {
                objectives["placement"] = json!(placement);
            }
            store.mission_configure(
                mission,
                Some("/srv/gate"),
                "gate",
                None,
                Some(&objectives),
                &[],
            )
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

//! `spawn project up|plan`: provision one objective mission and resident per FeatureMap domain.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use spawn_core::feature_coverage::{FeatureKind, FeatureNode, FeatureRegistry, RelationKind};
use spawn_postgres::PostgresStore;

use crate::feature_inventory::DEFAULT_REGISTRY_REL;
use crate::sources::main_blobs;

pub(crate) const USAGE: &str = "usage: spawn project up --source <dir> [--gate <dir>] \
    [--placement local|remote] [--preset <preset_id>] [--node-labels <l,...>] [--root <dir>]\n       \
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
        flags
            .reject_unknown(&["mission", "dry-run"])
            .map_err(|e| format!("{e}\n{USAGE}"))?;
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
    flags
        .reject_unknown(&[
            "source",
            "gate",
            "placement",
            "preset",
            "node-labels",
            "root",
        ])
        .map_err(|e| format!("{e}\n{USAGE}"))?;
    let source = flags
        .get("source")
        .ok_or_else(|| format!("--source is required\n{USAGE}"))?;
    check_source(&source)?;
    let placement = PlacementFlag::parse(flags.get("placement").as_deref())?;
    let preset = crate::missions::preset_flag(&flags)?;
    let node_labels = crate::missions::node_labels(&flags)?.unwrap_or_default();
    let gate = match flags.get("gate") {
        Some(g) => Some(crate::missions::absolute_directory("gate", &g)?),
        None => None,
    };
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
            preset: preset.as_deref(),
            node_labels: &node_labels,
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
    preset: Option<&'a str>,
    node_labels: &'a [String],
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
fn obj_setting(plan: &DomainPlan, p: PlacementFlag, preset: Option<&str>) -> Value {
    let mut obj = json!({
        "backlog": plan.backlog,
        "resident": plan.resident,
        "workers": 1,
        "placement": p.word(),
    });
    if let Some(pr) = preset {
        obj["preset"] = json!(pr);
    }
    obj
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
        let setting = obj_setting(p, at.placement, at.preset);
        let mut add_settings = json!({ "gate": at.gate, "accept": "gate", "objectives": setting });
        if !at.node_labels.is_empty() {
            add_settings["node_labels"] = json!(at.node_labels);
        }
        let (mission, added) = match existing.and_then(|m| m["id"].as_i64()) {
            Some(id) => (id, false),
            None => (
                store
                    .mission_add_configured(&text, &json!([at.source]), &add_settings)
                    .map_err(err)?,
                true,
            ),
        };
        if !added && !configured {
            store
                .mission_configure(
                    mission,
                    at.gate,
                    "gate",
                    None,
                    Some(&setting),
                    at.node_labels,
                )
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
    use crate::test_scratch::TestScratch;
    use serde_json::{Value, json};
    use spawn_core::feature_coverage::FeatureRegistry;

    fn valid(name: &str) -> bool {
        (1..=31).contains(&name.len())
            && name.starts_with(|first: char| first.is_ascii_lowercase())
            && name
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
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
                {"id": "domain-empty", "title": "Empty", "kind": "domain",
                 "summary": "nothing yet", "verification": verified}
            ]
        })
    }

    fn parse_reg(v: Value) -> FeatureRegistry {
        serde_json::from_value(v).expect("a registry")
    }

    fn with_edge(from: &str, to: &str) -> FeatureRegistry {
        let mut json = registry_json("Acme");
        for node in json["features"].as_array_mut().expect("features") {
            if node["id"] == from {
                let mut rels = node["relations"].as_array().cloned().unwrap_or_default();
                rels.push(json!({"kind": "depends_on", "target": to}));
                node["relations"] = Value::Array(rels);
            }
        }
        parse_reg(json)
    }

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

    fn is_protected(rules: &str, path: &str) -> bool {
        let lines = || {
            rules
                .lines()
                .map(|l| l.trim_end_matches('\r'))
                .filter(|l| !l.is_empty() && !l.starts_with('#'))
        };
        if lines()
            .filter_map(|l| l.strip_prefix('!'))
            .any(|e| path.starts_with(e))
        {
            return false;
        }
        lines()
            .filter(|l| !l.starts_with('!'))
            .any(|p| path.starts_with(p))
    }

    #[test]
    fn resident_name_plan_validation_intent_and_protected_paths_contract() {
        for (p, d, want) in [
            ("Acme", "domain-core-runtime", "acme_core_runtime"),
            ("acme", "web", "acme_web"),
            ("9lives", "domain-x", "p9lives_x"),
            ("", "domain-", "p_"),
        ] {
            assert_eq!(resident_name(p, d), want);
        }
        let long = resident_name(
            "a-very-long-project-name",
            "domain-observability-and-operations",
        );
        let other = resident_name(
            "a-very-long-project-name",
            "domain-observability-and-operators",
        );
        assert_eq!(long.len(), 31);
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
            assert!(valid(&resident_name(project, domain)));
        }
        assert_eq!(
            backlog_dir("domain-core-runtime"),
            Ok("docs/feature-map/backlog/core-runtime".to_string())
        );
        assert!(backlog_dir("domain-../x").is_err());

        let plans = plan(&parse_reg(registry_json("Acme")), "acme").expect("planned");
        let shape: Vec<_> = plans
            .iter()
            .map(|p| (p.id.as_str(), p.resident.as_str(), p.backlog.as_str()))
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

        let mut clash = registry_json("Acme");
        clash["features"].as_array_mut().unwrap().push(json!({
            "id": "domain-core_runtime",
            "title": "Again",
            "kind": "domain",
            "summary": "same"
        }));
        assert!(
            plan(&parse_reg(clash), "acme")
                .unwrap_err()
                .contains("acme_core_runtime")
        );
        let mut none = registry_json("Acme");
        none["features"] = json!([]);
        assert!(plan(&parse_reg(none), "acme").is_err());
    }

    #[test]
    fn intent_graph_repo_registry_and_protected_paths_contract() {
        assert_eq!(
            plan(&parse_reg(intent_registry_json()), "acme")
                .unwrap()
                .len(),
            3
        );
        let mut orphan = intent_registry_json();
        orphan["features"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|n| n["id"] == "cap-engine")
            .unwrap()
            .as_object_mut()
            .unwrap()
            .remove("derives_from");
        let err = plan(&parse_reg(orphan), "acme").unwrap_err();
        assert!(
            err.contains("root intent is discontinuous")
                && err.contains("orphaned")
                && err.contains("cap-engine")
        );

        let mut undecl = intent_registry_json();
        undecl["features"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|n| n["id"] == "cap-engine")
            .unwrap()["derives_from"] = json!(["intent-ghost"]);
        assert!(
            plan(&parse_reg(undecl), "acme")
                .unwrap_err()
                .contains("undeclared intent `intent-ghost`")
        );

        let mut unused = intent_registry_json();
        unused["intent"]
            .as_array_mut()
            .unwrap()
            .push(json!({"id": "intent-unused", "statement": "never derived"}));
        let err = plan(&parse_reg(unused), "acme").unwrap_err();
        assert!(err.contains("intent-unused") && err.contains("not derived"));

        assert!(
            plan(&with_edge("cap-store", "cap-ghost"), "acme")
                .unwrap_err()
                .contains("cap-ghost")
        );
        assert!(
            plan(&with_edge("cap-store", "cap-store"), "acme")
                .unwrap_err()
                .contains("depends on itself")
        );
        let cyc = plan(&with_edge("cap-store", "cap-engine"), "acme").unwrap_err();
        assert!(cyc.contains("cycle") && cyc.contains("cap-engine") && cyc.contains("cap-store"));

        let mut unverified = registry_json("Acme");
        for node in unverified["features"].as_array_mut().unwrap() {
            node.as_object_mut().unwrap().remove("verification");
        }
        assert_eq!(plan(&parse_reg(unverified), "acme").unwrap().len(), 3);

        let repo_reg: FeatureRegistry =
            serde_json::from_str(include_str!("../../../../docs/feature-map/registry.json"))
                .expect("repo registry");
        assert!(spawn_core::feature_coverage::intent_problems(&repo_reg).is_empty());
        let project = project_name(&repo_reg, "/srv/spawn");
        assert_eq!(project, "Spawn");
        let repo_plans = plan(&repo_reg, &project).expect("repo planned");
        assert!(repo_plans.len() > 1);
        for p in &repo_plans {
            assert!(valid(&p.resident) && p.backlog.starts_with("docs/feature-map/backlog/"));
        }

        let rules = include_str!("../../../../rsi/scenarios/protected");
        let dir = backlog_dir("domain-core-runtime").unwrap();
        for (path, want) in [
            ("rsi/scenarios/protected", true),
            ("scripts/rsi/gate.sh", true),
            ("web/vite.config.js", true),
            ("rsi/backlog/core-runtime/001.json", true),
            ("web/src/app.tsx", false),
            ("crates/spawn-cli/src/objectives.rs", false),
            ("docs/feature-map/registry.json", false),
        ] {
            assert_eq!(is_protected(rules, path), want, "{path}");
        }
        assert!(!is_protected(rules, &format!("{dir}/001.json")));
    }

    fn source_with_registry(dir: &std::path::Path) -> (String, std::path::PathBuf) {
        use crate::sources::test_git;
        let work = dir.join("acme");
        std::fs::create_dir_all(work.join("docs/feature-map/backlog/web")).expect("dirs");
        std::fs::write(
            work.join("docs/feature-map/registry.json"),
            serde_json::to_string_pretty(&registry_json("Acme")).expect("json"),
        )
        .expect("registry");
        std::fs::write(
            work.join("docs/feature-map/backlog/web/001.json"),
            r#"{"id": 1, "title": "Page", "prompt": "Draw it.", "feature": "cap-page"}"#,
        )
        .expect("objective");
        let path = work.display().to_string();
        test_git(&["init", "-q", "-b", "main", &path]).expect("init");
        test_git(&["-C", &path, "add", "-A"]).expect("add");
        test_git(&["-C", &path, "commit", "-q", "-m", "registry"]).expect("commit");
        (path, work.join(".git"))
    }

    fn steps(report: &Value, key: &str) -> Vec<String> {
        report["domains"]
            .as_array()
            .expect("domains")
            .iter()
            .map(|d| {
                d[key]
                    .as_str()
                    .map_or_else(|| d[key].to_string(), str::to_string)
            })
            .collect()
    }

    fn counts(store: &spawn_postgres::PostgresStore) -> (usize, usize) {
        (
            store
                .resident_roster()
                .unwrap()
                .as_array()
                .map_or(0, Vec::len),
            store
                .objective_missions()
                .unwrap()
                .as_array()
                .map_or(0, Vec::len),
        )
    }

    fn assert_core_mission(missions: &[Value], path: &str, gate: &str) {
        let core = missions
            .iter()
            .find(|m| m["objectives"]["resident"] == "acme_core_runtime")
            .expect("core mission");
        assert_eq!(
            core["objectives"],
            json!({"backlog": "docs/feature-map/backlog/core-runtime",
                   "resident": "acme_core_runtime", "workers": 1, "placement": "remote"})
        );
        assert_eq!(
            (&core["accept"], &core["gate"], &core["sources"]),
            (&json!("gate"), &json!(gate), &json!([path]))
        );
        assert!(core["tasks"].as_array().unwrap().is_empty());
    }

    #[test]
    fn project_up_idempotency_dry_run_source_pinning_and_configure_contract() {
        let schema = spawn_postgres::testing::TestSchema::new("project_up");
        let store = schema.store();
        let dir = TestScratch::new("project", "up");
        let (path, mirror) = source_with_registry(&dir);
        let gate = dir.join("gate").display().to_string();
        let mut unverified = registry_json("Acme");
        unverified["features"][5]
            .as_object_mut()
            .unwrap()
            .remove("verification");
        let plans = plan(&parse_reg(unverified), "acme").expect("planned");
        let at = Up {
            source: &path,
            gate: Some(&gate),
            placement: PlacementFlag::Remote,
            preset: None,
            node_labels: &[],
            mirror: &mirror,
            project: "acme",
        };
        let first = up(&store, &at, &plans).expect("first");
        assert_eq!(steps(&first, "resident_step"), ["proposed_and_approved"; 3]);
        assert_eq!(steps(&first, "mission_step"), ["added"; 3]);
        assert_eq!(steps(&first, "backlog_objectives"), ["0", "1", "0"]);
        let roster = store.resident_roster().unwrap();
        let approved: Vec<_> = roster
            .as_array()
            .unwrap()
            .iter()
            .map(|r| {
                (
                    r["name"].as_str().unwrap_or(""),
                    r["state"].as_str().unwrap_or(""),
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
        let missions = store.objective_missions().unwrap();
        assert_eq!(missions.as_array().unwrap().len(), 3);
        assert_core_mission(missions.as_array().unwrap(), &path, &gate);

        let second = up(&store, &at, &plans).expect("second");
        assert_eq!(steps(&second, "resident_step"), ["kept"; 3]);
        assert_eq!(steps(&second, "mission_step"), ["kept"; 3]);
        assert_eq!(steps(&second, "backlog_objectives"), ["0", "1", "0"]);
        assert_eq!(steps(&second, "mission"), steps(&first, "mission"));
        assert_eq!(counts(&store), (3, 3));
        assert_core_mission(
            store.objective_missions().unwrap().as_array().unwrap(),
            &path,
            &gate,
        );

        let (other, other_mirror) = source_with_registry(&dir.join("other"));
        let err = up(
            &store,
            &Up {
                source: &other,
                mirror: &other_mirror,
                placement: PlacementFlag::Local,
                ..at
            },
            &plans,
        )
        .unwrap_err();
        assert!(err.contains(&path) && err.contains("acme_core_runtime"));
        assert_eq!(counts(&store), (3, 3));
    }

    #[test]
    fn project_up_dry_run_bare_source_contract() {
        // Dry run on a bare source.
        let dry_schema = spawn_postgres::testing::TestSchema::new("project_plan_dry");
        let dry_store = dry_schema.store();
        let d_dry = TestScratch::new("project", "dry");
        let (work, _) = source_with_registry(&d_dry);
        let bare = d_dry.join("acme.git").display().to_string();
        crate::sources::test_git(&["clone", "-q", "--bare", &work, &bare]).expect("bare");
        let g_dry = d_dry.join("gate");
        std::fs::create_dir_all(&g_dry).unwrap();
        std::fs::write(g_dry.join("check-features.sh"), "#!/bin/sh\n").unwrap();
        let g_dry_s = g_dry.display().to_string();
        let reg_plans = plan(&parse_reg(registry_json("Acme")), "acme").unwrap();
        let report = up(
            &dry_store,
            &Up {
                source: &bare,
                gate: Some(&g_dry_s),
                placement: PlacementFlag::Local,
                preset: None,
                node_labels: &[],
                mirror: std::path::Path::new(&bare),
                project: "acme",
            },
            &reg_plans,
        )
        .unwrap();
        let mission = report["domains"][0]["mission"].as_i64().unwrap();
        let dry = super::super::frontier::plan_mission(
            &dry_store,
            mission,
            true,
            crate::serve::feature_map::read_map,
        )
        .unwrap();
        let brief = dry["snapshot"].as_str().unwrap();
        let contract = dry["contract"].to_string();
        assert_eq!(
            (dry["mission"].as_i64(), dry["head"].as_str().map(str::len)),
            (Some(mission), Some(40))
        );
        assert!(
            brief.len() <= 3500
                && brief.contains("from 1 on")
                && brief.contains("docs/feature-map/backlog/core-runtime")
                && contract.contains("features")
                && contract.contains("registry.json")
        );
        for m in dry_store.objective_missions().unwrap().as_array().unwrap() {
            assert_eq!(m["tasks"], json!([]));
        }
    }

    #[test]
    fn project_up_unreadable_and_configure_contract() {
        let reg_plans = plan(&parse_reg(registry_json("Acme")), "acme").unwrap();
        // Unreadable source / mirror writes nothing.
        let read_schema = spawn_postgres::testing::TestSchema::new("project_reads");
        let read_store = read_schema.store();
        let d_rd = TestScratch::new("project", "reads");
        let (p_rd, m_rd) = source_with_registry(&d_rd);
        let g_rd = d_rd.join("gate").display().to_string();
        let base_up = Up {
            source: &p_rd,
            gate: Some(&g_rd),
            placement: PlacementFlag::Local,
            preset: None,
            node_labels: &[],
            mirror: &m_rd,
            project: "acme",
        };
        let err = up(
            &read_store,
            &Up {
                source: "https://example.invalid/acme.git",
                ..base_up
            },
            &reg_plans,
        )
        .unwrap_err();
        assert!(err.contains("absolute directory") && counts(&read_store) == (0, 0));
        std::fs::remove_dir_all(d_rd.join("acme/.git/objects")).unwrap();
        assert!(
            !up(&read_store, &base_up, &reg_plans)
                .unwrap_err()
                .is_empty()
        );
        assert_eq!(counts(&read_store), (0, 0));

        // Mission configure backlog & placement schema rules.
        let sourced = read_store
            .mission_add("acme: Core", &json!(["/srv/acme"]), "human")
            .unwrap();
        let bare_m = read_store
            .mission_add("scratch", &json!([]), "human")
            .unwrap();
        let configure = |m: i64, backlog: &str, placement: Option<&str>| {
            let res = if m == bare_m { "scratch" } else { "acme_core" };
            let mut obj = json!({"backlog": backlog, "resident": res});
            if let Some(p) = placement {
                obj["placement"] = json!(p);
            }
            read_store.mission_configure(m, Some("/srv/gate"), "gate", None, Some(&obj), &[])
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
        assert!(configure(bare_m, "rsi/backlog/core", None).is_err());
        assert!(configure(bare_m, "/srv/acme/rsi/backlog", None).is_ok());

        let pinned_plans = plan(&parse_reg(registry_json("Pinned")), "pinned").unwrap();
        let pin_dir = TestScratch::new("project", "pinned_preset");
        let (pin_src, pin_mirror) = source_with_registry(&pin_dir);
        let pin_gate = pin_dir.join("gate").display().to_string();
        let labels = vec!["gpu:lavapipe".to_string(), "n252".to_string()];
        let report = up(
            &read_store,
            &Up {
                source: &pin_src,
                gate: Some(&pin_gate),
                placement: PlacementFlag::Remote,
                preset: Some("kimi-k3-flash"),
                node_labels: &labels,
                mirror: &pin_mirror,
                project: "pinned",
            },
            &pinned_plans,
        )
        .expect("project up with preset and node_labels");
        assert_eq!(steps(&report, "mission_step"), ["added"; 3]);
        let ms = read_store.objective_missions().unwrap();
        let m = ms
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["objectives"]["resident"] == "pinned_web")
            .expect("pinned_web mission");
        assert_eq!(m["objectives"]["preset"], json!("kimi-k3-flash"));
        let mid = m["id"].as_i64().expect("mission id");
        let full = read_store.mission_by_id(mid).unwrap().expect("mission row");
        assert_eq!(full["node_labels"], json!(["gpu:lavapipe", "n252"]));
    }
}

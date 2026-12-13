//! The continuous frontier planner. A domain mission whose backlog holds no
//! executable open objective ([`executable`]: none, or each one's check
//! missing from the gate, [`super::gaps`]) while a capability of its
//! domain is `undefined` or `unproven` gets one stateless `planner` task:
//! ephemeral, strictly `l3`, no objective (no forked or prior work),
//! briefed with a bounded [`snapshot`], which names the broken objectives
//! for it to repair. Guards, in [`ready`] and [`plan_stalled`]: (1) a
//! backlog under [`FEATURE_BACKLOGS`]; (2) not halted or paused; (3)
//! nothing in flight on the source; (4) no planner task at main's head yet;
//! (5) not [`stuck`]; (6) that stall; (7) a gate holding
//! `check-features.sh`. (5) and (7) alert once, cleared ([`clear_resolved`])
//! when resolved or the mission closes; `spawn project plan`
//! ([`plan_mission`]) skips (5, 6).

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::Path;
use std::sync::{Mutex, PoisonError};

use serde_json::{Value, json};
use spawn_core::feature_coverage::{FeatureRegistry, IntentClause};
use spawn_postgres::PostgresStore;

use super::gaps::gate_gap;
use super::{FEATURE_BACKLOGS, Landing, Outcome, Task, assignable, is_open, task_of};
use crate::feature_inventory::DEFAULT_REGISTRY_REL as REGISTRY;

const AGENT: &str = "agent_worker_planner_";
const SNAPSHOT_MAX: usize = 3500;
const ROOT_INTENT_MAX: usize = 900;
const STUCK_AFTER: usize = 3;
const GATE_CHECK: &str = "check-features.sh";
const ALERT_KIND: &str = "frontier_planner_stuck";

type Answer = Result<Value, String>;

/// The feature map read (`serve::feature_map::read_map`), injected by the
/// entrypoint so mission dispatch does not depend on the HTTP API.
pub(crate) type MapReader = fn(&PostgresStore, Option<i64>, usize) -> Answer;

/// `source:mission:head`s settled (an empty frontier, or stuck): not read
/// again until main moves, `read_map` being no per-pass read.
static SETTLED: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());

/// A mission past guards (1) to (4), its backlog at main and its landings.
struct Planned<'a> {
    mission: &'a Value,
    id: i64,
    head: String,
    backlog: String,
    tasks: Vec<Task>,
    landings: Vec<Landing>,
    /// The registry's root intent clauses at main (Rule ①), if declared.
    intent: Vec<IntentClause>,
    /// The open objectives the fleet may be given whose check the gate
    /// lacks, each with the missing script ([`gate_gap`]).
    gaps: BTreeMap<u32, String>,
}

/// Plan each due mission (`spawn integrate`, after the feature sync), and
/// the errors it logged. A source planned this pass is busy for the rest:
/// the board read is stale, a sibling's planner would collide on its leases.
pub(crate) fn plan_due(
    store: &PostgresStore,
    cas: Option<&str>,
    read_map: MapReader,
) -> Vec<String> {
    let mut errors = Vec::new();
    let mut log = |error: String| {
        eprintln!("integrate: frontier planner: {error}");
        errors.push(error);
    };
    let (missions, blockers) = match board(store) {
        Ok(board) => board,
        Err(error) => {
            log(error);
            return errors;
        }
    };
    clear_resolved(store, &missions, &mut log);
    let mut busy_sources = BTreeSet::new();
    for mission in &missions {
        let source = str_of(&mission["sources"][0]).to_string();
        if !source.is_empty() && busy_sources.contains(&source) {
            continue;
        }
        let Ok(at) = ready(store, &missions, &blockers, mission) else {
            continue;
        };
        match plan_stalled(store, &at, cas, read_map) {
            Ok(true) => _ = busy_sources.insert(source),
            Ok(false) => {}
            Err(error) => log(format!("mission {}: {error}", at.id)),
        }
    }
    errors
}

/// `spawn project plan --mission N [--dry-run]`: a dry run writes nothing.
pub(crate) fn plan_mission(
    store: &PostgresStore,
    id: i64,
    dry_run: bool,
    read_map: MapReader,
) -> Answer {
    let (missions, blockers) = board(store)?;
    let mission = missions.iter().find(|mission| mission["id"] == id);
    let mission = mission.ok_or("no such open mission")?;
    let at = ready(store, &missions, &blockers, mission)?;
    gate_missing(at.mission).map_or(Ok(()), Err)?;
    let brief = snapshot(&at, &frontier(store, &at, read_map)?, &outcomes(store, id)?);
    if dry_run {
        let (head, contract) = (&at.head, contract(&at));
        return Ok(json!({"mission": id, "head": head, "snapshot": brief, "contract": contract}));
    }
    dispatch(store, &at, &brief, None)
}

fn text(error: impl std::fmt::Display) -> String {
    error.to_string()
}

fn str_of(value: &Value) -> &str {
    value.as_str().unwrap_or_default()
}

fn board(store: &PostgresStore) -> Result<(Vec<Value>, Value), String> {
    let missions = store.feature_missions().map_err(text)?;
    let blockers = store.mission_blockers().map_err(text)?;
    Ok((missions.as_array().cloned().unwrap_or_default(), blockers))
}

fn ready<'a>(
    store: &PostgresStore,
    missions: &[Value],
    blockers: &Value,
    mission: &'a Value,
) -> Result<Planned<'a>, String> {
    let id = mission["id"].as_i64().ok_or("a mission without an id")?;
    let backlog = super::mirror_directory(str_of(&mission["objectives"]["backlog"]))?;
    if Path::new(&backlog).parent() != Some(Path::new(FEATURE_BACKLOGS)) {
        return Err(format!("backlog {backlog} is not in {FEATURE_BACKLOGS}"));
    }
    let blocked = |b: &Value| b["id"] == id && (b["halt"].is_object() || b["paused"].is_object());
    if blockers.as_array().into_iter().flatten().any(blocked) {
        return Err(format!("mission {id} is halted or paused"));
    }
    let source = str_of(&mission["sources"][0]);
    let busy = |o: &Value| o["sources"][0] == source && tasks(o).any(|t| in_flight(t, o));
    if missions.iter().any(busy) {
        return Err(format!("a task on {source} is in flight"));
    }
    let head = crate::dispatch::digest::read_local_main(source)?.ok_or("no local main")?;
    if tasks(mission).any(|task| planner(task) && task["chain"]["base_commit"] == head.as_str()) {
        return Err(format!("mission {id} was planned at {head} already"));
    }
    let blobs = crate::sources::main_blobs(Path::new(source), &backlog, ".json")?;
    let tasks = blobs.iter().map(|(path, text)| task_of(text, path));
    let tasks: Vec<Task> = tasks.collect::<Result<_, _>>()?;
    let landings = store.objective_landings(id).map_err(text)?;
    let landings: Vec<Landing> = serde_json::from_value(landings).map_err(text)?;
    let registry = crate::sources::main_blob(Path::new(source), REGISTRY)?;
    let registry = registry.and_then(|text| serde_json::from_str::<FeatureRegistry>(&text).ok());
    let gate = Path::new(str_of(&mission["gate"]));
    let gap = |task: &Task| Some((task.id, gate_gap(task, registry.as_ref()?, gate)?));
    let open = tasks.iter().filter(|task| assignable(task, &landings));
    let gaps = open.filter_map(gap).collect();
    Ok(Planned {
        mission,
        id,
        head,
        backlog,
        tasks,
        landings,
        intent: registry.map(|registry| registry.intent).unwrap_or_default(),
        gaps,
    })
}

/// Guards (5) to (7), then the planner task: whether one was assigned.
fn plan_stalled(
    store: &PostgresStore,
    at: &Planned<'_>,
    cas: Option<&str>,
    read_map: MapReader,
) -> Result<bool, String> {
    let (id, head) = (at.id, &at.head);
    let settled = format!("{}:{id}:{head}", str_of(&at.mission["sources"][0]));
    let mut seen = SETTLED.lock().map_err(text)?;
    if seen.contains(&settled) || executable(at) {
        return Ok(false);
    }
    let features = frontier(store, at, read_map)?;
    let (stalled, stuck) = (features.iter().any(open), stuck(at.mission));
    if !stalled || stuck {
        seen.insert(settled);
    }
    drop(seen);
    if !stalled {
        return Ok(false);
    }
    let stuck = stuck.then(|| (format!("stuck at {head}"), head.clone()));
    let gate = || gate_missing(at.mission).map(|why| (why, "gate".to_string()));
    if let Some((why, tag)) = stuck.or_else(gate) {
        return fire_alert(store, id, &tag, &why).map(|_| false);
    }
    let brief = snapshot(at, &features, &outcomes(store, id)?);
    let task = dispatch(store, at, &brief, cas)?["task"].clone();
    let repair = if at.gaps.is_empty() { "" } else { " (repair)" };
    println!("integrate: frontier planner{repair}: mission {id}: task {task} at {head}");
    Ok(true)
}

/// Fire mission `id`'s alert `tag` unless one is open: a cleared key never
/// fires again, so a recurrence is `<key>:<n>`. Whether it fired.
fn fire_alert(store: &PostgresStore, id: i64, tag: &str, why: &str) -> Result<bool, String> {
    let prefix = format!("frontier_planner:{id}:{tag}");
    let rows = store.alert_rows_of(&[ALERT_KIND]).map_err(text)?;
    let ours = |row: &&Value| {
        let rest = str_of(&row["key"]).strip_prefix(&prefix);
        rest.is_some_and(|n| n.is_empty() || n.starts_with(':'))
    };
    let ours: Vec<&Value> = rows.iter().filter(ours).collect();
    if ours.iter().any(|row| row["state"] == "open") {
        return Ok(false);
    }
    let key = match ours.len() {
        0 => prefix,
        prior => format!("{prefix}:{}", prior + 1),
    };
    let alert = json!({"type": "alert.fired", "kind": "frontier_planner_stuck", "key": key,
        "subject": format!("mission #{id}"), "text": format!("mission {id}: frontier planner: {why}")});
    match store.alert_record(&alert).map_err(text) {
        Ok(_) => Ok(true),
        Err(error) if error.contains("was already fired") => Ok(false),
        Err(error) => Err(error),
    }
}

/// What a `frontier_planner_stuck` alert is about: the gate, or main's head.
#[derive(Clone, Copy)]
enum StuckAlert<'a> {
    Gate,
    Head(&'a str),
}

/// `frontier_planner:<id>:<gate|head>[:<n>]`'s mission and subject.
fn parse_alert_key(key: &str) -> Option<(i64, StuckAlert<'_>)> {
    let mut parts = key.strip_prefix("frontier_planner:")?.split(':');
    let id = parts.next()?.parse().ok()?;
    let tag = parts.next().filter(|tag| !tag.is_empty())?;
    let nth = parts.next().is_none_or(|n| n.parse::<u32>().is_ok()) && parts.next().is_none();
    let kind = match tag {
        "gate" => StuckAlert::Gate,
        head => StuckAlert::Head(head),
    };
    nth.then_some((id, kind))
}

/// Guard (1) alone, as [`ready`] reads it.
fn is_domain_backlog(mission: &Value) -> bool {
    let backlog = super::mirror_directory(str_of(&mission["objectives"]["backlog"]));
    backlog.is_ok_and(|b| Path::new(&b).parent() == Some(Path::new(FEATURE_BACKLOGS)))
}

/// Why mission `id`'s open alert is resolved (`mission` being `None` once
/// closed), and its evidence; `None` while its cause holds.
fn clear_reason(
    id: i64,
    kind: StuckAlert<'_>,
    mission: Option<&Value>,
) -> Option<(&'static str, Value)> {
    let Some(mission) = mission else {
        return Some(("mission closed", json!({"mission": id})));
    };
    if !is_domain_backlog(mission) {
        return Some(("not a domain backlog", json!({})));
    }
    let StuckAlert::Head(alert_head) = kind else {
        let (held, gate) = (gate_missing(mission).is_none(), &mission["gate"]);
        return held.then_some(("gate check present", json!({"gate": gate})));
    };
    let source = str_of(&mission["sources"][0]);
    let cur = crate::dispatch::digest::read_local_main(source).unwrap_or_default();
    if cur.as_deref().is_some_and(|head| head != alert_head) {
        return Some(("main moved", json!({"head": cur})));
    }
    if stuck(mission) {
        return None;
    }
    let mut seen = SETTLED.lock().unwrap_or_else(PoisonError::into_inner);
    seen.remove(&format!("{source}:{id}:{alert_head}"));
    Some(("no longer stuck", json!({})))
}

/// Clear each open alert whose cause is gone, before any mission is planned.
fn clear_resolved(store: &PostgresStore, missions: &[Value], log: &mut impl FnMut(String)) {
    let rows = match store.open_alert_rows_of(&[ALERT_KIND]) {
        Ok(rows) => rows,
        Err(error) => return log(format!("open alerts: {error}")),
    };
    let mission = |id: i64| missions.iter().find(|mission| mission["id"] == id);
    for row in &rows {
        let (key, subject) = (str_of(&row["key"]), str_of(&row["subject"]));
        let resolved =
            parse_alert_key(key).and_then(|(id, kind)| clear_reason(id, kind, mission(id)));
        let Some((reason, mut evidence)) = resolved else {
            continue;
        };
        evidence["reason"] = json!(reason);
        let record = json!({"type": "alert.cleared", "key": key, "kind": ALERT_KIND,
            "subject": subject, "evidence": evidence});
        match store.alert_record(&record) {
            Ok(_) => println!("integrate: frontier planner: cleared {key} ({reason})"),
            Err(error) if error.to_string().contains("is not open") => {}
            Err(error) => log(format!("clear {key}: {error}")),
        }
    }
}

/// Guard (6)'s open work: an objective the dispatcher can assign, its check
/// held by the gate and not after one whose check is missing (however far
/// down the `after` chain): one the fleet could land.
fn executable(at: &Planned<'_>) -> bool {
    let mut blocked: BTreeSet<u32> = at.gaps.keys().copied().collect();
    loop {
        let waits = |task: &&Task| task.after.iter().any(|before| blocked.contains(before));
        let more: Vec<u32> = at.tasks.iter().filter(waits).map(|task| task.id).collect();
        let before = blocked.len();
        blocked.extend(more);
        if blocked.len() == before {
            break;
        }
    }
    let free = |task: &&Task| assignable(task, &at.landings) && !blocked.contains(&task.id);
    at.tasks.iter().any(|task| free(&task))
}

/// The mission's tasks, newest first.
fn tasks(mission: &Value) -> impl Iterator<Item = &Value> {
    mission["tasks"].as_array().into_iter().flatten()
}

/// In flight until landed or cancelled (accepted work until a gate lands it).
fn in_flight(task: &Value, mission: &Value) -> bool {
    match task["state"].as_str() {
        Some("landed" | "cancelled") | None => false,
        Some("accepted") => !mission["gate"].is_null(),
        Some(_) => true,
    }
}

fn planner(task: &Value) -> bool {
    str_of(&task["agent_id"]).starts_with(AGENT)
}

/// Guard (5): the last closed task is a landed planner task that still left
/// no open objective, or the last [`STUCK_AFTER`] are failed planner tasks.
fn stuck(mission: &Value) -> bool {
    let closed = tasks(mission).filter(|task| !in_flight(task, mission));
    let last: Vec<&Value> = closed.take(STUCK_AFTER).collect();
    let failed = |task: &&Value| planner(task) && task["state"] != "landed";
    let empty = matches!(last.first(), Some(task) if planner(task) && !failed(task));
    empty || last.len() == STUCK_AFTER && last.iter().all(failed)
}

/// Guard (7): why the gate cannot judge a planned backlog.
fn gate_missing(mission: &Value) -> Option<String> {
    let gate = str_of(&mission["gate"]);
    let names = crate::gate::scenario_names(Path::new(gate)).unwrap_or_default();
    let held = names.iter().any(|name| name == GATE_CHECK);
    (!held).then(|| format!("gate {gate:?} has no {GATE_CHECK}"))
}

/// The sorted `Gate checks/scenarios:` line naming the mission gate's
/// scripts without `.sh`, clipped to stay bounded.
fn gate_checks(mission: &Value) -> String {
    let gate = Path::new(str_of(&mission["gate"]));
    let names = crate::gate::scenario_names(gate).unwrap_or_default();
    let mut line = String::new();
    for name in names.iter().filter_map(|name| name.strip_suffix(".sh")) {
        if line.len() + name.len() > 600 {
            line.push_str(" ...");
            break;
        }
        line.push(' ');
        line.push_str(name);
    }
    let line = if line.is_empty() { " none" } else { &line };
    format!("Gate checks/scenarios:{line}\n")
}

/// The `Broken objectives:` line (each id and the gate script its check
/// needs and the gate lacks) and the repair rule, both empty with none.
fn repair(gaps: &BTreeMap<u32, String>) -> (String, String) {
    if gaps.is_empty() {
        return (String::new(), String::new());
    }
    let broken: Vec<String> = gaps
        .iter()
        .map(|(id, script)| format!("{id} ({script})"))
        .collect();
    let line = format!(
        "Broken objectives (check missing from the gate): {}\n",
        clip(&broken.join(" "), 300)
    );
    let rule = format!(
        "- repair first: rebind each broken objective's feature `verification.check` in \
         {REGISTRY} to a gate check listed above (you may also edit that unlanded objective's \
         prompt); never touch a landed objective or a `domain`.\n"
    );
    (line, rule)
}

fn outcomes(store: &PostgresStore, id: i64) -> Result<Vec<Outcome>, String> {
    serde_json::from_value(store.objective_outcomes(id).map_err(text)?).map_err(text)
}

/// The domain's capabilities (by `parent` or `contains`, never through
/// another domain), with the single truth `/api/features` derives.
fn frontier(
    store: &PostgresStore,
    at: &Planned<'_>,
    read_map: MapReader,
) -> Result<Vec<Value>, String> {
    let map = read_map(store, Some(at.id), 1)?;
    let nodes = map["missions"][0]["features"].as_array().cloned();
    let nodes = nodes.unwrap_or_default();
    let ours = |id: &&str| super::project::backlog_dir(id).is_ok_and(|dir| dir == at.backlog);
    let domains = nodes.iter().filter(|node| node["kind"] == "domain");
    let mut queue: Vec<&str> = domains.map(|node| str_of(&node["id"])).collect();
    queue.retain(ours);
    let mut held = BTreeSet::new();
    while let Some(parent) = queue.pop() {
        let outer = nodes.iter().find(|node| node["id"] == parent);
        let relations = outer.and_then(|node| node["relations"].as_array());
        let relations = relations.into_iter().flatten();
        let contained = relations
            .filter(|r| r["kind"] == "contains")
            .map(|r| &r["target"]);
        let contained: Vec<&Value> = contained.collect();
        for node in nodes.iter().filter(|node| node["kind"] != "domain") {
            let inside = node["parent"] == parent || contained.contains(&&node["id"]);
            if inside && held.insert(str_of(&node["id"])) {
                queue.push(str_of(&node["id"]));
            }
        }
    }
    let inside = |node: &&Value| held.contains(str_of(&node["id"]));
    Ok(nodes.iter().filter(inside).cloned().collect())
}

fn truth(feature: &Value) -> &str {
    str_of(&feature["single_truth"]["kind"])
}

fn open(feature: &Value) -> bool {
    matches!(truth(feature), "undefined" | "unproven")
}

fn clip(text: &str, chars: usize) -> String {
    let words: Vec<&str> = text.split_whitespace().collect();
    words.join(" ").chars().take(chars).collect()
}

/// The planner's brief, at most [`SNAPSHOT_MAX`] bytes: the mission's intent,
/// rules, truth counts, the frontier by truth and id, closed objectives and
/// latest rejections.
fn snapshot(at: &Planned<'_>, features: &[Value], outcomes: &[Outcome]) -> String {
    let (id, dir, head) = (at.id, &at.backlog, &at.head);
    let landed = at.landings.iter().map(|landing| landing.objective);
    let ids = at.tasks.iter().map(|task| task.id).chain(landed);
    let next = ids.max().unwrap_or(0) + 1;
    let mut counts = BTreeMap::new();
    for truth in features.iter().map(truth) {
        *counts.entry(truth).or_insert(0) += 1;
    }
    let counts = json!(counts);
    let intent = clip(str_of(&at.mission["text"]), 240);
    let intent = if intent.is_empty() {
        intent
    } else {
        format!("Intent: {intent}\n")
    };
    let (anchor, derives) = root_intent(&at.intent);
    let gate = gate_checks(at.mission);
    let (broken, fix) = repair(&at.gaps);
    let kind = if at.gaps.is_empty() { "" } else { " (repair)" };
    let text = format!(
        "Frontier planner{kind}: mission {id}, main {head}.\n{intent}{anchor}{gate}{broken}Append this domain's next \
         objectives as `{dir}/NNN.json` ({{id, title, prompt, feature, after, adt_contract}}). Rules:\n{fix}- ids \
         are append-only, from {next} on; never remove an objective or change one not broken.\n- at most 5 new \
         objectives.\n- plan each objective in order: (1) bind it to a `feature`; (2) define the minimal \
         verifiable scope and its `verification.check` first; (3) state the key ADT details in \
         `adt_contract` (`{{summary, types, invariants}}`) for Owner review and worker execution.\n- \
         never add a `domain` node to {REGISTRY}.\n- each `feature` has a \
         `verification` and an existing production file in {REGISTRY} (you may add both).\n- \
         each `verification.check` names a gate check/scenario listed above (or \
         `{{\"kind\":\"test\",\"command\":\"<test>\"}}` when `check-tests` is listed, proven by its \
         `VERIFIED_TESTS <test>` line); never invent a missing scenario name.\n{derives}- `spawn features check` must pass.\nTruth now: {counts}"
    );
    let closed = at.tasks.iter().filter(|task| !is_open(task, &at.landings));
    let closed: Vec<String> = closed.map(|task| task.id.to_string()).collect();
    let mut tail = format!("\nClosed objectives: {}\n", clip(&closed.join(" "), 400));
    let rejected = outcomes.iter().filter(|o| o.failure().is_some());
    for outcome in rejected.rev().take(5) {
        let (objective, task) = (outcome.objective, outcome.task);
        let reason = clip(outcome.reason.as_deref().unwrap_or("-"), 60);
        let _ = writeln!(tail, "Rejected #{task} (objective {objective}): {reason}");
    }
    let mut frontier: Vec<&Value> = features.iter().filter(|feature| open(feature)).collect();
    frontier.sort_by_key(|f| (truth(f).to_string(), str_of(&f["id"]).to_string()));
    let room = SNAPSHOT_MAX.saturating_sub(text.len() + tail.len() + 40);
    let mut lines = String::new();
    for (shown, feature) in frontier.iter().enumerate() {
        let (truth, id) = (truth(feature), str_of(&feature["id"]));
        let reason = feature["single_truth"]["reason"].as_str();
        let why = reason.map(|why| format!(": {}", clip(why, 80)));
        let line = format!("\n- {truth} {id}{}", why.unwrap_or_default());
        if lines.len() + line.len() > room {
            let _ = write!(lines, "\n({} more not shown)", frontier.len() - shown);
            break;
        }
        lines.push_str(&line);
    }
    text + &lines + &tail
}

/// The bounded `Root intent:` section and its `derives_from` rule bullet,
/// both empty when the registry declares no intent.
fn root_intent(intent: &[IntentClause]) -> (String, &'static str) {
    if intent.is_empty() {
        return (String::new(), "");
    }
    let mut root = "Root intent:".to_string();
    for (shown, clause) in intent.iter().enumerate() {
        let mut line = format!(
            "\n- {}: {}",
            clip(&clause.id, 40),
            clip(&clause.statement, 160)
        );
        if !clause.counterexamples.is_empty() {
            let _ = write!(
                line,
                " (not: {})",
                clip(&clause.counterexamples.join("; "), 120)
            );
        }
        if root.len() + line.len() > ROOT_INTENT_MAX {
            let _ = write!(root, "\n({} more not shown)", intent.len() - shown);
            break;
        }
        root.push_str(&line);
    }
    root.push('\n');
    let rule = "- each capability's `derives_from` names root intent ids (every id covered).\n";
    (root, rule)
}

/// The planner's contract file: registry and backlog leased, `features` check.
fn contract(at: &Planned<'_>) -> Value {
    json!({"goal": format!("Plan the next objectives of `{}` from the feature map", at.backlog),
        "leases": [{"path": {"file": REGISTRY}, "mode": "exclusive"},
                   {"path": {"dir": at.backlog}, "mode": "exclusive"}],
        "invariants": [{"type": "leases_respected"}, {"type": "registry_covers_files"}],
        "acceptance": [{"type": "check", "name": "features"}]})
}

/// Assign the planner task: ephemeral, no objective, strictly `l3`.
fn dispatch(store: &PostgresStore, at: &Planned, brief: &str, cas: Option<&str>) -> Answer {
    let file = crate::coord_cli::ContractFile::of(&contract(at))?;
    let cas = cas.map_or(String::new(), |dir| format!(" --cas-dir {dir}"));
    let id = at.id;
    let spec = format!("--mission {id} --kind ephemeral --worker planner --difficulty l3{cas}");
    let mut words: Vec<String> = spec.split(' ').map(str::to_string).collect();
    words.extend(["--brief".to_string(), brief.to_string()]);
    let flags = crate::Flags::parse_with_switches(&words, &["again", "pin"])?;
    crate::coord_cli::assign_contracted(store, &words, flags, &file, |flags, place| {
        crate::missions::assign_placing(store, flags, place)
    })
}
#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use serde_json::{Value, json};
    use spawn_postgres::PostgresStore;
    use spawn_postgres::testing::TestSchema;

    use super::{
        ALERT_KIND, Planned, REGISTRY, dispatch, fire_alert, plan_due, plan_mission, plan_stalled,
        ready, snapshot, stuck,
    };
    use crate::sources::test_git;

    /// A bare source whose main holds a registry of domain `core` (one
    /// verified capability, one undefined) and `backlog` files, a CAS with
    /// main's snapshot, and a gated mission whose backlog is
    /// `docs/feature-map/backlog/core`, its feature map live at main.
    struct Fixture {
        schema: TestSchema,
        store: PostgresStore,
        dir: PathBuf,
        gate: PathBuf,
        cas: String,
        mission: i64,
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn registry() -> Value {
        let verified = json!({"check": {"kind": "check", "name": "clippy"}});
        json!({"schema_version": 1, "initiative_id": "demo",
            "boundary": {"project_name": "Demo", "description": "demo",
                         "included_categories": [], "exclusions": []},
            "features": [
                {"id": "domain-core", "title": "Core", "kind": "domain", "summary": "core"},
                {"id": "cap-done", "title": "Done", "kind": "capability", "summary": "a",
                 "parent": "domain-core", "files": ["src/a.rs"], "verification": verified},
                {"id": "cap-open", "title": "Open", "kind": "capability", "summary": "b",
                 "parent": "domain-core", "files": ["src/b.rs"]},
                {"id": "domain-web", "title": "Web", "kind": "domain", "summary": "web"},
                {"id": "cap-web", "title": "Page", "kind": "capability", "summary": "c",
                 "parent": "domain-web", "files": ["src/c.rs"]}]})
    }

    impl Fixture {
        fn new(case: &str, backlog: &[(&str, Value)]) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "spawn-frontier-{case}-{}-{:?}",
                std::process::id(),
                std::thread::current().id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            let (seed, bare) = (dir.join("seed"), dir.join("source.git"));
            let gate = dir.join("gate");
            let cas = dir.join("ws/.d6/cas");
            let text = serde_json::to_string_pretty(&registry()).expect("registry");
            let mut files = vec![
                ("src/a.rs".to_string(), "pub fn a() {}\n".to_string()),
                ("src/b.rs".to_string(), "pub fn b() {}\n".to_string()),
                ("src/c.rs".to_string(), "pub fn c() {}\n".to_string()),
                (REGISTRY.to_string(), text.clone()),
            ];
            for (name, body) in backlog {
                files.push((
                    format!("docs/feature-map/backlog/core/{name}"),
                    body.to_string(),
                ));
            }
            for (path, body) in &files {
                std::fs::create_dir_all(seed.join(path).parent().expect("dir")).expect("dir");
                std::fs::write(seed.join(path), body).expect("file");
            }
            std::fs::create_dir_all(&gate).expect("gate");
            std::fs::write(gate.join("check-features.sh"), "#!/bin/sh\n").expect("check");
            let _ = spawn_cas::Store::open(&cas).expect("cas");
            let (seed, bare) = (seed.display().to_string(), bare.display().to_string());
            test_git(&["init", "-q", "-b", "main", &seed]).expect("init");
            test_git(&["-C", &seed, "add", "-A"]).expect("add");
            test_git(&["-C", &seed, "commit", "-q", "-m", "v1"]).expect("commit");
            test_git(&["clone", "-q", "--bare", &seed, &bare]).expect("bare");
            let head = test_git(&["-C", &bare, "rev-parse", "main"]).expect("head");
            let head = head.trim();
            let schema = TestSchema::new(case);
            let store = schema.store();
            let snap = spawn_core::coord::Sha256::of(head.as_bytes()).to_string();
            store
                .record_snapshot(&snap, head, &snap, &[], &bare, 1_000)
                .expect("snapshot");
            store
                .resident_propose("core_res", "charter")
                .expect("propose");
            store.resident_approve("core_res").expect("approve");
            let mission = store
                .mission_add("Demo: Core", &json!([bare]), "human")
                .expect("mission");
            let objectives = json!({"backlog": "docs/feature-map/backlog/core",
                                    "resident": "core_res", "workers": 1});
            store
                .mission_configure(
                    mission,
                    Some(&gate.display().to_string()),
                    "gate",
                    None,
                    Some(&objectives),
                    &[],
                )
                .expect("configure");
            store
                .feature_map_upsert(mission, head, REGISTRY, Some(&text), &json!({}), true, None)
                .expect("live map");
            Self {
                schema,
                store,
                dir,
                gate,
                cas: cas.display().to_string(),
                mission,
            }
        }

        fn missions(&self) -> (Vec<Value>, Value) {
            let missions = self.store.feature_missions().expect("missions");
            let blockers = self.store.mission_blockers().expect("blockers");
            (missions.as_array().cloned().unwrap_or_default(), blockers)
        }

        /// One planner pass over the mission: the guards' refusal, if one.
        fn pass(&self) -> Result<bool, String> {
            let (missions, blockers) = self.missions();
            let mission = missions
                .iter()
                .find(|m| m["id"] == self.mission)
                .expect("it");
            let planned = ready(&self.store, &missions, &blockers, mission)?;
            plan_stalled(
                &self.store,
                &planned,
                Some(&self.cas),
                crate::serve::feature_map::read_map,
            )
        }

        fn tasks(&self) -> Vec<Value> {
            let (missions, _) = self.missions();
            let mission = missions.into_iter().find(|m| m["id"] == self.mission);
            mission
                .and_then(|m| m["tasks"].as_array().cloned())
                .unwrap_or_default()
        }

        fn count(&self, sql: &str) -> i64 {
            let mut client =
                postgres::Client::connect(self.schema.url(), postgres::NoTls).expect("admin");
            client
                .batch_execute(&format!("set search_path to {}", self.schema.name()))
                .expect("search path");
            client.query_one(sql, &[]).expect("count").get(0)
        }

        fn alerts(&self) -> i64 {
            self.count("select count(*) from spawn_alerts where kind = 'frontier_planner_stuck'")
        }

        /// One `plan_due` pass: the errors it logged.
        fn due(&self) -> Vec<String> {
            plan_due(
                &self.store,
                Some(&self.cas),
                crate::serve::feature_map::read_map,
            )
        }

        /// Each frontier alert's key and state, the reason it was cleared.
        fn alert_states(&self) -> Vec<(String, String, Value)> {
            let rows = self.store.alert_rows_of(&[ALERT_KIND]).expect("alerts");
            rows.iter()
                .map(|row| {
                    let key = row["key"].as_str().unwrap_or_default().to_string();
                    let state = row["state"].as_str().unwrap_or_default().to_string();
                    (key, state, row["cleared_evidence"]["reason"].clone())
                })
                .collect()
        }

        /// Break (`false`) or restore the gate's `check-features.sh`.
        fn gate_check(&self, held: bool) {
            let check = self.gate.join("check-features.sh");
            if held {
                std::fs::write(check, "#!/bin/sh\n").expect("check");
            } else {
                std::fs::remove_file(check).expect("no check");
            }
        }
    }

    /// An open gate alert clears once the gate holds `check-features.sh`,
    /// even while the mission is paused, which still dispatches nothing.
    #[test]
    fn a_gate_alert_clears_once_the_check_is_back_even_paused() {
        let fix = Fixture::new("frontier_clear_gate", &[]);
        let key = format!("frontier_planner:{}:gate", fix.mission);
        fix.gate_check(false);
        assert!(fix.due().is_empty());
        assert_eq!(
            fix.alert_states(),
            [(key.clone(), "open".into(), Value::Null)]
        );
        fix.store
            .mission_pause(fix.mission, Some("owner"))
            .expect("pause");
        fix.gate_check(true);
        assert!(fix.due().is_empty());
        let cleared = (key, "cleared".into(), json!("gate check present"));
        assert_eq!(fix.alert_states(), [cleared]);
        assert!(fix.tasks().is_empty());
    }

    /// A gate broken again after its alert cleared fires a second alert,
    /// `<key>:2`, which clears in turn once the check is back.
    #[test]
    fn a_gate_broken_again_fires_a_second_alert_that_clears() {
        let fix = Fixture::new("frontier_refire_gate", &[]);
        let key = format!("frontier_planner:{}:gate", fix.mission);
        for round in [key.clone(), format!("{key}:2")] {
            fix.gate_check(false);
            assert!(fix.due().is_empty());
            let states = fix.alert_states();
            assert_eq!(
                states.last().map(|s| (&s.0, s.1.as_str())),
                Some((&round, "open"))
            );
            fix.store.mission_pause(fix.mission, None).expect("pause");
            fix.gate_check(true);
            assert!(fix.due().is_empty());
            assert!(fix.alert_states().iter().all(|s| s.1 == "cleared"));
            fix.store.mission_resume(fix.mission).expect("resume");
        }
        assert_eq!(fix.alerts(), 2);
    }

    /// A dropped mission's open alert clears, its cause gone with it.
    #[test]
    fn a_dropped_missions_alert_clears() {
        let fix = Fixture::new("frontier_clear_closed", &[]);
        fix.gate_check(false);
        assert!(fix.due().is_empty());
        fix.store
            .mission_close(fix.mission, "dropped", "gone")
            .expect("drop");
        assert!(fix.due().is_empty());
        let key = format!("frontier_planner:{}:gate", fix.mission);
        let cleared = (key, "cleared".into(), json!("mission closed"));
        assert_eq!(fix.alert_states(), [cleared]);
    }

    /// An alert stuck at main's head clears once main moves on.
    #[test]
    fn a_stuck_alert_clears_once_main_moves() {
        let fix = Fixture::new("frontier_clear_head", &[]);
        let bare = fix.dir.join("source.git").display().to_string();
        let seed = fix.dir.join("seed").display().to_string();
        let head = test_git(&["-C", &bare, "rev-parse", "main"]).expect("head");
        let head = head.trim();
        let fire = || fire_alert(&fix.store, fix.mission, head, "stuck");
        assert_eq!(fire(), Ok(true));
        assert_eq!(fire(), Ok(false), "open already");
        fix.store.mission_pause(fix.mission, None).expect("pause");
        std::fs::write(fix.dir.join("seed/src/d.rs"), "pub fn d() {}\n").expect("file");
        test_git(&["-C", &seed, "add", "-A"]).expect("add");
        test_git(&["-C", &seed, "commit", "-q", "-m", "v2"]).expect("commit");
        test_git(&["-C", &seed, "push", "-q", &bare, "main"]).expect("push");
        assert!(fix.due().is_empty());
        let key = format!("frontier_planner:{}:{head}", fix.mission);
        let cleared = (key, "cleared".into(), json!("main moved"));
        assert_eq!(fix.alert_states(), [cleared]);
    }

    /// A stalled domain (no open objective, an undefined and an unproven
    /// capability) gets one stateless planner: ephemeral, no objective,
    /// strictly `l3`, its contract leasing the registry and the backlog.
    /// Its task in flight keeps the source busy (3); cancelled, main's head
    /// is planned once only (4).
    #[test]
    fn a_stalled_domain_gets_one_stateless_l3_planner_per_head() {
        let fix = Fixture::new("frontier_due", &[]);
        crate::grading::init_topdown(&fix.store, false, None).expect("catalog");
        assert!(fix.pass().expect("planned"));
        let tasks = fix.tasks();
        assert_eq!(tasks.len(), 1, "{tasks:#?}");
        let task = &tasks[0];
        assert_eq!(task["kind"], "ephemeral");
        assert!(task["objective"].is_null(), "{task:#}");
        assert!(
            task["agent_id"]
                .as_str()
                .is_some_and(|a| a.starts_with(super::AGENT))
        );
        assert!(
            task["brief"]
                .as_str()
                .is_some_and(|b| b.starts_with("Frontier planner"))
        );
        let id = task["id"].as_i64().expect("id");
        let sql = format!("select count(*) from mission_tasks where id = {id} and difficulty = 3");
        assert_eq!(fix.count(&sql), 1, "routed at l3");
        let held = fix
            .store
            .task_contract_held(id)
            .expect("q")
            .expect("a contract");
        let leases = serde_json::to_string(&held.contract.leases).expect("leases");
        assert!(
            leases.contains(REGISTRY) && leases.contains("backlog/core"),
            "{leases}"
        );
        let error = fix.pass().expect_err("its task is in flight");
        assert!(error.contains("in flight"), "{error}");
        fix.store.task_cancel(id).expect("cancel");
        let error = fix.pass().expect_err("planned at this head");
        assert!(error.contains("already"), "{error}");
        assert_eq!(fix.tasks().len(), 1);
    }

    /// `l3` is routed strictly: with no `l3` preset in the catalog the
    /// planner is refused, never placed on a weaker one, and no task stays.
    #[test]
    fn a_catalog_without_l3_refuses_the_planner() {
        let fix = Fixture::new("frontier_no_l3", &[]);
        let (missions, blockers) = fix.missions();
        let mission = missions
            .iter()
            .find(|m| m["id"] == fix.mission)
            .expect("it");
        let planned = ready(&fix.store, &missions, &blockers, mission).expect("ready");
        let error = dispatch(&fix.store, &planned, "brief", Some(&fix.cas)).expect_err("no l3");
        assert!(error.contains("agent grading"), "{error}");
        assert!(fix.tasks().is_empty());
    }

    /// An open objective is no stall (6); a gate without
    /// `check-features.sh` (7) alerts once and plans nothing, also by hand.
    #[test]
    fn open_work_and_a_gate_without_the_features_check_plan_nothing() {
        let objective = json!({"id": 1, "title": "Done", "prompt": "p", "feature": "cap-done"});
        let fix = Fixture::new("frontier_open", &[("001.json", objective)]);
        std::fs::write(fix.gate.join("check-clippy.sh"), "#!/bin/sh\n").expect("its check");
        fix.pass().expect("not stalled");
        assert!(fix.tasks().is_empty());
        let fix = Fixture::new("frontier_gate", &[]);
        std::fs::remove_file(fix.gate.join("check-features.sh")).expect("no check");
        fix.pass().expect("alerted");
        fix.pass().expect("alerted again");
        assert_eq!(fix.alerts(), 1);
        assert!(fix.tasks().is_empty());
        let error = plan_mission(
            &fix.store,
            fix.mission,
            true,
            crate::serve::feature_map::read_map,
        )
        .expect_err("no check");
        assert!(error.contains("check-features.sh"), "{error}");
    }

    /// Open objectives whose check the gate lacks (`cap-done`'s clippy), or
    /// that come after one (objective 2, however its own check), are no
    /// open work: one stateless repair planner is dispatched per head,
    /// briefed with the broken objectives and the repair rule.
    #[test]
    fn objectives_whose_check_the_gate_lacks_get_one_repair_planner() {
        let broken = json!({"id": 1, "title": "Done", "prompt": "p", "feature": "cap-done"});
        let after = json!({"id": 2, "title": "Open", "prompt": "p", "feature": "cap-open",
                           "after": [1]});
        let fix = Fixture::new(
            "frontier_repair",
            &[("001.json", broken), ("002.json", after)],
        );
        crate::grading::init_topdown(&fix.store, false, None).expect("catalog");
        let read_map = crate::serve::feature_map::read_map;
        let dry = plan_mission(&fix.store, fix.mission, true, read_map).expect("dry run");
        let brief = dry["snapshot"].as_str().unwrap_or_default();
        assert!(brief.len() <= super::SNAPSHOT_MAX, "{}", brief.len());
        assert!(
            brief.starts_with("Frontier planner (repair): mission"),
            "{brief}"
        );
        assert!(
            brief.contains(
                "Gate checks/scenarios: check-features\nBroken objectives (check missing from \
                 the gate): 1 (check-clippy.sh)\nAppend"
            ),
            "{brief}"
        );
        assert!(
            brief.contains("Rules:\n- repair first: rebind each broken objective's"),
            "{brief}"
        );
        assert!(
            brief.contains(r#"`{"kind":"test","command":"<test>"}` when `check-tests`"#),
            "{brief}"
        );
        assert!(
            brief.contains("{id, title, prompt, feature, after, adt_contract}"),
            "{brief}"
        );
        assert!(
            brief.contains("plan each objective in order")
                && brief.contains("{summary, types, invariants}"),
            "{brief}"
        );
        assert!(fix.pass().expect("repair planned"));
        let tasks = fix.tasks();
        assert_eq!(tasks.len(), 1, "{tasks:#?}");
        let id = tasks[0]["id"].as_i64().expect("id");
        assert!(
            tasks[0]["brief"]
                .as_str()
                .is_some_and(|b| b.starts_with("Frontier planner (repair)"))
        );
        fix.store.task_cancel(id).expect("cancel");
        let error = fix.pass().expect_err("one repair per head");
        assert!(error.contains("already"), "{error}");
    }

    /// Guards (1) to (3) read the board alone.
    #[test]
    fn scope_halts_and_busy_sources_are_refused() {
        let fix = Fixture::new("frontier_scope", &[]);
        let none = json!([]);
        for backlog in [
            "/abs/backlog",
            "rsi/backlog",
            "docs/feature-map/backlog/../x",
        ] {
            let mission = json!({"id": 9, "objectives": {"backlog": backlog}});
            let error = ready(&fix.store, &[], &none, &mission)
                .map(|_| ())
                .expect_err(backlog);
            assert!(error.contains("backlog"), "{error}");
        }
        let mission = json!({"id": 9, "sources": ["/src"],
                             "objectives": {"backlog": "docs/feature-map/backlog/core"}});
        let paused = json!([{"id": 9, "paused": {"reason": "owner"}}]);
        let error = ready(&fix.store, &[], &paused, &mission)
            .map(|_| ())
            .expect_err("paused");
        assert!(error.contains("halted or paused"), "{error}");
        let busy = json!({"id": 8, "sources": ["/src"], "tasks": [{"state": "delivered"}]});
        let error = ready(&fix.store, &[busy], &none, &mission)
            .map(|_| ())
            .expect_err("busy");
        assert!(error.contains("in flight"), "{error}");
    }

    /// Two stalled sibling missions on one source (`core` and `web`): one
    /// pass plans one of them only, the other's leases would overlap.
    #[test]
    fn one_pass_plans_one_of_two_stalled_siblings_on_a_source() {
        let fix = Fixture::new("frontier_siblings", &[]);
        crate::grading::init_topdown(&fix.store, false, None).expect("catalog");
        let bare = fix.dir.join("source.git").display().to_string();
        let head = test_git(&["-C", &bare, "rev-parse", "main"]).expect("head");
        let text = serde_json::to_string_pretty(&registry()).expect("registry");
        let store = &fix.store;
        store
            .resident_propose("web_res", "charter")
            .expect("propose");
        store.resident_approve("web_res").expect("approve");
        let web = store.mission_add("Demo: Web", &json!([bare]), "human");
        let web = web.expect("mission");
        let objectives = json!({"backlog": "docs/feature-map/backlog/web",
                                "resident": "web_res", "workers": 1});
        let gate = fix.gate.display().to_string();
        store
            .mission_configure(web, Some(&gate), "gate", None, Some(&objectives), &[])
            .expect("configure");
        store
            .feature_map_upsert(
                web,
                head.trim(),
                REGISTRY,
                Some(&text),
                &json!({}),
                true,
                None,
            )
            .expect("live map");
        let errors = plan_due(
            &fix.store,
            Some(&fix.cas),
            crate::serve::feature_map::read_map,
        );
        assert!(errors.is_empty(), "{errors:?}");
        let (missions, _) = fix.missions();
        let planned = missions.iter().flat_map(super::tasks);
        assert_eq!(planned.count(), 1, "{missions:#?}");
    }

    /// Guard (5): three planner tasks in a row that did not land, or a
    /// landed one that left no open objective, stop the planner.
    #[test]
    fn a_planner_that_keeps_failing_or_plans_nothing_is_stuck() {
        let task = |state: &str, planner: bool| {
            let agent = if planner {
                "agent_worker_planner_1"
            } else {
                "agent_worker_x_1"
            };
            json!({"state": state, "agent_id": agent})
        };
        let mission = |tasks: Vec<Value>| json!({"gate": "/g", "tasks": tasks});
        let failed = vec![task("cancelled", true); 3];
        assert!(stuck(&mission(failed.clone())));
        assert!(stuck(&mission(vec![task("landed", true)])));
        assert!(!stuck(&mission(failed[..2].to_vec())));
        let mixed = vec![
            task("cancelled", true),
            task("landed", false),
            task("cancelled", true),
        ];
        assert!(!stuck(&mission(mixed)));
        let flying = vec![task("delivered", true), task("landed", false)];
        assert!(!stuck(&mission(flying)));
    }

    /// The snapshot stays within 3500 bytes however wide the frontier,
    /// ordered by truth then id, each reason cut, the rest counted.
    #[test]
    fn the_snapshot_is_bounded_and_ordered() {
        let mission = json!({"text": format!("Ship  the\ncore {}", "y".repeat(500))});
        let planned = Planned {
            mission: &mission,
            id: 4,
            head: "f".repeat(40),
            backlog: "docs/feature-map/backlog/core".to_string(),
            tasks: vec![super::super::Task::for_test(7, false)],
            landings: serde_json::from_value(json!([{"objective": 7}, {"objective": 9}]))
                .expect("landings"),
            intent: Vec::new(),
            gaps: std::collections::BTreeMap::new(),
        };
        let mut features: Vec<Value> = (0..300)
            .map(|n| {
                json!({"id": format!("cap-{n:03}"), "single_truth":
                            {"kind": "unproven", "reason": "x".repeat(500)}})
            })
            .collect();
        features.push(json!({"id": "cap-zzz", "single_truth": {"kind": "undefined"}}));
        features.push(json!({"id": "cap-live", "single_truth": {"kind": "live"}}));
        let text = snapshot(&planned, &features, &[]);
        assert!(text.len() <= super::SNAPSHOT_MAX, "{}", text.len());
        let intent = format!(
            ".\nIntent: Ship the core {}\nGate checks/scenarios: none\nAppend",
            "y".repeat(226)
        );
        assert!(text.contains(&intent), "{text}");
        assert!(
            text.contains("from 10 on") && text.contains("Closed objectives: 7"),
            "{text}"
        );
        assert!(
            text.contains(r#"{"live":1,"undefined":1,"unproven":300}"#),
            "{text}"
        );
        let undefined = text.find("- undefined cap-zzz").expect("undefined first");
        assert!(undefined < text.find("- unproven cap-000").expect("then unproven"));
        assert!(
            text.contains(&format!("cap-000: {}\n", "x".repeat(80))),
            "{text}"
        );
        assert!(text.contains("more not shown"), "{text}");
    }

    /// The gate's scripts are listed sorted, without `.sh`, before the
    /// rules, whose verification bullet requires naming one; still bounded.
    #[test]
    fn the_snapshot_lists_gate_checks_within_bounds() {
        let gate = std::env::temp_dir().join(format!("spawn-frontier-gate-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&gate);
        std::fs::create_dir_all(&gate).expect("gate");
        for name in ["check-tests.sh", "check-features.sh", "notes.txt"] {
            std::fs::write(gate.join(name), "#!/bin/sh\n").expect("script");
        }
        for n in 0..200 {
            std::fs::write(gate.join(format!("check-x{n:03}.sh")), "").expect("script");
        }
        let mission = json!({"text": "y".repeat(500), "gate": gate.to_str().expect("utf8")});
        let planned = Planned {
            mission: &mission,
            id: 4,
            head: "f".repeat(40),
            backlog: "docs/feature-map/backlog/core".to_string(),
            tasks: Vec::new(),
            landings: Vec::new(),
            intent: Vec::new(),
            gaps: std::collections::BTreeMap::new(),
        };
        let features: Vec<Value> = (0..300)
            .map(|n| json!({"id": format!("cap-{n:03}"), "single_truth": {"kind": "undefined"}}))
            .collect();
        let text = snapshot(&planned, &features, &[]);
        let _ = std::fs::remove_dir_all(&gate);
        assert!(text.len() <= super::SNAPSHOT_MAX, "{}", text.len());
        let line = text
            .find("Gate checks/scenarios: check-features check-tests check-x000 ")
            .expect("sorted gate checks");
        assert!(line < text.find("Append").expect("rules"), "{text}");
        assert!(
            !text.contains("notes") && text.contains(" ...\nAppend"),
            "{text}"
        );
        assert!(
            text.contains("each `verification.check` names a gate check/scenario listed above"),
            "{text}"
        );
        assert!(
            text.contains("never invent a missing scenario name"),
            "{text}"
        );
        assert!(text.contains("- undefined cap-000"), "{text}");
    }

    /// A declared root intent is rendered near the top (id, statement,
    /// counterexamples) with its `derives_from` rule, still bounded.
    #[test]
    fn the_snapshot_renders_the_root_intent_within_bounds() {
        let mission = json!({"text": "y".repeat(500)});
        let clause = |id: &str| spawn_core::feature_coverage::IntentClause {
            id: id.to_string(),
            statement: format!("Serve {id} {}", "s".repeat(400)),
            counterexamples: vec!["manual deploys".to_string(), "c".repeat(400)],
            ..Default::default()
        };
        let planned = Planned {
            mission: &mission,
            id: 4,
            head: "f".repeat(40),
            backlog: "docs/feature-map/backlog/core".to_string(),
            tasks: Vec::new(),
            landings: Vec::new(),
            intent: (0..20).map(|n| clause(&format!("i{n}"))).collect(),
            gaps: std::collections::BTreeMap::new(),
        };
        let features: Vec<Value> = (0..300)
            .map(|n| json!({"id": format!("cap-{n:03}"), "single_truth": {"kind": "undefined"}}))
            .collect();
        let text = snapshot(&planned, &features, &[]);
        assert!(text.len() <= super::SNAPSHOT_MAX, "{}", text.len());
        let root = text
            .find("Root intent:\n- i0: Serve i0 ")
            .expect("root intent");
        assert!(root < text.find("Append").expect("rules"), "{text}");
        assert!(text.contains("(not: manual deploys; c"), "{text}");
        assert!(
            text.contains("more not shown)\nGate checks/scenarios: none\nAppend"),
            "{text}"
        );
        assert!(
            text.contains("`derives_from` names root intent ids"),
            "{text}"
        );
        assert!(text.contains("- undefined cap-000"), "{text}");
    }
}

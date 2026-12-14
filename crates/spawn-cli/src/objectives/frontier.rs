//! Continuous frontier planner for domain missions without executable open objectives.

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
pub(crate) type MapReader = fn(&PostgresStore, Option<i64>, usize) -> Answer;
static SETTLED: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());

struct Planned<'a> {
    mission: &'a Value,
    id: i64,
    head: String,
    backlog: String,
    tasks: Vec<Task>,
    landings: Vec<Landing>,
    intent: Vec<IntentClause>,
    gaps: BTreeMap<u32, String>,
}

pub(crate) fn plan_due(
    store: &PostgresStore,
    cas: Option<&str>,
    read_map: MapReader,
) -> Vec<String> {
    let mut errors = Vec::new();
    let mut log = |e: String| {
        eprintln!("integrate: frontier planner: {e}");
        errors.push(e);
    };
    let Ok((missions, blockers)) = board(store).map_err(&mut log) else {
        return errors;
    };
    clear_resolved(store, &missions, &mut log);
    let mut busy_sources = BTreeSet::new();
    for m in &missions {
        let src = str_of(&m["sources"][0]).to_string();
        if !src.is_empty() && busy_sources.contains(&src) {
            continue;
        }
        let Ok(at) = ready(store, &missions, &blockers, m) else {
            continue;
        };
        match plan_stalled(store, &at, cas, read_map) {
            Ok(true) => {
                busy_sources.insert(src);
            }
            Ok(false) => {}
            Err(e) => log(format!("mission {}: {e}", at.id)),
        }
    }
    errors
}

pub(crate) fn plan_mission(
    store: &PostgresStore,
    id: i64,
    dry_run: bool,
    read_map: MapReader,
) -> Answer {
    let (missions, blockers) = board(store)?;
    let m = missions
        .iter()
        .find(|m| m["id"] == id)
        .ok_or("no such open mission")?;
    let at = ready(store, &missions, &blockers, m)?;
    if let Some(e) = gate_missing(at.mission) {
        return Err(e);
    }
    let brief = snapshot(&at, &frontier(store, &at, read_map)?, &outcomes(store, id)?);
    if dry_run {
        return Ok(
            json!({"mission": id, "head": at.head, "snapshot": brief, "contract": contract(&at)}),
        );
    }
    dispatch(store, &at, &brief, None)
}

fn text(e: impl std::fmt::Display) -> String {
    e.to_string()
}
fn str_of(v: &Value) -> &str {
    v.as_str().unwrap_or_default()
}
fn arr(v: &Value) -> &[Value] {
    v.as_array().map_or(&[], Vec::as_slice)
}

fn board(store: &PostgresStore) -> Result<(Vec<Value>, Value), String> {
    let ms = store.feature_missions().map_err(text)?;
    Ok((arr(&ms).to_vec(), store.mission_blockers().map_err(text)?))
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
    if arr(blockers)
        .iter()
        .any(|b| b["id"] == id && (b["halt"].is_object() || b["paused"].is_object()))
    {
        return Err(format!("mission {id} is halted or paused"));
    }
    let source = str_of(&mission["sources"][0]);
    if missions
        .iter()
        .any(|o| o["sources"][0] == source && tasks(o).any(|t| in_flight(t, o)))
    {
        return Err(format!("a task on {source} is in flight"));
    }
    let head = crate::dispatch::digest::read_local_main(source)?.ok_or("no local main")?;
    if tasks(mission).any(|t| planner(t) && t["chain"]["base_commit"] == head.as_str()) {
        return Err(format!("mission {id} was planned at {head} already"));
    }
    let src_path = Path::new(source);
    let tasks: Vec<Task> = crate::sources::main_blobs(src_path, &backlog, ".json")?
        .iter()
        .map(|(p, t)| task_of(t, p))
        .collect::<Result<_, _>>()?;
    let landings: Vec<Landing> =
        serde_json::from_value(store.objective_landings(id).map_err(text)?).map_err(text)?;
    let reg = crate::sources::main_blob(src_path, REGISTRY)?
        .and_then(|t| serde_json::from_str::<FeatureRegistry>(&t).ok());
    let gate = Path::new(str_of(&mission["gate"]));
    let gaps = tasks
        .iter()
        .filter(|t| assignable(t, &landings))
        .filter_map(|t| Some((t.id, gate_gap(t, reg.as_ref()?, gate)?)))
        .collect();
    let intent = reg.map(|r| r.intent).unwrap_or_default();
    Ok(Planned {
        mission,
        id,
        head,
        backlog,
        tasks,
        landings,
        intent,
        gaps,
    })
}

fn plan_stalled(
    store: &PostgresStore,
    at: &Planned<'_>,
    cas: Option<&str>,
    read_map: MapReader,
) -> Result<bool, String> {
    let (id, head) = (at.id, &at.head);
    let key = format!("{}:{id}:{head}", str_of(&at.mission["sources"][0]));
    let mut seen = SETTLED.lock().map_err(text)?;
    if seen.contains(&key) || executable(at) {
        return Ok(false);
    }
    let features = frontier(store, at, read_map)?;
    let (stalled, is_stuck) = (features.iter().any(open), stuck(at.mission));
    if !stalled || is_stuck {
        seen.insert(key);
    }
    drop(seen);
    if !stalled {
        return Ok(false);
    }
    if let Some((why, tag)) = if is_stuck {
        Some((format!("stuck at {head}"), head.as_str()))
    } else {
        gate_missing(at.mission).map(|w| (w, "gate"))
    } {
        return fire_alert(store, id, tag, &why).map(|_| false);
    }
    let brief = snapshot(at, &features, &outcomes(store, id)?);
    let task = dispatch(store, at, &brief, cas)?["task"].clone();
    let repair = if at.gaps.is_empty() { "" } else { " (repair)" };
    println!("integrate: frontier planner{repair}: mission {id}: task {task} at {head}");
    Ok(true)
}

fn fire_alert(store: &PostgresStore, id: i64, tag: &str, why: &str) -> Result<bool, String> {
    let prefix = format!("frontier_planner:{id}:{tag}");
    let rows = store.alert_rows_of(&[ALERT_KIND]).map_err(text)?;
    let ours: Vec<_> = rows
        .iter()
        .filter(|r| {
            str_of(&r["key"])
                .strip_prefix(&prefix)
                .is_some_and(|n| n.is_empty() || n.starts_with(':'))
        })
        .collect();
    if ours.iter().any(|r| r["state"] == "open") {
        return Ok(false);
    }
    let key = if ours.is_empty() {
        prefix
    } else {
        format!("{prefix}:{}", ours.len() + 1)
    };
    let alert = json!({"type": "alert.fired", "kind": ALERT_KIND, "key": key, "subject": format!("mission #{id}"), "text": format!("mission {id}: frontier planner: {why}")});
    match store.alert_record(&alert).map_err(text) {
        Ok(_) => Ok(true),
        Err(e) if e.contains("was already fired") => Ok(false),
        Err(e) => Err(e),
    }
}

#[derive(Clone, Copy)]
enum StuckAlert<'a> {
    Gate,
    Head(&'a str),
}

fn parse_alert_key(key: &str) -> Option<(i64, StuckAlert<'_>)> {
    let mut parts = key.strip_prefix("frontier_planner:")?.split(':');
    let id = parts.next()?.parse().ok()?;
    let tag = parts.next().filter(|t| !t.is_empty())?;
    let ok = parts.next().is_none_or(|n| n.parse::<u32>().is_ok()) && parts.next().is_none();
    let kind = if tag == "gate" {
        StuckAlert::Gate
    } else {
        StuckAlert::Head(tag)
    };
    ok.then_some((id, kind))
}

fn clear_reason(
    id: i64,
    kind: StuckAlert<'_>,
    mission: Option<&Value>,
) -> Option<(&'static str, Value)> {
    let Some(m) = mission else {
        return Some(("mission closed", json!({"mission": id})));
    };
    let is_dom = super::mirror_directory(str_of(&m["objectives"]["backlog"]))
        .is_ok_and(|b| Path::new(&b).parent() == Some(Path::new(FEATURE_BACKLOGS)));
    if !is_dom {
        return Some(("not a domain backlog", json!({})));
    }
    let StuckAlert::Head(alert_head) = kind else {
        return gate_missing(m)
            .is_none()
            .then_some(("gate check present", json!({"gate": &m["gate"]})));
    };
    let source = str_of(&m["sources"][0]);
    let cur = crate::dispatch::digest::read_local_main(source).unwrap_or_default();
    if cur.as_deref().is_some_and(|h| h != alert_head) {
        return Some(("main moved", json!({"head": cur})));
    }
    if stuck(m) {
        return None;
    }
    SETTLED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .remove(&format!("{source}:{id}:{alert_head}"));
    Some(("no longer stuck", json!({})))
}

fn clear_resolved(store: &PostgresStore, missions: &[Value], log: &mut impl FnMut(String)) {
    let Ok(rows) = store
        .open_alert_rows_of(&[ALERT_KIND])
        .map_err(|e| log(format!("open alerts: {e}")))
    else {
        return;
    };
    for row in &rows {
        let (key, subject) = (str_of(&row["key"]), str_of(&row["subject"]));
        let Some((reason, mut ev)) = parse_alert_key(key)
            .and_then(|(id, k)| clear_reason(id, k, missions.iter().find(|m| m["id"] == id)))
        else {
            continue;
        };
        ev["reason"] = json!(reason);
        let rec = json!({"type": "alert.cleared", "key": key, "kind": ALERT_KIND, "subject": subject, "evidence": ev});
        match store.alert_record(&rec) {
            Ok(_) => println!("integrate: frontier planner: cleared {key} ({reason})"),
            Err(e) if e.to_string().contains("is not open") => {}
            Err(e) => log(format!("clear {key}: {e}")),
        }
    }
}

fn executable(at: &Planned<'_>) -> bool {
    let mut blocked: BTreeSet<u32> = at.gaps.keys().copied().collect();
    loop {
        let before = blocked.len();
        for t in &at.tasks {
            if t.after.iter().any(|b| blocked.contains(b)) {
                blocked.insert(t.id);
            }
        }
        if blocked.len() == before {
            break;
        }
    }
    at.tasks
        .iter()
        .any(|t| assignable(t, &at.landings) && !blocked.contains(&t.id))
}

fn tasks(m: &Value) -> impl Iterator<Item = &Value> {
    arr(&m["tasks"]).iter()
}
fn planner(t: &Value) -> bool {
    str_of(&t["agent_id"]).starts_with(AGENT)
}

fn in_flight(t: &Value, m: &Value) -> bool {
    match t["state"].as_str() {
        Some("landed" | "cancelled") | None => false,
        Some("accepted") => !m["gate"].is_null(),
        Some(_) => true,
    }
}

fn stuck(m: &Value) -> bool {
    let last: Vec<_> = tasks(m)
        .filter(|t| !in_flight(t, m))
        .take(STUCK_AFTER)
        .collect();
    let failed = |t: &&Value| planner(t) && t["state"] != "landed";
    matches!(last.first(), Some(t) if planner(t) && !failed(t))
        || (last.len() == STUCK_AFTER && last.iter().all(failed))
}

fn gate_missing(m: &Value) -> Option<String> {
    let gate = str_of(&m["gate"]);
    let held = crate::gate::scenario_names(Path::new(gate))
        .unwrap_or_default()
        .iter()
        .any(|n| n == GATE_CHECK);
    (!held).then(|| format!("gate {gate:?} has no {GATE_CHECK}"))
}

fn outcomes(store: &PostgresStore, id: i64) -> Result<Vec<Outcome>, String> {
    serde_json::from_value(store.objective_outcomes(id).map_err(text)?).map_err(text)
}

fn frontier(
    store: &PostgresStore,
    at: &Planned<'_>,
    read_map: MapReader,
) -> Result<Vec<Value>, String> {
    let map = read_map(store, Some(at.id), 1)?;
    let nodes = arr(&map["missions"][0]["features"]);
    let mut queue: Vec<&str> = nodes
        .iter()
        .filter(|n| n["kind"] == "domain")
        .map(|n| str_of(&n["id"]))
        .filter(|id| super::project::backlog_dir(id).is_ok_and(|d| d == at.backlog))
        .collect();
    let mut held = BTreeSet::new();
    while let Some(parent) = queue.pop() {
        let rels = nodes
            .iter()
            .find(|n| n["id"] == parent)
            .map_or(&[][..], |n| arr(&n["relations"]));
        let contained: Vec<_> = rels
            .iter()
            .filter(|r| r["kind"] == "contains")
            .map(|r| &r["target"])
            .collect();
        for n in nodes.iter().filter(|n| n["kind"] != "domain") {
            let nid = str_of(&n["id"]);
            if (n["parent"] == parent || contained.contains(&&n["id"])) && held.insert(nid) {
                queue.push(nid);
            }
        }
    }
    Ok(nodes
        .iter()
        .filter(|n| held.contains(str_of(&n["id"])))
        .cloned()
        .collect())
}

fn truth(f: &Value) -> &str {
    str_of(&f["single_truth"]["kind"])
}
fn open(f: &Value) -> bool {
    matches!(truth(f), "undefined" | "unproven")
}
fn clip(t: &str, chars: usize) -> String {
    t.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(chars)
        .collect()
}

fn gate_checks_line(gate: &str) -> String {
    let mut line = String::new();
    for n in crate::gate::scenario_names(Path::new(gate))
        .unwrap_or_default()
        .iter()
        .filter_map(|s| s.strip_suffix(".sh"))
    {
        if line.len() + n.len() > 600 {
            line.push_str(" ...");
            break;
        }
        line.push(' ');
        line.push_str(n);
    }
    format!(
        "Gate checks/scenarios:{}\n",
        if line.is_empty() { " none" } else { &line }
    )
}

fn snapshot(at: &Planned<'_>, features: &[Value], outcomes: &[Outcome]) -> String {
    let (id, dir, head) = (at.id, &at.backlog, &at.head);
    let next = at
        .tasks
        .iter()
        .map(|t| t.id)
        .chain(at.landings.iter().map(|l| l.objective))
        .max()
        .unwrap_or(0)
        + 1;
    let mut counts = BTreeMap::new();
    for tr in features.iter().map(truth) {
        *counts.entry(tr).or_insert(0) += 1;
    }
    let intent_txt = clip(str_of(&at.mission["text"]), 240);
    let intent = if intent_txt.is_empty() {
        intent_txt
    } else {
        format!("Intent: {intent_txt}\n")
    };
    let (anchor, derives) = root_intent(&at.intent);
    let gate = gate_checks_line(str_of(&at.mission["gate"]));
    let (broken, fix) = if at.gaps.is_empty() {
        (String::new(), String::new())
    } else {
        let br: Vec<_> = at.gaps.iter().map(|(i, s)| format!("{i} ({s})")).collect();
        (
            format!(
                "Broken objectives (check missing from the gate): {}\n",
                clip(&br.join(" "), 300)
            ),
            format!(
                "- repair first: rebind each broken objective's feature `verification.check` in {REGISTRY} to a gate check listed above (you may also edit that unlanded objective's prompt); never touch a landed objective or a `domain`.\n"
            ),
        )
    };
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
         `VERIFIED_TESTS <test>` line); never invent a missing scenario name.\n{derives}- `spawn features check` must pass.\nTruth now: {}",
        json!(counts)
    );
    let closed: Vec<_> = at
        .tasks
        .iter()
        .filter(|t| !is_open(t, &at.landings))
        .map(|t| t.id.to_string())
        .collect();
    let mut tail = format!("\nClosed objectives: {}\n", clip(&closed.join(" "), 400));
    for o in outcomes
        .iter()
        .filter(|o| o.failure().is_some())
        .rev()
        .take(5)
    {
        let _ = writeln!(
            tail,
            "Rejected #{} (objective {}): {}",
            o.task,
            o.objective,
            clip(o.reason.as_deref().unwrap_or("-"), 60)
        );
    }
    let mut fr: Vec<_> = features.iter().filter(|f| open(f)).collect();
    fr.sort_by_key(|f| (truth(f).to_string(), str_of(&f["id"]).to_string()));
    let room = SNAPSHOT_MAX.saturating_sub(text.len() + tail.len() + 40);
    let mut lines = String::new();
    for (shown, f) in fr.iter().enumerate() {
        let why = f["single_truth"]["reason"]
            .as_str()
            .map_or_else(String::new, |w| format!(": {}", clip(w, 80)));
        let line = format!("\n- {} {}{why}", truth(f), str_of(&f["id"]));
        if lines.len() + line.len() > room {
            let _ = write!(lines, "\n({} more not shown)", fr.len() - shown);
            break;
        }
        lines.push_str(&line);
    }
    text + &lines + &tail
}

fn root_intent(intent: &[IntentClause]) -> (String, &'static str) {
    if intent.is_empty() {
        return (String::new(), "");
    }
    let mut root = "Root intent:".to_string();
    for (shown, cl) in intent.iter().enumerate() {
        let mut line = format!("\n- {}: {}", clip(&cl.id, 40), clip(&cl.statement, 160));
        if !cl.counterexamples.is_empty() {
            let _ = write!(
                line,
                " (not: {})",
                clip(&cl.counterexamples.join("; "), 120)
            );
        }
        if root.len() + line.len() > ROOT_INTENT_MAX {
            let _ = write!(root, "\n({} more not shown)", intent.len() - shown);
            break;
        }
        root.push_str(&line);
    }
    root.push('\n');
    (
        root,
        "- each capability's `derives_from` names root intent ids (every id covered).\n",
    )
}

fn contract(at: &Planned<'_>) -> Value {
    json!({"goal": format!("Plan the next objectives of `{}` from the feature map", at.backlog),
        "leases": [{"path": {"file": REGISTRY}, "mode": "exclusive"}, {"path": {"dir": at.backlog}, "mode": "exclusive"}],
        "invariants": [{"type": "leases_respected"}, {"type": "registry_covers_files"}],
        "acceptance": [{"type": "check", "name": "features"}]})
}

fn dispatch(store: &PostgresStore, at: &Planned, brief: &str, cas: Option<&str>) -> Answer {
    let file = crate::coord_cli::ContractFile::of(&contract(at))?;
    let cas = cas.map_or(String::new(), |d| format!(" --cas-dir {d}"));
    let mut words: Vec<String> = format!(
        "--mission {} --kind ephemeral --worker planner --difficulty l3{cas}",
        at.id
    )
    .split(' ')
    .map(str::to_string)
    .collect();
    words.extend(["--brief".to_string(), brief.to_string()]);
    let flags = crate::Flags::parse_with_switches(&words, &["again", "pin"])?;
    crate::coord_cli::assign_contracted(store, &words, flags, &file, |fl, pl| {
        crate::missions::assign_placing(store, fl, pl)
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

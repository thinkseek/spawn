//! Continuous frontier planner for domain missions without executable open objectives.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::Path;
use std::sync::{Mutex, PoisonError};

use serde_json::{Value, json};
use spawn_core::coord::{
    IntentDrift, default_delivery_conservation_chain, delivery_conservation_metrics,
    evaluate_conservation_witnesses, format_intent_drift_summary, parse_intent_dsl,
};
use spawn_core::feature_coverage::{FeatureRegistry, IntentClause};
use spawn_postgres::PostgresStore;

use super::gaps::gate_gap;
use super::{FEATURE_BACKLOGS, Landing, Outcome, Task, assignable, is_open, task_of};
use crate::feature_inventory::DEFAULT_REGISTRY_REL as REGISTRY;

const AGENT: &str = "agent_worker_planner_";
const SNAPSHOT_MAX: usize = 3500;
const CRITIC_BRIEF: &str = "docs/feature-map/frontier-brief.md";
const CRITIC_BRIEF_MAX: usize = 1800;
const CRITIC_TAG: &str = "critic_needed";
const SELF_CRITIQUE_AFTER_WAVES: usize = 2;
const MAX_AUTONOMOUS_PLANNER_WAVES: usize = 5;
const DRIFT_MAX: usize = 300;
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
    critic_brief: Option<String>,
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
        let at = match ready(store, &missions, &blockers, m) {
            Ok(at) => at,
            Err(err) => {
                if err.contains("is not in ") {
                    let mid = m["id"].as_i64().unwrap_or(0);
                    let once = format!("skip:{mid}:{err}");
                    if SETTLED.lock().map_or(true, |mut s| s.insert(once)) {
                        log(format!("mission {mid} skipped: {err}"));
                    }
                }
                continue;
            }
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
    let drift = delivery_drift(store, &at);
    let waves = consecutive_autonomous_planner_waves(str_of(&at.mission["sources"][0]));
    let brief = snapshot_with_drift(
        &at,
        &frontier(store, &at, read_map)?,
        &outcomes(store, id)?,
        &drift,
        waves,
    );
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
    let critic_brief = crate::sources::main_blob(src_path, CRITIC_BRIEF)?
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    Ok(Planned {
        mission,
        id,
        head,
        backlog,
        tasks,
        landings,
        intent,
        critic_brief,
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
    let source = str_of(&at.mission["sources"][0]);
    let waves = if at.gaps.is_empty() {
        consecutive_autonomous_planner_waves(source)
    } else {
        0
    };
    if let Some((why, tag)) = if is_stuck {
        Some((format!("stuck at {head}"), head.as_str()))
    } else if let Some(w) = gate_missing(at.mission) {
        Some((w, "gate"))
    } else if at.gaps.is_empty() {
        (waves >= MAX_AUTONOMOUS_PLANNER_WAVES).then(|| {
            (
                format!(
                    "paused after {waves} consecutive autonomous planner waves without external \
                     product critic input; refresh {CRITIC_BRIEF} or commit a product wave"
                ),
                CRITIC_TAG,
            )
        })
    } else {
        None
    } {
        return fire_alert(store, id, tag, &why).map(|_| false);
    }
    let drift = delivery_drift(store, at);
    let brief = snapshot_with_drift(at, &features, &outcomes(store, id)?, &drift, waves);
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
    CriticNeeded,
    Head(&'a str),
}

fn parse_alert_key(key: &str) -> Option<(i64, StuckAlert<'_>)> {
    let mut parts = key.strip_prefix("frontier_planner:")?.split(':');
    let id = parts.next()?.parse().ok()?;
    let tag = parts.next().filter(|t| !t.is_empty())?;
    let ok = parts.next().is_none_or(|n| n.parse::<u32>().is_ok()) && parts.next().is_none();
    let kind = match tag {
        "gate" => StuckAlert::Gate,
        CRITIC_TAG => StuckAlert::CriticNeeded,
        _ => StuckAlert::Head(tag),
    };
    ok.then_some((id, kind))
}

fn consecutive_autonomous_planner_waves(source: &str) -> usize {
    let Ok(log) = crate::sources::git_in(
        source,
        &[
            "log",
            "--first-parent",
            "-n",
            "40",
            "--format=%s%x09%(trailers:key=Spawn-Objective,valueonly,separator=,)",
            "refs/heads/main",
        ],
    ) else {
        return 0;
    };
    let mut waves = 0;
    for line in log.lines() {
        let (subject, trailer) = line.split_once('\t').unwrap_or((line, ""));
        if !trailer.trim().is_empty()
            || subject.contains("(objective ")
            || subject.starts_with("Frontier planner (repair):")
        {
            continue;
        }
        if subject.starts_with("Frontier planner:") {
            waves += 1;
        } else {
            break;
        }
    }
    waves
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
    let source = str_of(&m["sources"][0]);
    match kind {
        StuckAlert::Gate => gate_missing(m)
            .is_none()
            .then_some(("gate check present", json!({"gate": &m["gate"]}))),
        StuckAlert::CriticNeeded => {
            let waves = consecutive_autonomous_planner_waves(source);
            (waves < MAX_AUTONOMOUS_PLANNER_WAVES)
                .then_some(("external product commit landed", json!({"waves": waves})))
        }
        StuckAlert::Head(alert_head) => {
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
    }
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

fn delivery_drift(store: &PostgresStore, at: &Planned<'_>) -> Vec<IntentDrift> {
    let Ok(now) = store.database_now_ms() else {
        return Vec::new();
    };
    let since = now.saturating_sub(7 * crate::scorecard::time::DAY_MS);
    let Ok(rep) = store.delivery_outcome_report(since, now, Some(at.id)) else {
        return Vec::new();
    };
    let src = Path::new(str_of(&at.mission["sources"][0]));
    let chain = crate::sources::main_blob(src, "spec/intent/delivery-conservation.intent")
        .ok()
        .flatten()
        .and_then(|dsl| parse_intent_dsl(&dsl).ok())
        .unwrap_or_else(default_delivery_conservation_chain);
    evaluate_conservation_witnesses(&chain, &delivery_conservation_metrics(&rep))
}

#[cfg(test)]
fn snapshot(at: &Planned<'_>, features: &[Value], outcomes: &[Outcome]) -> String {
    snapshot_with_drift(at, features, outcomes, &[], 0)
}

fn critic_brief_section(brief: Option<&str>) -> String {
    let Some(raw) = brief.map(str::trim).filter(|s| !s.is_empty()) else {
        return String::new();
    };
    let body = if raw.chars().count() <= CRITIC_BRIEF_MAX {
        raw.to_string()
    } else {
        let head: String = raw
            .chars()
            .take(CRITIC_BRIEF_MAX.saturating_sub(3))
            .collect();
        format!("{}...", head.trim_end())
    };
    format!("External product critic brief (authoritative priority):\n{body}\n")
}

fn critic_section(at: &Planned<'_>, autonomous_waves: usize) -> String {
    if at.critic_brief.is_some() {
        return critic_brief_section(at.critic_brief.as_deref());
    }
    if at.gaps.is_empty() && autonomous_waves >= SELF_CRITIQUE_AFTER_WAVES {
        return format!(
            "Self-critique reflection (wave {autonomous_waves}, no external critic brief): \
             evaluate the live product as a first-time user before choosing objectives — pick only \
             the highest-impact visible visual, UX, gameplay, or delivery improvements and skip \
             low-value micro-guard filler.\n"
        );
    }
    String::new()
}

fn snapshot_with_drift(
    at: &Planned<'_>,
    features: &[Value],
    outcomes: &[Outcome],
    drifts: &[IntentDrift],
    autonomous_waves: usize,
) -> String {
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
    let critic = critic_section(at, autonomous_waves);
    let text = format!(
        "Frontier planner{kind}: mission {id}, main {head}.\n{intent}{anchor}{gate}{broken}Append this domain's next \
         objectives as `{dir}/NNN.json` ({{id, title, prompt, feature, after, adt_contract}}). Rules:\n{fix}- ids \
         are append-only, from {next} on; never remove an objective or change one not broken.\n- at most 5 new \
         objectives.\n- every objective must move a concrete user-visible product, visual, gameplay, UX, \
         architecture, or verified-issue outcome; never plan pure defensive `NaN`/fractional/clamp \
         micro-guard filler or repetitive unit-test padding on already-hardened files unless driven \
         by a failing probe/issue or the external critic brief.\n- plan each objective in order: (1) bind it to a `feature`; (2) define the minimal \
         verifiable scope and its `verification.check` first; (3) state the key ADT details in \
         `adt_contract` (`{{summary, types, invariants}}`) for Owner review and worker execution.\n- \
         never add a `domain` node to {REGISTRY}.\n- each `feature` has a \
         `verification` and an existing production file in {REGISTRY} (you may add both).\n- \
         each `verification.check` names a gate check/scenario listed above (or \
         `{{\"kind\":\"test\",\"command\":\"<test>\"}}` when `check-tests` is listed, proven by its \
         `VERIFIED_TESTS <test>` line); never invent a missing scenario name.\n{derives}- `spawn features check` must pass.\n{critic}Truth now: {}",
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
    let snapshot_cap = SNAPSHOT_MAX + critic.len();
    if !drifts.is_empty() {
        let cap = DRIFT_MAX.min(snapshot_cap.saturating_sub(text.len() + tail.len() + 2));
        if cap > 0 {
            let _ = writeln!(tail, "{}", format_intent_drift_summary(drifts, cap));
        }
    }
    let mut fr: Vec<_> = features.iter().filter(|f| open(f)).collect();
    fr.sort_by_key(|f| (truth(f).to_string(), str_of(&f["id"]).to_string()));
    let room = snapshot_cap.saturating_sub(text.len() + tail.len() + 40);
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
    use crate::test_scratch::TestScratch;

    struct Fixture {
        schema: TestSchema,
        store: PostgresStore,
        dir: TestScratch,
        gate: PathBuf,
        cas: String,
        mission: i64,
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

    fn register_mission(
        store: &PostgresStore,
        (title, resident, backlog): (&str, &str, &str),
        bare: &str,
        gate: &str,
        head: &str,
        reg_text: &str,
    ) -> i64 {
        store
            .resident_propose(resident, "charter")
            .expect("propose");
        store.resident_approve(resident).expect("approve");
        let mission = store
            .mission_add(title, &json!([bare]), "human")
            .expect("mission");
        let objectives = json!({"backlog": backlog, "resident": resident, "workers": 1});
        store
            .mission_configure(mission, Some(gate), "gate", None, Some(&objectives), &[])
            .expect("configure");
        store
            .feature_map_upsert(&spawn_postgres::FeatureMapUpsert {
                mission,
                head,
                path: REGISTRY,
                registry: Some(reg_text),
                counts: &json!({}),
                clean: true,
                backlog: None,
            })
            .expect("live map");
        mission
    }

    impl Fixture {
        fn new(case: &str, backlog: &[(&str, Value)]) -> Self {
            let dir = TestScratch::new("frontier", case);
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
            let (seed_s, bare_s) = (seed.display().to_string(), bare.display().to_string());
            test_git(&["init", "-q", "-b", "main", &seed_s]).expect("init");
            test_git(&["-C", &seed_s, "add", "-A"]).expect("add");
            test_git(&["-C", &seed_s, "commit", "-q", "-m", "v1"]).expect("commit");
            test_git(&["clone", "-q", "--bare", &seed_s, &bare_s]).expect("bare");
            let head = test_git(&["-C", &bare_s, "rev-parse", "main"]).expect("head");
            let head = head.trim();
            let schema = TestSchema::new(case);
            let store = schema.store();
            let snap = spawn_core::coord::Sha256::of(head.as_bytes()).to_string();
            store
                .record_snapshot(&snap, head, &snap, &[], &bare_s, 1_000)
                .expect("snapshot");
            let mission = register_mission(
                &store,
                ("Demo: Core", "core_res", "docs/feature-map/backlog/core"),
                &bare_s,
                &gate.display().to_string(),
                head,
                &text,
            );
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
            self.missions()
                .0
                .into_iter()
                .find(|m| m["id"] == self.mission)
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

        fn due(&self) -> Vec<String> {
            plan_due(
                &self.store,
                Some(&self.cas),
                crate::serve::feature_map::read_map,
            )
        }

        fn alert_states(&self) -> Vec<(String, String, Value)> {
            self.store
                .alert_rows_of(&[ALERT_KIND])
                .expect("alerts")
                .iter()
                .map(|r| {
                    (
                        r["key"].as_str().unwrap_or_default().to_string(),
                        r["state"].as_str().unwrap_or_default().to_string(),
                        r["cleared_evidence"]["reason"].clone(),
                    )
                })
                .collect()
        }

        fn gate_check(&self, held: bool) {
            let check = self.gate.join("check-features.sh");
            if held {
                std::fs::write(check, "#!/bin/sh\n").expect("check");
            } else {
                std::fs::remove_file(check).expect("no check");
            }
        }

        fn commit_main(&self, file: &str, body: &str, msg: &str) -> String {
            let (seed, bare) = (self.dir.join("seed"), self.dir.join("source.git"));
            let p = seed.join(file);
            std::fs::create_dir_all(p.parent().expect("dir")).expect("dir");
            std::fs::write(&p, body).expect("write");
            let (seed_s, bare_s) = (seed.display().to_string(), bare.display().to_string());
            test_git(&["-C", &seed_s, "add", "-A"]).expect("add");
            test_git(&["-C", &seed_s, "commit", "-q", "-m", msg]).expect("commit");
            test_git(&["-C", &seed_s, "push", "-q", &bare_s, "main"]).expect("push");
            let head = test_git(&["-C", &bare_s, "rev-parse", "main"]).expect("head");
            let snap = spawn_core::coord::Sha256::of(head.trim().as_bytes()).to_string();
            let _ = self
                .store
                .record_snapshot(&snap, head.trim(), &snap, &[], &bare_s, 2_000);
            bare_s
        }
    }

    fn base_planned(mission: &Value) -> Planned<'_> {
        Planned {
            mission,
            id: 4,
            head: "f".repeat(40),
            backlog: "docs/feature-map/backlog/core".to_string(),
            tasks: Vec::new(),
            landings: Vec::new(),
            intent: Vec::new(),
            critic_brief: None,
            gaps: std::collections::BTreeMap::new(),
        }
    }

    fn undefined_features(n: usize) -> Vec<Value> {
        (0..n)
            .map(|i| {
                json!({
                    "id": format!("cap-{i:03}"),
                    "single_truth": {"kind": "undefined"}
                })
            })
            .collect()
    }

    #[test]
    fn frontier_alert_clearing_refire_closed_and_head_move_contract() {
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
        assert_eq!(
            fix.alert_states(),
            [(key, "cleared".into(), json!("gate check present"))]
        );
        assert!(fix.tasks().is_empty());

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

        let fix = Fixture::new("frontier_clear_closed", &[]);
        fix.gate_check(false);
        assert!(fix.due().is_empty());
        fix.store
            .mission_close(fix.mission, "dropped", "gone")
            .expect("drop");
        assert!(fix.due().is_empty());
        let key = format!("frontier_planner:{}:gate", fix.mission);
        assert_eq!(
            fix.alert_states(),
            [(key, "cleared".into(), json!("mission closed"))]
        );

        let fix = Fixture::new("frontier_clear_head", &[]);
        let (bare, seed) = (
            fix.dir.join("source.git").display().to_string(),
            fix.dir.join("seed").display().to_string(),
        );
        let head = test_git(&["-C", &bare, "rev-parse", "main"]).expect("head");
        let head = head.trim();
        let fire = || fire_alert(&fix.store, fix.mission, head, "stuck");
        assert_eq!((fire(), fire()), (Ok(true), Ok(false)));
        fix.store.mission_pause(fix.mission, None).expect("pause");
        std::fs::write(fix.dir.join("seed/src/d.rs"), "pub fn d() {}\n").expect("file");
        test_git(&["-C", &seed, "add", "-A"]).expect("add");
        test_git(&["-C", &seed, "commit", "-q", "-m", "v2"]).expect("commit");
        test_git(&["-C", &seed, "push", "-q", &bare, "main"]).expect("push");
        assert!(fix.due().is_empty());
        let key = format!("frontier_planner:{}:{head}", fix.mission);
        assert_eq!(
            fix.alert_states(),
            [(key, "cleared".into(), json!("main moved"))]
        );
    }

    #[test]
    fn stalled_domain_dispatch_guards_and_sibling_exclusivity_contract() {
        let fix = Fixture::new("frontier_due", &[]);
        crate::grading::init_topdown(&fix.store, false, None).expect("catalog");
        assert!(fix.pass().expect("planned"));
        let tasks = fix.tasks();
        assert_eq!(tasks.len(), 1);
        let task = &tasks[0];
        assert_eq!(task["kind"], "ephemeral");
        assert!(task["objective"].is_null());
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
        assert_eq!(
            fix.count(&format!(
                "select count(*) from mission_tasks where id = {id} and difficulty = 3"
            )),
            1
        );
        let held = fix
            .store
            .task_contract_held(id)
            .expect("q")
            .expect("contract");
        let leases = serde_json::to_string(&held.contract.leases).expect("leases");
        assert!(leases.contains(REGISTRY) && leases.contains("backlog/core"));
        assert!(fix.pass().expect_err("in flight").contains("in flight"));
        fix.store.task_cancel(id).expect("cancel");
        assert!(fix.pass().expect_err("planned").contains("already"));
        assert_eq!(fix.tasks().len(), 1);

        let no_l3 = Fixture::new("frontier_no_l3", &[]);
        let (missions, blockers) = no_l3.missions();
        let mission = missions
            .iter()
            .find(|m| m["id"] == no_l3.mission)
            .expect("it");
        let planned = ready(&no_l3.store, &missions, &blockers, mission).expect("ready");
        let err = dispatch(&no_l3.store, &planned, "brief", Some(&no_l3.cas)).expect_err("no l3");
        assert!(err.contains("agent grading") && no_l3.tasks().is_empty());

        let objective = json!({"id": 1, "title": "Done", "prompt": "p", "feature": "cap-done"});
        let open = Fixture::new("frontier_open", &[("001.json", objective)]);
        std::fs::write(open.gate.join("check-clippy.sh"), "#!/bin/sh\n").expect("check");
        open.pass().expect("not stalled");
        assert!(open.tasks().is_empty());

        let no_chk = Fixture::new("frontier_gate", &[]);
        no_chk.gate_check(false);
        no_chk.pass().expect("alerted");
        no_chk.pass().expect("alerted again");
        assert_eq!(no_chk.alerts(), 1);
        assert!(no_chk.tasks().is_empty());
        let err = plan_mission(
            &no_chk.store,
            no_chk.mission,
            true,
            crate::serve::feature_map::read_map,
        )
        .expect_err("no check");
        assert!(err.contains("check-features.sh"));

        let sib = Fixture::new("frontier_siblings", &[]);
        crate::grading::init_topdown(&sib.store, false, None).expect("catalog");
        let bare = sib.dir.join("source.git").display().to_string();
        let tip = test_git(&["-C", &bare, "rev-parse", "main"]).expect("head");
        let text = serde_json::to_string_pretty(&registry()).expect("registry");
        register_mission(
            &sib.store,
            ("Demo: Web", "web_res", "docs/feature-map/backlog/web"),
            &bare,
            &sib.gate.display().to_string(),
            tip.trim(),
            &text,
        );
        assert!(sib.due().is_empty());
        let (missions, _) = sib.missions();
        assert_eq!(missions.iter().flat_map(super::tasks).count(), 1);
    }

    #[test]
    fn repair_planner_scope_halts_and_stuck_guards_contract() {
        let broken = json!({"id": 1, "title": "Done", "prompt": "p", "feature": "cap-done"});
        let after = json!({
            "id": 2,
            "title": "Open",
            "prompt": "p",
            "feature": "cap-open",
            "after": [1]
        });
        let fix = Fixture::new(
            "frontier_repair",
            &[("001.json", broken), ("002.json", after)],
        );
        crate::grading::init_topdown(&fix.store, false, None).expect("catalog");
        let dry = plan_mission(
            &fix.store,
            fix.mission,
            true,
            crate::serve::feature_map::read_map,
        )
        .expect("dry run");
        let brief = dry["snapshot"].as_str().unwrap_or_default();
        assert!(brief.len() <= super::SNAPSHOT_MAX);
        assert!(brief.starts_with("Frontier planner (repair): mission"));
        for want in [
            "Gate checks/scenarios: check-features\nBroken objectives (check missing from the gate): 1 (check-clippy.sh)\nAppend",
            "Rules:\n- repair first: rebind each broken objective's",
            r#"`{"kind":"test","command":"<test>"}` when `check-tests`"#,
            "{id, title, prompt, feature, after, adt_contract}",
            "plan each objective in order",
            "{summary, types, invariants}",
        ] {
            assert!(brief.contains(want), "missing {want:?} in {brief}");
        }
        assert!(fix.pass().expect("repair planned"));
        let tasks = fix.tasks();
        assert_eq!(tasks.len(), 1);
        assert!(
            tasks[0]["brief"]
                .as_str()
                .is_some_and(|b| b.starts_with("Frontier planner (repair)"))
        );
        fix.store
            .task_cancel(tasks[0]["id"].as_i64().unwrap())
            .expect("cancel");
        assert!(
            fix.pass()
                .expect_err("one repair per head")
                .contains("already")
        );

        let none = json!([]);
        for backlog in [
            "/abs/backlog",
            "rsi/backlog",
            "docs/feature-map/backlog/../x",
        ] {
            let m = json!({"id": 9, "objectives": {"backlog": backlog}});
            assert!(
                ready(&fix.store, &[], &none, &m)
                    .map(|_| ())
                    .expect_err(backlog)
                    .contains("backlog")
            );
        }
        let m = json!({
            "id": 9,
            "sources": ["/src"],
            "objectives": { "backlog": "docs/feature-map/backlog/core" }
        });
        let paused = json!([{"id": 9, "paused": {"reason": "owner"}}]);
        assert!(
            ready(&fix.store, &[], &paused, &m)
                .map(|_| ())
                .expect_err("paused")
                .contains("halted or paused")
        );
        let busy = json!({"id": 8, "sources": ["/src"], "tasks": [{"state": "delivered"}]});
        assert!(
            ready(&fix.store, &[busy], &none, &m)
                .map(|_| ())
                .expect_err("busy")
                .contains("in flight")
        );
    }

    #[test]
    fn stuck_planner_guard_contract() {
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
        assert!(!stuck(&mission(vec![
            task("cancelled", true),
            task("landed", false),
            task("cancelled", true)
        ])));
        assert!(!stuck(&mission(vec![
            task("delivered", true),
            task("landed", false)
        ])));
    }

    #[test]
    fn snapshot_ordering_gate_checks_and_root_intent_bounds_contract() {
        let mission = json!({"text": format!("Ship  the\ncore {}", "y".repeat(500))});
        let mut planned = base_planned(&mission);
        planned.tasks = vec![super::super::Task::for_test(7, false)];
        planned.landings =
            serde_json::from_value(json!([{"objective": 7}, {"objective": 9}])).unwrap();
        let mut features: Vec<Value> = (0..300)
            .map(|n| {
                json!({
                    "id": format!("cap-{n:03}"),
                    "single_truth": {
                        "kind": "unproven",
                        "reason": "x".repeat(500)
                    }
                })
            })
            .collect();
        features.push(json!({"id": "cap-zzz", "single_truth": {"kind": "undefined"}}));
        features.push(json!({"id": "cap-live", "single_truth": {"kind": "live"}}));
        let text = snapshot(&planned, &features, &[]);
        assert!(text.len() <= super::SNAPSHOT_MAX);
        assert!(text.contains(&format!(
            ".\nIntent: Ship the core {}\nGate checks/scenarios: none\nAppend",
            "y".repeat(226)
        )));
        assert!(text.contains("from 10 on") && text.contains("Closed objectives: 7"));
        assert!(text.contains(r#"{"live":1,"undefined":1,"unproven":300}"#));
        assert!(
            text.find("- undefined cap-zzz").unwrap() < text.find("- unproven cap-000").unwrap()
        );
        assert!(
            text.contains(&format!("cap-000: {}\n", "x".repeat(80)))
                && text.contains("more not shown")
        );

        let gate = TestScratch::new("frontier", "gate-checks");
        for name in ["check-tests.sh", "check-features.sh", "notes.txt"] {
            std::fs::write(gate.join(name), "#!/bin/sh\n").expect("script");
        }
        for n in 0..200 {
            std::fs::write(gate.join(format!("check-x{n:03}.sh")), "").expect("script");
        }
        let m_gate = json!({"text": "y".repeat(500), "gate": gate.to_str().expect("utf8")});
        let undef = undefined_features(300);
        let text = snapshot(&base_planned(&m_gate), &undef, &[]);
        assert!(text.len() <= super::SNAPSHOT_MAX);
        let line = text
            .find("Gate checks/scenarios: check-features check-tests check-x000 ")
            .expect("sorted gate checks");
        assert!(line < text.find("Append").expect("rules"));
        assert!(!text.contains("notes") && text.contains(" ...\nAppend"));
        assert!(
            text.contains("each `verification.check` names a gate check/scenario listed above")
                && text.contains("never invent a missing scenario name")
                && text.contains("- undefined cap-000")
        );

        let m_intent = json!({"text": "y".repeat(500)});
        let mut p_intent = base_planned(&m_intent);
        p_intent.intent = (0..20)
            .map(|n| spawn_core::feature_coverage::IntentClause {
                id: format!("i{n}"),
                statement: format!("Serve i{n} {}", "s".repeat(400)),
                counterexamples: vec!["manual deploys".to_string(), "c".repeat(400)],
                ..Default::default()
            })
            .collect();
        let text = snapshot(&p_intent, &undef, &[]);
        assert!(text.len() <= super::SNAPSHOT_MAX);
        assert!(text.find("Root intent:\n- i0: Serve i0 ").unwrap() < text.find("Append").unwrap());
        assert!(
            text.contains("(not: manual deploys; c")
                && text.contains("more not shown)\nGate checks/scenarios: none\nAppend")
                && text.contains("`derives_from` names root intent ids")
                && text.contains("- undefined cap-000")
        );
    }

    #[test]
    fn snapshot_with_drift_renders_conservation_drift_within_cap_and_no_double_count() {
        let overlap_report = json!({
            "overall": {
                "wall_gap_ms": 0,
                "events": { "unclassified": { "task.odd": 2, "task.weird": 1 } },
                "actors": { "ambiguous": 0 },
                "failure_reasons": {}
            },
            "activity_window": {
                "events": { "unclassified": { "task.odd": 2, "task.weird": 1 } }
            }
        });
        let metrics = super::delivery_conservation_metrics(&overlap_report);
        assert_eq!(metrics.get("unclassified_events").copied(), Some(3));
        assert_eq!(
            super::delivery_conservation_metrics(&json!({
                "overall": { "events": { "unclassified": {} } },
                "activity_window": { "events": { "unclassified": { "task.a": 2 } } }
            }))
            .get("unclassified_events")
            .copied(),
            Some(2)
        );
        assert_eq!(
            super::delivery_conservation_metrics(&json!({
                "overall": { "events": { "unclassified": { "task.a": 4 } } },
                "activity_window": { "events": { "unclassified": { "task.b": 1 } } }
            }))
            .get("unclassified_events")
            .copied(),
            Some(4)
        );

        let drifts = super::evaluate_conservation_witnesses(
            &super::default_delivery_conservation_chain(),
            &metrics,
        );
        assert_eq!(drifts.len(), 1);
        assert_eq!(drifts[0].observed, 3);

        let mission = json!({"text": "Keep delivery invariants exact"});
        let text = super::snapshot_with_drift(
            &base_planned(&mission),
            &undefined_features(300),
            &[],
            &drifts,
            0,
        );
        assert!(text.len() <= super::SNAPSHOT_MAX, "len={}", text.len());
        assert!(
            text.contains("intent_drift: 1 violation(s)")
                && text.contains("unclassified_events=3>0")
                && !text.contains("unclassified_events=6"),
            "{text}"
        );
    }

    #[test]
    fn critic_brief_injection_and_anti_churn_rule_contract() {
        let fix = Fixture::new("frontier_critic_brief", &[]);
        let long_brief = format!(
            "# Product Critic Brief\n- Add boss lantern bloom shader\n{}",
            "x".repeat(2200)
        );
        fix.commit_main(super::CRITIC_BRIEF, &long_brief, "docs: add critic brief");
        let dry = plan_mission(
            &fix.store,
            fix.mission,
            true,
            crate::serve::feature_map::read_map,
        )
        .expect("dry run");
        let text = dry["snapshot"].as_str().unwrap_or_default();
        let hdr = "External product critic brief (authoritative priority):\n";
        let (hp, tp, fp) = (
            text.find(hdr).expect("critic header"),
            text.find("Truth now:").expect("truth"),
            text.find("- undefined cap-open").expect("feature list"),
        );
        assert!(hp < tp && tp < fp);
        let body = text[hp + hdr.len()..tp].trim_end();
        assert!(
            body.starts_with("# Product Critic Brief\n- Add boss lantern bloom shader")
                && body.ends_with("...")
                && body.chars().count() <= super::CRITIC_BRIEF_MAX
                && text.contains(
                    "never plan pure defensive `NaN`/fractional/clamp micro-guard filler"
                )
        );

        fix.commit_main(super::CRITIC_BRIEF, "   \n\t\n", "docs: clear brief");
        let blank = plan_mission(
            &fix.store,
            fix.mission,
            true,
            crate::serve::feature_map::read_map,
        )
        .expect("dry blank");
        assert!(!blank["snapshot"].as_str().unwrap_or_default().contains(hdr));
    }

    #[test]
    fn autonomous_planner_wave_circuit_breaker_and_autoclear_contract() {
        let fix = Fixture::new("frontier_critic_breaker", &[]);
        crate::grading::init_topdown(&fix.store, false, None).expect("catalog");
        let mut bare = String::new();
        for (i, msg) in [
            "Frontier planner: mission 1, main aaa (task 10)",
            "Add bell resonance\n\nSpawn-Objective: 1\n",
            "Frontier planner (repair): mission 1, main bbb (task 11)",
            "Frontier planner: mission 1, main ccc (task 12)",
            "Polish lighting (objective 2, task 13)",
        ]
        .into_iter()
        .enumerate()
        {
            bare = fix.commit_main("src/a.rs", &format!("pub fn a() {{ let _ = {i}; }}\n"), msg);
        }
        assert_eq!(super::consecutive_autonomous_planner_waves(&bare), 2);
        let dry = plan_mission(
            &fix.store,
            fix.mission,
            true,
            crate::serve::feature_map::read_map,
        )
        .expect("dry self-critique");
        assert!(
            dry["snapshot"]
                .as_str()
                .unwrap_or_default()
                .contains("Self-critique reflection (wave 2")
        );
        for w in 3..=5 {
            bare = fix.commit_main(
                "src/a.rs",
                &format!("pub fn a() {{ let _ = {w}; }}\n"),
                &format!("Frontier planner: mission 1, wave {w}"),
            );
        }
        assert_eq!(super::consecutive_autonomous_planner_waves(&bare), 5);
        assert!(fix.due().is_empty() && fix.due().is_empty() && fix.tasks().is_empty());
        let key = format!("frontier_planner:{}:{}", fix.mission, super::CRITIC_TAG);
        assert_eq!(
            fix.alert_states(),
            [(key.clone(), "open".into(), Value::Null)]
        );

        fix.commit_main(
            super::CRITIC_BRIEF,
            "## Priority\n- Build chapter 2 boss arena\n",
            "docs: refresh frontier-brief.md with product critique",
        );
        assert_eq!(super::consecutive_autonomous_planner_waves(&bare), 0);
        assert!(fix.due().is_empty());
        assert_eq!(
            fix.alert_states(),
            [(
                key,
                "cleared".into(),
                json!("external product commit landed")
            )]
        );
        assert_eq!(fix.tasks().len(), 1);
    }

    #[test]
    fn repair_wave_not_blocked_by_autonomous_wave_cap() {
        let broken = json!({"id": 1, "title": "Done", "prompt": "p", "feature": "cap-done"});
        let rep = Fixture::new("frontier_critic_repair_allowed", &[("001.json", broken)]);
        crate::grading::init_topdown(&rep.store, false, None).expect("catalog");
        let mut bare = String::new();
        for w in 1..=5 {
            bare = rep.commit_main(
                "src/a.rs",
                &format!("pub fn a() {{ let _ = {w}; }}\n"),
                &format!("Frontier planner: m1 w{w}"),
            );
        }
        assert_eq!(super::consecutive_autonomous_planner_waves(&bare), 5);
        assert!(rep.pass().expect("repair wave unblocked") && rep.tasks().len() == 1);
    }
}

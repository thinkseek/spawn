//! `spawn prov durability`: shadow report of post-landing defect liability (never routes).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt::Write as _;

use serde_json::{Value, json};
use spawn_postgres::PostgresStore;
use spawn_postgres::provenance::{
    ProvChangeRecord, ProvEdgeRecord, ProvEntryClass, ProvEntryRecord, ProvSupersedes,
};

use super::index::{
    EVIDENCE_FIXES, EVIDENCE_LEVEL1, EVIDENCE_LEVEL2, EVIDENCE_UNVERIFIED, REASON_DEFECT,
};
use crate::Flags;

pub(crate) const WINDOW_LANDINGS: usize = 50;
pub(crate) const WINDOW_DAYS: u64 = 14;
const DAY_MS: i64 = 86_400_000;
const USAGE: &str = "usage: spawn prov durability [--source <source>] [--window-landings 50] [--window-days 14] [--json]";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Window {
    pub(crate) landings: usize,
    pub(crate) days: u64,
}

impl Default for Window {
    fn default() -> Self {
        Self {
            landings: WINDOW_LANDINGS,
            days: WINDOW_DAYS,
        }
    }
}

pub(crate) fn command(rest: &[String]) -> Result<i32, String> {
    let flags = Flags::parse_with_switches(rest, &["json"]).map_err(|e| format!("{e}\n{USAGE}"))?;
    if let Some(name) = flags
        .names()
        .find(|n| !matches!(*n, "source" | "window-landings" | "window-days"))
    {
        return Err(format!("unknown flag --{name}\n{USAGE}"));
    }
    let positive = |name: &str, default: u64| -> Result<u64, String> {
        flags.get(name).map_or(Ok(default), |text| {
            text.parse::<u64>()
                .ok()
                .filter(|v| *v > 0)
                .ok_or_else(|| format!("--{name} must be a positive number, not {text}"))
        })
    };
    let window = Window {
        landings: usize::try_from(positive("window-landings", WINDOW_LANDINGS as u64)?)
            .map_err(|_| "--window-landings is too large".to_string())?,
        days: positive("window-days", WINDOW_DAYS)?,
    };
    let domain = flags.get("source").map(|s| super::index::domain_of(&s));
    let report = report(&crate::open_store()?, domain.as_deref(), window)?;
    if flags.switch("json") {
        println!("{report}");
    } else {
        print!("{}", text(&report));
    }
    Ok(0)
}

#[derive(Debug, Default)]
pub(crate) struct Input {
    pub(crate) lands: Vec<ProvChangeRecord>,
    pub(crate) supersedes: Vec<ProvSupersedes>,
    pub(crate) entries: HashMap<i64, Vec<ProvEntryRecord>>,
    pub(crate) origins: HashMap<i64, ProvChangeRecord>,
}

pub(crate) fn report(
    store: &PostgresStore,
    domain: Option<&str>,
    window: Window,
) -> Result<Value, String> {
    let err = |e: spawn_core::port::StoreError| e.to_string();
    let lands = store.prov_land_changes(domain).map_err(err)?;
    let supersedes = store.prov_land_supersedes(domain).map_err(err)?;
    let targets: BTreeSet<i64> = supersedes
        .iter()
        .filter_map(|e| target_task(&e.edge.detail))
        .collect();
    let ids: Vec<i64> = lands
        .iter()
        .filter(|l| l.task_id.is_some_and(|t| targets.contains(&t)))
        .map(|l| l.id)
        .collect();
    let mut entries: HashMap<i64, Vec<ProvEntryRecord>> = HashMap::new();
    for entry in store.prov_entries_of(&ids).map_err(err)? {
        entries.entry(entry.change).or_default().push(entry);
    }
    let mut origin_ids: Vec<i64> = entries
        .values()
        .flatten()
        .filter_map(|e| e.origin)
        .collect();
    origin_ids.sort_unstable();
    origin_ids.dedup();
    let origins = store.prov_changes_by_ids(&origin_ids).map_err(err)?;
    let mut out = tally(
        &Input {
            lands,
            supersedes,
            entries,
            origins,
        },
        window,
    );
    out["domain"] = json!(domain);
    Ok(out)
}

fn target_task(detail: &Value) -> Option<i64> {
    detail.get("target_task").and_then(Value::as_i64)
}

#[derive(Debug, Default)]
struct Row {
    landed: BTreeSet<i64>,
    defects: BTreeSet<i64>,
    reverted: BTreeSet<i64>,
    fixes: BTreeSet<i64>,
}

enum Charge {
    Task(i64),
    Unattributed(Vec<Option<i64>>),
}

fn charge(input: &Input, target: i64, lands: &[&ProvChangeRecord]) -> Charge {
    let mut tasks = BTreeSet::new();
    for land in lands {
        for entry in input.entries.get(&land.id).into_iter().flatten() {
            if entry.class != ProvEntryClass::Generated {
                tasks.insert(entry.origin.map_or(Some(target), |o| {
                    input.origins.get(&o).and_then(|c| c.task_id)
                }));
            }
        }
    }
    match tasks.len() {
        0 => Charge::Task(target),
        1 => match tasks.into_iter().next().flatten() {
            Some(task) => Charge::Task(task),
            None => Charge::Unattributed(vec![None]),
        },
        _ => Charge::Unattributed(tasks.into_iter().collect()),
    }
}

struct Landings<'a> {
    of_task: HashMap<i64, Vec<&'a ProvChangeRecord>>,
    place: HashMap<i64, usize>,
}

impl<'a> Landings<'a> {
    fn new(lands: &'a [ProvChangeRecord]) -> Self {
        let mut of_task: HashMap<i64, Vec<&ProvChangeRecord>> = HashMap::new();
        let mut place: HashMap<i64, usize> = HashMap::new();
        let mut per_domain: HashMap<&str, usize> = HashMap::new();
        for land in lands {
            let counter = per_domain.entry(land.domain.as_str()).or_insert(0);
            place.insert(land.id, *counter);
            *counter += 1;
            if let Some(task) = land.task_id {
                of_task.entry(task).or_default().push(land);
            }
        }
        Self { of_task, place }
    }

    fn preset_of(&self, task: i64) -> Option<String> {
        self.of_task
            .get(&task)
            .and_then(|ls| ls.iter().find_map(|l| l.preset_id.clone()))
    }
}

struct Event<'a> {
    confirmed: bool,
    level1: bool,
    target: i64,
    lands: Vec<&'a ProvChangeRecord>,
    shown: Value,
}

fn event<'a>(
    landings: &Landings<'a>,
    edge: &ProvEdgeRecord,
    src: &ProvChangeRecord,
    window: Window,
) -> Result<Event<'a>, &'static str> {
    let target = target_task(&edge.detail).ok_or("no_target_task")?;
    if src.task_id == Some(target) {
        return Err("same_task");
    }
    let reason = edge.detail.get("reason").and_then(Value::as_str);
    let evidence = edge.detail.get("evidence").and_then(Value::as_str);
    let confirmed = reason == Some(REASON_DEFECT)
        && matches!(evidence, Some(EVIDENCE_LEVEL1 | EVIDENCE_LEVEL2));
    let reported = reason == Some(REASON_DEFECT) && evidence == Some(EVIDENCE_FIXES);
    if !confirmed && !reported {
        return Err(match (reason, evidence) {
            (Some(REASON_DEFECT), Some(EVIDENCE_UNVERIFIED)) => EVIDENCE_UNVERIFIED,
            (Some(REASON_DEFECT), _) => "defect_without_evidence",
            (Some("refactor"), _) => "refactor",
            (Some("format"), _) => "format",
            (Some("planned"), _) => "planned",
            (Some("requirement"), _) => "requirement",
            (Some(_), _) => "other_reason",
            (None, _) => "no_reason",
        });
    }
    let lands: Vec<&ProvChangeRecord> = landings
        .of_task
        .get(&target)
        .into_iter()
        .flatten()
        .copied()
        .filter(|l| l.domain == src.domain && l.id < src.id)
        .collect();
    let first = lands.first().ok_or("target_not_landed_before")?;
    let after = landings
        .place
        .get(&src.id)
        .zip(landings.place.get(&first.id))
        .map_or(usize::MAX, |(s, f)| s.saturating_sub(*f));
    let window_ms = i64::try_from(window.days)
        .unwrap_or(i64::MAX / DAY_MS)
        .saturating_mul(DAY_MS);
    let ms_after = src.at_ms.saturating_sub(first.at_ms);
    if after > window.landings || ms_after > window_ms {
        return Err("out_of_window");
    }
    Ok(Event {
        confirmed,
        level1: evidence == Some(EVIDENCE_LEVEL1),
        target,
        lands,
        shown: json!({
            "edge": edge.id, "target_task": target, "by_task": src.task_id,
            "by_change": src.change_id, "reason": reason, "evidence": evidence,
            "landings_after": after, "ms_after": ms_after,
        }),
    })
}

fn charged_preset(
    input: &Input,
    landings: &Landings,
    task: i64,
    lands: &[&ProvChangeRecord],
) -> Option<String> {
    landings.preset_of(task).or_else(|| {
        lands.iter().find_map(|land| {
            input
                .entries
                .get(&land.id)
                .into_iter()
                .flatten()
                .filter_map(|e| input.origins.get(&e.origin?))
                .find(|c| c.task_id == Some(task))
                .and_then(|c| c.preset_id.clone())
        })
    })
}

pub(crate) fn tally(input: &Input, window: Window) -> Value {
    let landings = Landings::new(&input.lands);
    let mut rows: BTreeMap<Option<String>, Row> = BTreeMap::new();
    for &task in landings.of_task.keys() {
        rows.entry(landings.preset_of(task))
            .or_default()
            .landed
            .insert(task);
    }
    let (mut not_scored, mut unattributed, mut defects, mut reported) =
        (BTreeMap::new(), Vec::new(), Vec::new(), Vec::new());
    for ProvSupersedes { edge, src } in &input.supersedes {
        let ev = match event(&landings, edge, src, window) {
            Ok(ev) => ev,
            Err(why) => {
                *not_scored.entry(why).or_insert(0u64) += 1;
                continue;
            }
        };
        let mut shown = ev.shown;
        match charge(input, ev.target, &ev.lands) {
            Charge::Unattributed(candidates) => {
                shown["candidates"] = json!(candidates);
                unattributed.push(shown);
            }
            Charge::Task(task) => {
                let preset = charged_preset(input, &landings, task, &ev.lands);
                shown["charged_task"] = json!(task);
                shown["preset_id"] = json!(preset);
                let row = rows.entry(preset).or_default();
                if ev.confirmed {
                    row.defects.insert(task);
                    if ev.level1 {
                        row.reverted.insert(task);
                    }
                    defects.push(shown);
                } else {
                    row.fixes.insert(task);
                    reported.push(shown);
                }
            }
        }
    }
    let presets: Vec<Value> = rows
        .into_iter()
        .map(|(preset, row)| {
            json!({
                "preset_id": preset, "landed_tasks": row.landed.len(),
                "confirmed_defects": row.defects.len(), "reverted_tasks": row.reverted.len(),
                "fixes_reported": row.fixes.len(),
            })
        })
        .collect();
    json!({
        "shadow": true, "window": {"landings": window.landings, "days": window.days},
        "landings": input.lands.len(), "presets": presets,
        "unattributed": unattributed.len(), "unattributed_events": unattributed,
        "defects": defects, "fixes": reported, "not_scored": not_scored,
    })
}

pub(crate) fn text(report: &Value) -> String {
    let mut out = format!(
        "durability (shadow only, never routes): window {} landings or {} days, {} landings\n",
        report["window"]["landings"], report["window"]["days"], report["landings"]
    );
    let _ = writeln!(
        out,
        "{:<32} {:>8} {:>9} {:>9} {:>7}",
        "preset_id", "landed", "defects", "reverted", "fixes"
    );
    for row in report["presets"].as_array().into_iter().flatten() {
        let _ = writeln!(
            out,
            "{:<32} {:>8} {:>9} {:>9} {:>7}",
            row["preset_id"].as_str().unwrap_or("(none)"),
            row["landed_tasks"].to_string(),
            row["confirmed_defects"].to_string(),
            row["reverted_tasks"].to_string(),
            row["fixes_reported"].to_string(),
        );
    }
    let _ = writeln!(out, "unattributed: {}", report["unattributed"]);
    out
}

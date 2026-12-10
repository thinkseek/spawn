//! The nine dimensions of one scope over one window, from a [`History`]
//! (docs/design.md §15).

use std::collections::BTreeMap;

use serde_json::{Map, Value, json};
use spawn_core::grading::{FRICTION_TOP_N, FrictionSummary, TaskDualLedger};

use super::history::{History, Kind};
use super::time::HOUR_MS;

/// Below this many landings (gate runs, for gate time) a dimension has no
/// value: `not enough data`.
pub(crate) const MIN_N: usize = 3;

/// Whom a measure covers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Scope {
    Fleet,
    Mission(i64),
}

impl Scope {
    fn holds(self, mission: Option<i64>) -> bool {
        match self {
            Self::Fleet => true,
            Self::Mission(id) => mission == Some(id),
        }
    }

    fn holds_any(self, missions: &[i64]) -> bool {
        match self {
            Self::Fleet => true,
            Self::Mission(id) => missions.contains(&id),
        }
    }

    fn mission(self) -> Option<i64> {
        match self {
            Self::Fleet => None,
            Self::Mission(id) => Some(id),
        }
    }
}

/// `[since, until)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Window {
    pub(crate) since: i64,
    pub(crate) until: i64,
}

impl Window {
    fn holds(self, at: i64) -> bool {
        self.since <= at && at < self.until
    }
}

/// The raw numbers of one scope over one window.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Counts {
    pub(crate) landed: usize,
    pub(crate) open_ms: i64,
    /// Lead times of the landings, sorted.
    pub(crate) lead_ms: Vec<i64>,
    /// The live landings' waits from their report to the deploy that put
    /// them live, sorted; and how many landings are not live yet
    /// (objective 081). A landing with no report counts in neither.
    pub(crate) report_to_live_ms: Vec<i64>,
    pub(crate) not_live: usize,
    /// How many of the live landings were live when they landed (objective
    /// 159: no deploy ships their mission's source).
    pub(crate) live_at_landing: usize,
    /// Where report to live is measured from (objective 095): the later of
    /// the window's start and the live record's; `None` with no deploy
    /// record. `live_covered`: the record starts at or before the window.
    pub(crate) live_measured_from: Option<i64>,
    pub(crate) live_covered: bool,
    pub(crate) first_pass: usize,
    pub(crate) marks: BTreeMap<Kind, usize>,
    pub(crate) tokens: i64,
    pub(crate) by_model: BTreeMap<String, i64>,
    /// Wall clocks of the gate runs, sorted.
    pub(crate) gate_runs: Vec<i64>,
    /// How many of them were the owner's judgings.
    pub(crate) owner_gate_runs: usize,
    /// The runs whose verdict decided nothing, and their wall clocks summed.
    pub(crate) undecided_gate_runs: usize,
    pub(crate) undecided_gate_ms: i64,
    /// Whether the queue is named (objective 158): autonomy counts and says
    /// the owner's two kinds too.
    pub(crate) queue: bool,
    /// The dual ledgers of the tasks the window closed in this scope
    /// (objective 680): what each proved on its work, and every system
    /// friction it met. Two books, never one.
    pub(crate) ledger: Vec<TaskDualLedger>,
}

impl Counts {
    fn count(&self, kind: Kind) -> usize {
        self.marks.get(&kind).copied().unwrap_or(0)
    }

    fn sum(&self, kinds: &[Kind]) -> usize {
        kinds.iter().map(|kind| self.count(*kind)).sum()
    }

    fn gate_ms(&self) -> i64 {
        self.gate_runs.iter().sum()
    }
}

/// The length of the union of `intervals` (an open end runs on), clipped to
/// `window`.
pub(crate) fn union_ms(intervals: &[(i64, Option<i64>)], window: Window) -> i64 {
    let mut clipped: Vec<(i64, i64)> = intervals
        .iter()
        .map(|(start, end)| {
            (
                (*start).max(window.since),
                end.unwrap_or(i64::MAX).min(window.until),
            )
        })
        .filter(|(start, end)| start < end)
        .collect();
    clipped.sort_unstable();
    let mut total = 0;
    let mut current: Option<(i64, i64)> = None;
    for (start, end) in clipped {
        current = match current {
            Some((open, close)) if start <= close => Some((open, close.max(end))),
            Some((open, close)) => {
                total += close - open;
                Some((start, end))
            }
            None => Some((start, end)),
        };
    }
    if let Some((open, close)) = current {
        total += close - open;
    }
    total
}

/// The counts of `scope` over `window`.
pub(crate) fn counts(history: &History, scope: Scope, window: Window) -> Counts {
    let mut counts = Counts {
        open_ms: union_ms(&history.open_intervals(scope.mission()), window),
        live_measured_from: history.live_from.map(|from| from.max(window.since)),
        live_covered: history.live_from.is_some_and(|from| from <= window.since),
        queue: history.queue,
        ledger: dual_ledger(history, scope, window),
        ..Counts::default()
    };
    // A landing before the live record began is neither live nor not live.
    let seen = |at: i64| history.live_from.is_some_and(|from| from <= at);
    for landing in &history.landings {
        if scope.holds(Some(landing.mission)) && window.holds(landing.at) {
            counts.landed += 1;
            counts.lead_ms.push(landing.lead_ms);
            counts.first_pass += usize::from(landing.first_pass);
            match (landing.report_to_live_ms, landing.reported_at) {
                _ if !seen(landing.at) => {}
                (Some(ms), _) => {
                    counts.report_to_live_ms.push(ms);
                    counts.live_at_landing += usize::from(landing.live_when_landed);
                }
                (None, Some(_)) => counts.not_live += 1,
                (None, None) => {}
            }
        }
    }
    counts.lead_ms.sort_unstable();
    counts.report_to_live_ms.sort_unstable();
    for mark in &history.marks {
        if scope.holds(mark.mission) && window.holds(mark.at) {
            *counts.marks.entry(mark.kind).or_insert(0) += 1;
        }
    }
    for tokens in &history.tokens {
        if scope.holds_any(&tokens.missions) && window.holds(tokens.at) {
            counts.tokens = counts.tokens.saturating_add(tokens.count);
            let model = counts.by_model.entry(tokens.model.clone()).or_insert(0);
            *model = model.saturating_add(tokens.count);
        }
    }
    for run in &history.gate_runs {
        if scope.holds(run.mission) && window.holds(run.at) {
            counts.gate_runs.push(run.ms);
            if run.owner {
                counts.owner_gate_runs += 1;
            }
            if run.undecided {
                counts.undecided_gate_runs += 1;
                counts.undecided_gate_ms = counts.undecided_gate_ms.saturating_add(run.ms);
            }
        }
    }
    counts.gate_runs.sort_unstable();
    counts
}

/// The dual ledgers of the tasks `scope` closed over `window`: a task is
/// judged when it landed or was accepted, or when its work was sent back
/// for quality; a task the record cancelled for other reasons is
/// [`spawn_core::grading::AgentTaskVerdict::Unjudged`] and is no sample.
pub(crate) fn dual_ledger(history: &History, scope: Scope, window: Window) -> Vec<TaskDualLedger> {
    let mut ledger: Vec<TaskDualLedger> = history
        .tasks
        .values()
        .filter(|task| scope.holds(Some(task.mission)))
        .filter(|task| task.closed_at.is_some_and(|closed| window.holds(closed)))
        .map(|task| {
            TaskDualLedger::classify(
                task.id,
                task.quality_rejections,
                task.frictions.clone(),
                task.landed || task.quality_rejections > 0,
            )
        })
        .collect();
    ledger.sort_unstable_by_key(|ledger| ledger.task_id);
    ledger
}

/// The system friction book of a scope's ledger (objective 680): the tax
/// over judged tasks, the tasks it hit, the time it wasted, and its Top-N
/// buckets. Additive beside the nine dimensions, which keep their own
/// meaning.
pub(crate) fn system_friction(counts: &Counts) -> Value {
    let summary = FrictionSummary::from_ledgers(&counts.ledger, FRICTION_TOP_N);
    let top: Vec<Value> = summary
        .top
        .iter()
        .map(|total| {
            json!({
                "bucket": total.bucket.as_str(),
                "incidents": total.incidents,
                "affected_tasks": total.affected_tasks,
                "wasted_secs": total.wasted_secs,
            })
        })
        .collect();
    json!({
        "incidents": summary.incidents,
        "affected_tasks": summary.affected_tasks,
        "judged_affected_tasks": summary.judged_affected_tasks,
        "wasted_secs": summary.wasted_secs,
        "judged_tasks": summary.judged_tasks,
        "tax": number(summary.tax_milli().map(Number::Milli)),
        "top": top,
    })
}

/// Whether `scope` has anything counted over `window`: a task open in it,
/// a landing, a mark, tokens or a gate run.
pub(crate) fn active(history: &History, scope: Scope, window: Window) -> bool {
    let counts = counts(history, scope, window);
    counts.open_ms > 0
        || counts.landed > 0
        || !counts.marks.is_empty()
        || counts.tokens > 0
        || !counts.gate_runs.is_empty()
        || history.tasks.values().any(|task| {
            scope.holds(Some(task.mission))
                && task.assigned_at < window.until
                && task.closed_at.is_none_or(|closed| closed > window.since)
        })
}

/// `numerator / denominator` in thousandths, rounded half away from zero;
/// `None` for a zero denominator. Exact: no float is rounded.
pub(crate) fn ratio_milli(numerator: i128, denominator: i128) -> Option<i64> {
    if denominator == 0 {
        return None;
    }
    let negative = (numerator < 0) != (denominator < 0);
    let (numerator, denominator) = (numerator.abs(), denominator.abs());
    let rounded = (numerator * 2000 + denominator) / (2 * denominator);
    let rounded = i64::try_from(rounded).ok()?;
    Some(if negative { -rounded } else { rounded })
}

/// The value at rank ceil(p/100 × n) of `sorted` (nearest rank).
pub(crate) fn nearest_rank(sorted: &[i64], percent: usize) -> Option<i64> {
    if sorted.is_empty() {
        return None;
    }
    let rank = (percent * sorted.len()).div_ceil(100).max(1);
    sorted.get(rank - 1).copied()
}

/// A value as the JSON says it: thousandths as a ratio with 3 decimals, or
/// a whole number (ms, tokens).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Number {
    Milli(i64),
    Whole(i64),
}

impl Number {
    pub(crate) fn json(self) -> Value {
        match self {
            #[allow(clippy::cast_precision_loss)]
            Self::Milli(milli) => json!(milli as f64 / 1000.0),
            Self::Whole(whole) => json!(whole),
        }
    }

    fn key(self) -> i64 {
        match self {
            Self::Milli(value) | Self::Whole(value) => value,
        }
    }
}

fn number(value: Option<Number>) -> Value {
    value.map_or(Value::Null, Number::json)
}

fn milli(numerator: impl Into<i128>, denominator: impl Into<i128>) -> Option<Number> {
    ratio_milli(numerator.into(), denominator.into()).map(Number::Milli)
}

fn whole(value: Option<i64>) -> Option<Number> {
    value.map(Number::Whole)
}

/// Which way a dimension is better.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Better {
    Higher,
    Lower,
}

impl Better {
    fn word(self) -> &'static str {
        match self {
            Self::Higher => "higher",
            Self::Lower => "lower",
        }
    }
}

/// `better`, `worse` or `same`: the rounded values compared by the
/// direction; `None` when either is missing.
pub(crate) fn trend(
    value: Option<Number>,
    previous: Option<Number>,
    better: Better,
) -> Option<&'static str> {
    let (value, previous) = (value?.key(), previous?.key());
    Some(match (value.cmp(&previous), better) {
        (std::cmp::Ordering::Equal, _) => "same",
        (std::cmp::Ordering::Greater, Better::Higher)
        | (std::cmp::Ordering::Less, Better::Lower) => "better",
        _ => "worse",
    })
}

/// One dimension before it is written: its value (none below the minimum
/// n), its n, its direction and its parts.
struct Dimension {
    value: Option<Number>,
    n: usize,
    better: Better,
    parts: Map<String, Value>,
}

fn usize_json(value: usize) -> Value {
    json!(value)
}

fn per_landed(counts: &Counts, enough: bool, numerator: impl Into<i128>) -> Option<Number> {
    if enough {
        milli(
            numerator,
            i128::try_from(counts.landed).unwrap_or(i128::MAX),
        )
    } else {
        None
    }
}

const NAMES: [&str; 9] = [
    "throughput",
    "lead_time",
    "first_pass",
    "rework",
    "autonomy",
    "reliability",
    "cost",
    "gate_time",
    "report_to_live",
];

const SEND_BACKS: [(Kind, &str); 4] = [
    (Kind::Rejected, "rejected"),
    (Kind::Conflict, "conflict"),
    (Kind::Incompatible, "incompatible"),
    (Kind::Reviewed, "reviewed"),
];

const INTERVENTIONS: [(Kind, &str); 4] = [
    (Kind::Command, "command"),
    (Kind::Resume, "resume"),
    (Kind::OwnerTask, "owner_task"),
    (Kind::CancelReassign, "cancel_reassign"),
];

/// The interventions when the queue is named (objective 158): the four,
/// then the owner's posts in the queue.
const WITH_QUEUE: [(Kind, &str); 6] = [
    (Kind::Command, "command"),
    (Kind::Resume, "resume"),
    (Kind::OwnerTask, "owner_task"),
    (Kind::CancelReassign, "cancel_reassign"),
    (Kind::OwnerDecision, "owner_decision"),
    (Kind::Steering, "steering"),
];

const FAILURES: [(Kind, &str); 4] = [
    (Kind::FailedCommand, "failed_command"),
    (Kind::SpentDelivery, "spent_delivery"),
    (Kind::Stall, "stall"),
    (Kind::GateInfrastructure, "gate_infrastructure"),
];

fn by_kind(counts: &Counts, kinds: &[(Kind, &str)]) -> Value {
    Value::Object(
        kinds
            .iter()
            .map(|(kind, name)| ((*name).to_string(), usize_json(counts.count(*kind))))
            .collect(),
    )
}

fn kinds(table: &[(Kind, &str)]) -> Vec<Kind> {
    table.iter().map(|(kind, _)| *kind).collect()
}

fn throughput(counts: &Counts, enough: bool) -> Dimension {
    let mut parts = Map::new();
    parts.insert("landed".into(), usize_json(counts.landed));
    parts.insert("open_hours".into(), number(milli(counts.open_ms, HOUR_MS)));
    let landed = i128::try_from(counts.landed).unwrap_or(i128::MAX);
    Dimension {
        value: if enough {
            milli(landed * i128::from(HOUR_MS), counts.open_ms)
        } else {
            None
        },
        n: counts.landed,
        better: Better::Higher,
        parts,
    }
}

fn lead_time(counts: &Counts, enough: bool) -> Dimension {
    let rank = |percent| {
        if enough {
            whole(nearest_rank(&counts.lead_ms, percent))
        } else {
            None
        }
    };
    let mut parts = Map::new();
    parts.insert("p90".into(), number(rank(90)));
    Dimension {
        value: rank(50),
        n: counts.landed,
        better: Better::Lower,
        parts,
    }
}

/// The performance north star (objective 081): how long a landing waits
/// from its task's last report to the deploy that puts it live, the median
/// and p90 by nearest rank over the window's live landings; `n` is how
/// many are live, `not_live` how many have no deploy yet (left out of the
/// figures). Enough at [`MIN_N`] live landings. Only landings at or after
/// the live record's start count (objective 095): `measured_from_ms` is
/// where the window's measuring starts (null with no deploy record), and
/// `covered` whether the record covers the whole window. `live_at_landing`
/// is how many of the live landings were live when they landed (objective
/// 159: a landing on a source no deploy ships).
fn report_to_live(counts: &Counts) -> Dimension {
    let live = counts.report_to_live_ms.len();
    let rank = |percent| {
        if live >= MIN_N {
            whole(nearest_rank(&counts.report_to_live_ms, percent))
        } else {
            None
        }
    };
    let mut parts = Map::new();
    parts.insert("p90".into(), number(rank(90)));
    parts.insert("not_live".into(), usize_json(counts.not_live));
    parts.insert("live_at_landing".into(), usize_json(counts.live_at_landing));
    parts.insert(
        "measured_from_ms".into(),
        counts.live_measured_from.map_or(Value::Null, Value::from),
    );
    parts.insert("covered".into(), json!(counts.live_covered));
    Dimension {
        value: rank(50),
        n: live,
        better: Better::Lower,
        parts,
    }
}

fn first_pass(counts: &Counts, enough: bool) -> Dimension {
    let mut parts = Map::new();
    parts.insert("first_pass".into(), usize_json(counts.first_pass));
    Dimension {
        value: per_landed(
            counts,
            enough,
            i128::try_from(counts.first_pass).unwrap_or(0),
        ),
        n: counts.landed,
        better: Better::Higher,
        parts,
    }
}

/// Rework, autonomy or reliability: the marks of `table` per landing.
fn marks_per_landing(
    counts: &Counts,
    enough: bool,
    table: &[(Kind, &str)],
    total: &str,
    breakdown: &str,
) -> Dimension {
    let sum = counts.sum(&kinds(table));
    let mut parts = Map::new();
    parts.insert(total.into(), usize_json(sum));
    parts.insert(breakdown.into(), by_kind(counts, table));
    Dimension {
        value: per_landed(counts, enough, i128::try_from(sum).unwrap_or(0)),
        n: counts.landed,
        better: Better::Lower,
        parts,
    }
}

/// Autonomy: the interventions per landing, and `retries`, a person's
/// commands sent again after a refusal (each intent counts once). When the
/// queue is named, the owner's posts in it are interventions too (objective
/// 158): the fleet's only, so a mission says them at 0.
fn autonomy(counts: &Counts, enough: bool) -> Dimension {
    let table: &[(Kind, &str)] = if counts.queue {
        &WITH_QUEUE
    } else {
        &INTERVENTIONS
    };
    let mut dimension = marks_per_landing(counts, enough, table, "interventions", "by_kind");
    dimension
        .parts
        .insert("retries".into(), usize_json(counts.count(Kind::Retry)));
    dimension
}

fn cost(counts: &Counts, enough: bool) -> Dimension {
    let by_model = counts
        .by_model
        .iter()
        .filter(|(_, tokens)| **tokens > 0)
        .map(|(model, tokens)| {
            (
                model.clone(),
                json!({
                    "tokens": tokens,
                    "per_landed": number(per_landed(counts, enough, *tokens)),
                }),
            )
        })
        .collect();
    let mut parts = Map::new();
    parts.insert("tokens".into(), json!(counts.tokens));
    parts.insert("by_model".into(), Value::Object(by_model));
    parts.insert("gate_ms".into(), json!(counts.gate_ms()));
    parts.insert(
        "gate_ms_per_landed".into(),
        number(per_landed(counts, enough, counts.gate_ms())),
    );
    Dimension {
        value: per_landed(counts, enough, counts.tokens),
        n: counts.landed,
        better: Better::Lower,
        parts,
    }
}

fn gate_time(counts: &Counts) -> Dimension {
    let runs = counts.gate_runs.len();
    let mut parts = Map::new();
    parts.insert("runs".into(), usize_json(runs));
    // Whose runs: a task's gatings and the owner's judgings (objective 061).
    parts.insert(
        "task_runs".into(),
        usize_json(runs.saturating_sub(counts.owner_gate_runs)),
    );
    parts.insert("owner_runs".into(), usize_json(counts.owner_gate_runs));
    // What the gate spent, and what of it decided nothing (objective 067):
    // only judged runs, each by its record's gate time.
    parts.insert("total_ms".into(), json!(counts.gate_ms()));
    parts.insert("undecided_ms".into(), json!(counts.undecided_gate_ms));
    parts.insert(
        "undecided_runs".into(),
        usize_json(counts.undecided_gate_runs),
    );
    Dimension {
        value: if runs >= MIN_N {
            whole(nearest_rank(&counts.gate_runs, 50))
        } else {
            None
        },
        n: runs,
        better: Better::Lower,
        parts,
    }
}

/// The nine dimensions of `counts`, in [`NAMES`] order.
fn dimensions_of(counts: &Counts) -> Vec<Dimension> {
    let enough = counts.landed >= MIN_N;
    vec![
        throughput(counts, enough),
        lead_time(counts, enough),
        first_pass(counts, enough),
        marks_per_landing(counts, enough, &SEND_BACKS, "send_backs", "by_verdict"),
        autonomy(counts, enough),
        marks_per_landing(counts, enough, &FAILURES, "events", "by_kind"),
        cost(counts, enough),
        gate_time(counts),
        report_to_live(counts),
    ]
}

/// The nine dimensions of `counts` as JSON, each with `value`, `n`,
/// `enough`, `better`, `previous`, `trend` and its parts; `previous` and
/// `trend` from `previous` (the previous window's counts), null without it.
pub(crate) fn dimensions(counts: &Counts, previous: Option<&Counts>) -> Value {
    let now = dimensions_of(counts);
    let before = previous.map(dimensions_of);
    let mut out = Map::new();
    for (index, (name, dimension)) in NAMES.iter().zip(now).enumerate() {
        let previous = before
            .as_ref()
            .and_then(|before| before.get(index))
            .and_then(|before| before.value);
        let mut object = Map::new();
        object.insert("value".into(), number(dimension.value));
        object.insert("n".into(), usize_json(dimension.n));
        object.insert("enough".into(), json!(dimension.n >= MIN_N));
        object.insert("better".into(), json!(dimension.better.word()));
        object.insert("previous".into(), number(previous));
        object.insert(
            "trend".into(),
            json!(trend(dimension.value, previous, dimension.better)),
        );
        object.extend(dimension.parts);
        out.insert((*name).to_string(), Value::Object(object));
    }
    Value::Object(out)
}

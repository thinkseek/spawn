//! Scorecard dimensions over a [`History`] and [`Window`].

use std::collections::BTreeMap;

use serde_json::{Map, Value, json};
use spawn_core::grading::{FRICTION_TOP_N, FrictionSummary, TaskDualLedger};
use spawn_core::stage_progress::AbGainRecord;

use super::ab::AbExperimentEntry;
use super::history::{History, Kind};
use super::time::{DAY_MS, HOUR_MS};

pub(crate) const MIN_N: usize = 3;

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

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct VerificationTally {
    pub(crate) ok: usize,
    pub(crate) total: usize,
    pub(crate) rolling_7d: bool,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct Counts {
    pub(crate) landed: usize,
    pub(crate) unlanded_closed: usize,
    pub(crate) open_ms: i64,
    pub(crate) lead_ms: Vec<i64>,
    pub(crate) report_to_live_ms: Vec<i64>,
    pub(crate) not_live: usize,
    pub(crate) live_at_landing: usize,
    pub(crate) live_measured_from: Option<i64>,
    pub(crate) live_covered: bool,
    pub(crate) first_pass: usize,
    pub(crate) clean_first_pass: usize,
    pub(crate) verifications: VerificationTally,
    pub(crate) marks: BTreeMap<Kind, usize>,
    pub(crate) tokens: i64,
    pub(crate) by_model: BTreeMap<String, i64>,
    pub(crate) gate_runs: Vec<i64>,
    pub(crate) owner_gate_runs: usize,
    pub(crate) undecided_gate_runs: usize,
    pub(crate) undecided_gate_ms: i64,
    pub(crate) queue: bool,
    pub(crate) ledger: Vec<TaskDualLedger>,
    pub(crate) ab_gains: Vec<AbGainRecord>,
    pub(crate) ab_experiments: Vec<AbExperimentEntry>,
}

impl Counts {
    fn count(&self, kind: Kind) -> usize {
        self.marks.get(&kind).copied().unwrap_or(0)
    }

    fn gate_ms(&self) -> i64 {
        self.gate_runs
            .iter()
            .fold(0_i64, |a, &ms| a.saturating_add(ms))
    }
}

pub(crate) fn union_ms(intervals: &[(i64, Option<i64>)], window: Window) -> i64 {
    let mut clipped: Vec<(i64, i64)> = intervals
        .iter()
        .map(|&(s, e)| (s.max(window.since), e.unwrap_or(i64::MAX).min(window.until)))
        .filter(|(s, e)| s < e)
        .collect();
    clipped.sort_unstable();
    let (mut total, mut cur): (i64, Option<(i64, i64)>) = (0, None);
    for (s, e) in clipped {
        cur = match cur {
            Some((o, c)) if s <= c => Some((o, c.max(e))),
            Some((o, c)) => {
                total = total.saturating_add(c.saturating_sub(o));
                Some((s, e))
            }
            None => Some((s, e)),
        };
    }
    total.saturating_add(cur.map_or(0, |(o, c)| c.saturating_sub(o)))
}

fn tally_verifications(history: &History, window: Window) -> VerificationTally {
    let tally = |w: Window| {
        history
            .verifications
            .iter()
            .filter(|v| w.holds(v.at))
            .fold((0usize, 0usize), |(ok, tot), v| {
                (ok + usize::from(v.ok), tot + 1)
            })
    };
    let (ok, tot) = tally(window);
    let use_rolling = tot < MIN_N && window.until.saturating_sub(window.since) < 7 * DAY_MS;
    let (rok, rtot) = if use_rolling {
        tally(Window {
            since: window.until.saturating_sub(7 * DAY_MS),
            until: window.until,
        })
    } else {
        (0, 0)
    };
    if rtot > tot {
        VerificationTally {
            ok: rok,
            total: rtot,
            rolling_7d: true,
        }
    } else {
        VerificationTally {
            ok,
            total: tot,
            rolling_7d: false,
        }
    }
}

pub(crate) fn counts(history: &History, scope: Scope, window: Window) -> Counts {
    let mut c = Counts {
        open_ms: union_ms(&history.open_intervals(scope.mission()), window),
        live_measured_from: history.live_from.map(|f| f.max(window.since)),
        live_covered: history.live_from.is_some_and(|f| f <= window.since),
        queue: history.queue,
        ledger: dual_ledger(history, scope, window),
        ..Counts::default()
    };
    let seen = |at: i64| history.live_from.is_some_and(|f| f <= at);
    for l in &history.landings {
        if scope.holds(Some(l.mission)) && window.holds(l.at) {
            c.landed += 1;
            c.lead_ms.push(l.lead_ms);
            c.first_pass += usize::from(l.quality.is_first_pass());
            c.clean_first_pass += usize::from(l.quality.is_clean_first_pass());
            match (l.report_to_live_ms, l.reported_at) {
                _ if !seen(l.at) => {}
                (Some(ms), _) => {
                    c.report_to_live_ms.push(ms);
                    c.live_at_landing += usize::from(l.live_when_landed);
                }
                (None, Some(_)) => c.not_live += 1,
                (None, None) => {}
            }
        }
    }
    for t in history.tasks.values() {
        if !t.landed
            && scope.holds(Some(t.mission))
            && t.cancelled_at.is_some_and(|at| window.holds(at))
        {
            c.unlanded_closed += 1;
        }
    }
    if matches!(scope, Scope::Fleet) {
        c.verifications = tally_verifications(history, window);
    }
    c.lead_ms.sort_unstable();
    c.report_to_live_ms.sort_unstable();
    for m in &history.marks {
        if scope.holds(m.mission) && window.holds(m.at) {
            *c.marks.entry(m.kind).or_insert(0) += 1;
        }
    }
    for t in &history.tokens {
        if scope.holds_any(&t.missions) && window.holds(t.at) {
            c.tokens = c.tokens.saturating_add(t.count);
            let e = c.by_model.entry(t.model.clone()).or_insert(0);
            *e = e.saturating_add(t.count);
        }
    }
    for r in &history.gate_runs {
        if scope.holds(r.mission) && window.holds(r.at) {
            c.gate_runs.push(r.ms);
            c.owner_gate_runs += usize::from(r.owner);
            if r.undecided {
                c.undecided_gate_runs += 1;
                c.undecided_gate_ms = c.undecided_gate_ms.saturating_add(r.ms);
            }
        }
    }
    for (at, mission, gain) in &history.ab_gains {
        if scope.holds(*mission) && window.holds(*at) {
            c.ab_gains.push(gain.clone());
        }
    }
    for exp in &history.ab_experiments {
        if scope.holds(exp.mission_id) && window.holds(exp.at_ms) {
            c.ab_experiments.push(exp.clone());
        }
    }
    c.gate_runs.sort_unstable();
    c
}

pub(crate) fn dual_ledger(history: &History, scope: Scope, window: Window) -> Vec<TaskDualLedger> {
    let mut ledger: Vec<TaskDualLedger> = history
        .tasks
        .values()
        .filter(|t| scope.holds(Some(t.mission)) && t.closed_at.is_some_and(|c| window.holds(c)))
        .map(|t| {
            TaskDualLedger::classify(
                t.id,
                t.quality_rejections,
                t.frictions.clone(),
                t.landed || t.quality_rejections > 0,
            )
        })
        .collect();
    ledger.sort_unstable_by_key(|l| l.task_id);
    ledger
}

pub(crate) fn system_friction(counts: &Counts) -> Value {
    let s = FrictionSummary::from_ledgers(&counts.ledger, FRICTION_TOP_N);
    let top: Vec<Value> = s
        .top
        .iter()
        .map(|t| {
            json!({
                "bucket": t.bucket.as_str(),
                "incidents": t.incidents,
                "affected_tasks": t.affected_tasks,
                "wasted_secs": t.wasted_secs,
            })
        })
        .collect();
    json!({
        "incidents": s.incidents,
        "affected_tasks": s.affected_tasks,
        "judged_affected_tasks": s.judged_affected_tasks,
        "wasted_secs": s.wasted_secs,
        "judged_tasks": s.judged_tasks,
        "tax": number(s.tax_milli().map(Number::Milli)),
        "top": top,
    })
}

pub(crate) fn active(history: &History, scope: Scope, window: Window) -> bool {
    let c = counts(history, scope, window);
    c.open_ms > 0
        || c.landed > 0
        || !c.marks.is_empty()
        || c.tokens > 0
        || !c.gate_runs.is_empty()
        || history.tasks.values().any(|t| {
            scope.holds(Some(t.mission))
                && t.assigned_at < window.until
                && t.closed_at.is_none_or(|cl| cl > window.since)
        })
}

pub(crate) fn ratio_milli(numerator: i128, denominator: i128) -> Option<i64> {
    if denominator == 0 {
        return None;
    }
    let neg = (numerator < 0) != (denominator < 0);
    let (n, d) = (numerator.abs(), denominator.abs());
    let rounded = i64::try_from((n * 2000 + d) / (2 * d)).ok()?;
    Some(if neg { -rounded } else { rounded })
}

pub(crate) fn nearest_rank(sorted: &[i64], percent: usize) -> Option<i64> {
    if sorted.is_empty() {
        return None;
    }
    sorted
        .get((percent * sorted.len()).div_ceil(100).max(1) - 1)
        .copied()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Number {
    Milli(i64),
    Whole(i64),
}

impl Number {
    pub(crate) fn json(self) -> Value {
        match self {
            #[allow(clippy::cast_precision_loss)]
            Self::Milli(m) => json!(m as f64 / 1000.0),
            Self::Whole(w) => json!(w),
        }
    }

    fn key(self) -> i64 {
        match self {
            Self::Milli(v) | Self::Whole(v) => v,
        }
    }
}

fn number(v: Option<Number>) -> Value {
    v.map_or(Value::Null, Number::json)
}

fn milli(n: impl Into<i128>, d: impl Into<i128>) -> Option<Number> {
    ratio_milli(n.into(), d.into()).map(Number::Milli)
}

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

pub(crate) fn trend(
    value: Option<Number>,
    previous: Option<Number>,
    better: Better,
) -> Option<&'static str> {
    let (v, p) = (value?.key(), previous?.key());
    Some(match (v.cmp(&p), better) {
        (std::cmp::Ordering::Equal, _) => "same",
        (std::cmp::Ordering::Greater, Better::Higher)
        | (std::cmp::Ordering::Less, Better::Lower) => "better",
        _ => "worse",
    })
}

struct Dimension {
    value: Option<Number>,
    n: usize,
    better: Better,
    parts: Value,
}

fn per_landed(counts: &Counts, enough: bool, numerator: impl Into<i128>) -> Option<Number> {
    enough
        .then(|| {
            milli(
                numerator,
                i128::try_from(counts.landed).unwrap_or(i128::MAX),
            )
        })
        .flatten()
}

pub(super) const NAMES: [&str; 9] = [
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

fn marks_per_landing(
    c: &Counts,
    enough: bool,
    table: &[(Kind, &str)],
    total: &str,
    breakdown: &str,
) -> Dimension {
    let sum: usize = table
        .iter()
        .fold(0, |a, (k, _)| a.saturating_add(c.count(*k)));
    let map: Map<String, Value> = table
        .iter()
        .map(|(k, n)| ((*n).to_string(), json!(c.count(*k))))
        .collect();
    Dimension {
        value: per_landed(c, enough, i128::try_from(sum).unwrap_or(0)),
        n: c.landed,
        better: Better::Lower,
        parts: json!({ total: sum, breakdown: map }),
    }
}

fn rank_of(sorted: &[i64], enough: bool, pct: usize) -> Option<Number> {
    enough
        .then(|| nearest_rank(sorted, pct).map(Number::Whole))
        .flatten()
}

fn dimensions_of(c: &Counts) -> Vec<Dimension> {
    let enough = c.landed >= MIN_N;
    let landed_i = i128::try_from(c.landed).unwrap_or(i128::MAX);
    let mut auto = marks_per_landing(
        c,
        enough,
        if c.queue {
            &WITH_QUEUE
        } else {
            &WITH_QUEUE[..4]
        },
        "interventions",
        "by_kind",
    );
    if let Some(obj) = auto.parts.as_object_mut() {
        obj.insert("retries".into(), json!(c.count(Kind::Retry)));
    }
    let by_model: Map<String, Value> = c
        .by_model
        .iter()
        .filter(|(_, t)| **t > 0)
        .map(|(m, t)| {
            (
                m.clone(),
                json!({"tokens": t, "per_landed": number(per_landed(c, enough, *t))}),
            )
        })
        .collect();
    let runs = c.gate_runs.len();
    let live = c.report_to_live_ms.len();
    vec![
        Dimension {
            value: enough
                .then(|| milli(landed_i * i128::from(HOUR_MS), c.open_ms))
                .flatten(),
            n: c.landed,
            better: Better::Higher,
            parts: json!({"landed": c.landed, "open_hours": number(milli(c.open_ms, HOUR_MS))}),
        },
        Dimension {
            value: rank_of(&c.lead_ms, enough, 50),
            n: c.landed,
            better: Better::Lower,
            parts: json!({"p90": number(rank_of(&c.lead_ms, enough, 90))}),
        },
        Dimension {
            value: per_landed(c, enough, i128::try_from(c.first_pass).unwrap_or(0)),
            n: c.landed,
            better: Better::Higher,
            parts: json!({"first_pass": c.first_pass}),
        },
        marks_per_landing(c, enough, &SEND_BACKS, "send_backs", "by_verdict"),
        auto,
        marks_per_landing(c, enough, &FAILURES, "events", "by_kind"),
        Dimension {
            value: per_landed(c, enough, c.tokens),
            n: c.landed,
            better: Better::Lower,
            parts: json!({
                "tokens": c.tokens,
                "by_model": by_model,
                "gate_ms": c.gate_ms(),
                "gate_ms_per_landed": number(per_landed(c, enough, c.gate_ms())),
            }),
        },
        Dimension {
            value: rank_of(&c.gate_runs, runs >= MIN_N, 50),
            n: runs,
            better: Better::Lower,
            parts: json!({
                "runs": runs,
                "task_runs": runs.saturating_sub(c.owner_gate_runs),
                "owner_runs": c.owner_gate_runs,
                "total_ms": c.gate_ms(),
                "undecided_ms": c.undecided_gate_ms,
                "undecided_runs": c.undecided_gate_runs,
            }),
        },
        Dimension {
            value: rank_of(&c.report_to_live_ms, live >= MIN_N, 50),
            n: live,
            better: Better::Lower,
            parts: json!({
                "p90": number(rank_of(&c.report_to_live_ms, live >= MIN_N, 90)),
                "not_live": c.not_live,
                "live_at_landing": c.live_at_landing,
                "measured_from_ms": c.live_measured_from,
                "covered": c.live_covered,
            }),
        },
    ]
}

pub(crate) fn dimensions(counts: &Counts, previous: Option<&Counts>) -> Value {
    let now = dimensions_of(counts);
    let before = previous.map(dimensions_of);
    let mut out = Map::new();
    for (i, (name, dim)) in NAMES.iter().zip(now).enumerate() {
        let prev = before.as_ref().and_then(|b| b.get(i)).and_then(|b| b.value);
        let mut obj = Map::new();
        obj.insert("value".into(), number(dim.value));
        obj.insert("n".into(), json!(dim.n));
        obj.insert("enough".into(), json!(dim.n >= MIN_N));
        obj.insert("better".into(), json!(dim.better.word()));
        obj.insert("previous".into(), number(prev));
        obj.insert("trend".into(), json!(trend(dim.value, prev, dim.better)));
        if let Value::Object(parts) = dim.parts {
            obj.extend(parts);
        }
        out.insert((*name).to_string(), Value::Object(obj));
    }
    Value::Object(out)
}

const TRUST_WEIGHTS: (i64, i64, i64, i64) = (35, 25, 20, 20);

fn interventions_total(c: &Counts) -> usize {
    let table = if c.queue {
        &WITH_QUEUE[..]
    } else {
        &WITH_QUEUE[..4]
    };
    table
        .iter()
        .fold(0, |a, (k, _)| a.saturating_add(c.count(*k)))
}

fn rate_milli(num: usize, den: usize) -> Option<i64> {
    ratio_milli(
        i128::try_from(num).unwrap_or(0),
        i128::try_from(den).unwrap_or(0),
    )
}

fn trust_parts(c: &Counts) -> (Option<Number>, usize, Value) {
    let closed = c.landed + c.unlanded_closed;
    let interventions = interventions_total(c);
    let completion = rate_milli(c.landed, closed);
    let clean_first_pass = if c.landed > 0 {
        rate_milli(c.clean_first_pass, c.landed)
    } else {
        (closed > 0).then_some(0)
    };
    let hands_off = if c.landed > 0 {
        rate_milli(c.landed, c.landed + interventions)
    } else {
        (closed > 0).then_some(0)
    };
    let verification = rate_milli(c.verifications.ok, c.verifications.total);
    let (w1, w2, w3, w4) = TRUST_WEIGHTS;
    let (weighted, w_sum) = [
        (completion, w1),
        (clean_first_pass, w2),
        (hands_off, w3),
        (verification, w4),
    ]
    .into_iter()
    .fold((0i128, 0i128), |(acc, ws), (v, w)| match v {
        Some(m) => (acc + i128::from(m) * i128::from(w), ws + i128::from(w)),
        None => (acc, ws),
    });
    let value = (closed >= MIN_N && w_sum > 0)
        .then(|| i64::try_from((weighted * 2 + w_sum) / (2 * w_sum)).ok())
        .flatten()
        .map(Number::Milli);
    let pillars = json!({
        "completion": {"weight": w1, "value": number(completion.map(Number::Milli)), "passed": c.landed, "total": closed},
        "clean_first_pass": {"weight": w2, "value": number(clean_first_pass.map(Number::Milli)), "passed": c.clean_first_pass, "total": c.landed},
        "hands_off": {"weight": w3, "value": number(hands_off.map(Number::Milli)), "interventions": interventions, "landed": c.landed},
        "verification": {"weight": w4, "value": number(verification.map(Number::Milli)), "passed": c.verifications.ok, "total": c.verifications.total, "rolling_7d": c.verifications.rolling_7d},
    });
    (value, closed, pillars)
}

pub(crate) fn trust(counts: &Counts, previous: Option<&Counts>) -> Value {
    let (value, n, pillars) = trust_parts(counts);
    let prev = previous.and_then(|p| trust_parts(p).0);
    json!({
        "value": number(value), "n": n, "enough": n >= MIN_N,
        "better": Better::Higher.word(), "previous": number(prev),
        "trend": trend(value, prev, Better::Higher), "pillars": pillars,
    })
}

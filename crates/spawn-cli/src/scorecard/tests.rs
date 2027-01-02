//! Scorecard contract matrices (docs/design.md §15): dual ledger, time/math,
//! nine dimensions, report-to-live, card rendering, transcript archive caching,
//! real PostgreSQL owner-judging integration, and CLI flag precedence.

#![cfg(test)]
#![allow(clippy::disallowed_methods)]

use std::path::PathBuf;

use serde_json::{Value, json};
use spawn_core::grading::TaskDualLedger;

use super::history::{Command, Facts, History, Record, stall_of};
use super::measure::{
    Better, Counts, MIN_N, Number, Scope, Window, dimensions, nearest_rank, ratio_milli,
    system_friction, tally_verifications, trend, union_ms,
};
use super::time::{DAY_MS, HOUR_MS, day_of, days, format_rfc3339, parse_rfc3339, parse_span};
use super::transcripts::{Message, Parsed, Reach, read_archive, read_archive_parsed};
use super::{Failure, When, card, reach_tokens, text, window};
use crate::deliver::delivery_of;

fn scope_holds(scope: Scope, mission: Option<i64>) -> bool {
    match scope {
        Scope::Fleet => true,
        Scope::Mission(id) => mission == Some(id),
    }
}

fn scope_holds_any(scope: Scope, missions: &[i64]) -> bool {
    match scope {
        Scope::Fleet => true,
        Scope::Mission(id) => missions.contains(&id),
    }
}

fn scope_mission(scope: Scope) -> Option<i64> {
    match scope {
        Scope::Fleet => None,
        Scope::Mission(id) => Some(id),
    }
}

fn dual_ledger(history: &History, scope: Scope, window: Window) -> Vec<TaskDualLedger> {
    let mut ledger: Vec<TaskDualLedger> = history
        .tasks
        .values()
        .filter(|t| {
            scope_holds(scope, Some(t.mission)) && t.closed_at.is_some_and(|c| window.holds(c))
        })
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

fn counts(history: &History, scope: Scope, window: Window) -> Counts {
    let mut c = Counts {
        open_ms: union_ms(&history.open_intervals(scope_mission(scope)), window),
        live_measured_from: history.live_from.map(|f| f.max(window.since)),
        live_covered: history.live_from.is_some_and(|f| f <= window.since),
        queue: history.queue,
        ledger: dual_ledger(history, scope, window),
        ..Counts::default()
    };
    let seen = |at: i64| history.live_from.is_some_and(|f| f <= at);
    for l in &history.landings {
        if scope_holds(scope, Some(l.mission)) && window.holds(l.at) {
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
            && scope_holds(scope, Some(t.mission))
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
        if scope_holds(scope, m.mission) && window.holds(m.at) {
            *c.marks.entry(m.kind).or_insert(0) += 1;
        }
    }
    for t in &history.tokens {
        if scope_holds_any(scope, &t.missions) && window.holds(t.at) {
            c.tokens = c.tokens.saturating_add(t.count);
            let e = c.by_model.entry(t.model.clone()).or_insert(0);
            *e = e.saturating_add(t.count);
        }
    }
    for r in &history.gate_runs {
        if scope_holds(scope, r.mission) && window.holds(r.at) {
            c.gate_runs.push(r.ms);
            c.owner_gate_runs += usize::from(r.owner);
            if r.undecided {
                c.undecided_gate_runs += 1;
                c.undecided_gate_ms = c.undecided_gate_ms.saturating_add(r.ms);
            }
        }
    }
    for (at, mission, gain) in &history.ab_gains {
        if scope_holds(scope, *mission) && window.holds(*at) {
            c.ab_gains.push(gain.clone());
        }
    }
    for exp in &history.ab_experiments {
        if scope_holds(scope, exp.mission_id) && window.holds(exp.at_ms) {
            c.ab_experiments.push(exp.clone());
        }
    }
    c.gate_runs.sort_unstable();
    c
}

fn t0() -> i64 {
    parse_rfc3339("2026-10-02T00:00:00Z").expect("time")
}

fn at(hours: i64) -> i64 {
    t0() + hours * HOUR_MS
}

fn mins(m: i64) -> i64 {
    at(0) + m * 60_000
}

fn win(since: i64, until: i64) -> Window {
    Window {
        since: at(since),
        until: at(until),
    }
}

fn dim(c: &Counts, prev: Option<&Counts>, name: &str) -> Value {
    dimensions(c, prev)[name].clone()
}

#[derive(Default)]
struct Story {
    control: Vec<Record>,
    commands: Vec<Command>,
    messages: Vec<Message>,
}

impl Story {
    fn rec(&mut self, when: i64, record: Value) -> &mut Self {
        let Value::Object(mut obj) = record else {
            panic!("not an object: {record}");
        };
        obj.insert("seq".into(), json!(self.control.len() + 1));
        obj.insert("at".into(), json!(when));
        self.control
            .push(serde_json::from_value(Value::Object(obj)).expect("record"));
        self
    }

    fn mission(&mut self, id: i64, gate: bool) -> &mut Self {
        self.rec(at(-100), json!({"type": "mission.added", "id": id}));
        if gate {
            self.rec(
                at(-100),
                json!({"type": "mission.configured", "id": id, "gate": "/g", "accept": "gate"}),
            );
        }
        self
    }

    fn assign(
        &mut self,
        when: i64,
        id: i64,
        mission: i64,
        obj: Option<i64>,
        by: &str,
    ) -> &mut Self {
        self.rec(
            when,
            json!({"type": "task.assigned", "id": id, "mission_id": mission,
                   "agent_id": format!("agent_{id}"), "session_id": format!("session_{id}"),
                   "objective": obj, "brief": format!("brief {}", obj.unwrap_or(id)),
                   "created_by": by}),
        )
    }

    fn task(&mut self, id: i64, record: &str, when: i64) -> &mut Self {
        self.rec(when, json!({"type": record, "id": id}))
    }

    fn gated(&mut self, when: i64, id: i64, verdict: &str, stage_ms: Option<i64>) -> &mut Self {
        self.rec(
            when,
            json!({"type": "task.gated", "id": id, "verdict": verdict, "stage_ms": stage_ms}),
        )
    }

    fn reviewed(&mut self, when: i64, id: i64, accepted: bool) -> &mut Self {
        self.rec(
            when,
            json!({"type": "task.reviewed", "id": id, "accepted": accepted}),
        )
    }

    fn reviewed_refusal(&mut self, when: i64, id: i64, kind: Option<&str>) -> &mut Self {
        let mut obj =
            json!({"type": "task.reviewed", "id": id, "accepted": false, "quality": false});
        if let Some(k) = kind {
            obj["refusal_kind"] = json!(k);
        }
        self.rec(when, obj)
    }

    fn cancelled(&mut self, when: i64, id: i64, by: Option<&str>) -> &mut Self {
        self.rec(when, json!({"type": "task.cancelled", "id": id, "by": by}))
    }

    fn cmd(
        &mut self,
        principal: &str,
        key: &str,
        session: &str,
        created: i64,
        outcome: (Option<bool>, Option<&str>),
        stalls: &[&str],
    ) -> &mut Self {
        let id = i64::try_from(self.commands.len()).expect("few") + 1;
        self.commands.push(Command {
            id,
            principal: principal.to_string(),
            key: key.to_string(),
            session_id: session.to_string(),
            action: Some("input".to_string()),
            created_at_ms: created,
            finished_at_ms: outcome.0.map(|_| created + 1000),
            succeeded: outcome.0,
            error: outcome.1.map(str::to_string),
            stalls: stalls.iter().map(|t| (*t).to_string()).collect(),
            intent: None,
            intent_at_ms: None,
        });
        self
    }

    fn message(&mut self, agent: &str, when: i64, model: &str, tokens: i64) -> &mut Self {
        let id = format!("msg_{}", self.messages.len());
        self.messages.push(Message {
            agent: agent.to_string(),
            id,
            at_ms: when,
            model: model.to_string(),
            tokens,
        });
        self
    }

    fn history(&self) -> History {
        self.history_with(None, None)
    }

    fn history_with(&self, live_from_ms: Option<i64>, undeployed: Option<&[i64]>) -> History {
        let facts = Facts {
            control: self.control.clone(),
            commands: self.commands.clone(),
            owner_runs_from_ms: None,
            live_from_ms,
            undeployed_missions: undeployed.map(|ids| ids.iter().copied().collect()),
        };
        History::from_record(&facts, &self.messages)
    }
}

fn three_landings(story: &mut Story, first: i64) {
    for (idx, start) in [first, first + 3, first + 6].into_iter().enumerate() {
        let id = 100 + i64::try_from(idx).expect("small") + first;
        story
            .assign(at(start), id, 1, None, "spawn_supervisor")
            .task(id, "task.delivered", at(start))
            .task(id, "task.landed", at(start + 2));
    }
}

fn small_card_story() -> Story {
    let mut story = Story::default();
    story.mission(1, true).mission(2, false).mission(3, false);
    three_landings(&mut story, 1);
    story
        .assign(at(-20), 50, 1, None, "spawn-integrate")
        .task(50, "task.landed", at(-18))
        .assign(at(-12), 51, 1, None, "spawn-integrate")
        .task(51, "task.landed", at(-8))
        .assign(at(20), 60, 3, None, "spawn_supervisor");
    story
}

fn ledger_of(history: &History) -> Vec<(i64, String, Vec<String>)> {
    counts(history, Scope::Fleet, win(0, 24))
        .ledger
        .iter()
        .map(|row| {
            let verdict = match row.agent {
                spawn_core::grading::AgentTaskVerdict::FirstPass {} => "first_pass".to_string(),
                spawn_core::grading::AgentTaskVerdict::Reworked { quality_rejections } => {
                    format!("reworked:{quality_rejections}")
                }
                spawn_core::grading::AgentTaskVerdict::Unjudged {} => "unjudged".to_string(),
            };
            (
                row.task_id,
                verdict,
                row.frictions
                    .iter()
                    .map(|f| f.bucket.as_str().to_string())
                    .collect(),
            )
        })
        .collect()
}

fn temp_archive(tag: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    let root = std::env::temp_dir().join(format!("spawn-sc-{tag}-{}-{nanos}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    root
}

fn transcript_line(ts: &str, id: &str, model: &str, u: [u64; 4]) -> String {
    format!(
        "{{\"type\":\"assistant\",\"timestamp\":\"{ts}\",\"message\":{{\"id\":\"{id}\",\"model\":\"{model}\",\
         \"usage\":{{\"input_tokens\":{},\"cache_creation_input_tokens\":{},\"cache_read_input_tokens\":{},\"output_tokens\":{}}}}}}}\n",
        u[0], u[1], u[2], u[3]
    )
}

#[test]
fn dual_ledger_and_system_friction_matrix() {
    // 1. Friction vs quality rejections + refusal_kind buckets + window/scope clipping.
    let mut s = Story::default();
    s.mission(1, true);
    s.assign(at(0), 1, 1, None, "spawn_supervisor")
        .gated(at(1), 1, "conflict", Some(60_000))
        .task(1, "task.landed", at(2))
        .assign(at(0), 2, 1, None, "spawn_supervisor")
        .gated(at(1), 2, "host_fault", Some(30_000))
        .task(2, "task.landed", at(2))
        .assign(at(0), 3, 1, None, "spawn_supervisor")
        .gated(at(1), 3, "rejected", Some(10_000))
        .task(3, "task.landed", at(2))
        .assign(at(0), 4, 1, None, "spawn_supervisor")
        .reviewed_refusal(at(1), 4, None)
        .task(4, "task.landed", at(2))
        .assign(at(0), 5, 1, None, "spawn_supervisor")
        .reviewed_refusal(at(1), 5, Some("classifier_trip"))
        .task(5, "task.landed", at(2))
        .assign(at(0), 6, 1, None, "spawn_supervisor")
        .cancelled(at(1), 6, Some("human"))
        .assign(at(-48), 7, 1, None, "spawn_supervisor")
        .task(7, "task.landed", at(-46));
    let h = s.history();
    assert_eq!(
        ledger_of(&h),
        vec![
            (1, "first_pass".into(), vec!["lease_or_patch_cap".into()]),
            (2, "first_pass".into(), vec!["controller_host_fault".into()]),
            (3, "reworked:1".into(), vec![]),
            (4, "first_pass".into(), vec!["handoff_schema_reject".into()]),
            (5, "first_pass".into(), vec!["prompt_safety_trip".into()]),
            (6, "unjudged".into(), vec![]),
        ]
    );
    let f = system_friction(&counts(&h, Scope::Fleet, win(0, 24)));
    assert_eq!(
        (
            &f["judged_tasks"],
            &f["judged_affected_tasks"],
            &f["incidents"],
            &f["wasted_secs"],
            &f["tax"]
        ),
        // 60s conflict + 30s host_fault + 2 * 3600s review refusals (at(0) -> at(1)).
        (&json!(5), &json!(4), &json!(4), &json!(7290), &json!(0.8))
    );
    let card_d = dimensions(&counts(&h, Scope::Fleet, win(0, 24)), None);
    assert_eq!(card_d["rework"]["by_verdict"]["conflict"], json!(1));
    assert_eq!(
        card_d["reliability"]["by_kind"]["gate_infrastructure"],
        json!(1)
    );
    assert!(counts(&h, Scope::Fleet, win(10, 24)).ledger.is_empty());
    assert!(counts(&h, Scope::Mission(9), win(0, 24)).ledger.is_empty());

    // 2. Unjudged cancellation with friction never dilutes judged tax.
    let mut u = Story::default();
    u.mission(1, false)
        .assign(at(0), 1, 1, None, "spawn_supervisor")
        .reviewed_refusal(at(1), 1, Some("draft_only"))
        .cancelled(at(2), 1, None)
        .assign(at(0), 2, 1, None, "spawn_supervisor")
        .reviewed(at(1), 2, false)
        .cancelled(at(2), 2, None);
    let uf = system_friction(&counts(&u.history(), Scope::Fleet, win(0, 24)));
    assert_eq!(
        (
            &uf["judged_tasks"],
            &uf["affected_tasks"],
            &uf["judged_affected_tasks"],
            &uf["tax"]
        ),
        (&json!(1), &json!(1), &json!(0), &json!(0.0))
    );
}

#[test]
fn landing_infra_stale_drift_and_resume_actor_semantics() {
    let mut sem = Story::default();
    sem.mission(1, true)
        .assign(at(0), 10, 1, None, "spawn_supervisor")
        .rec(
            at(1),
            json!({"type": "task.gated", "id": 10, "verdict": "rejected", "refusal_kind": "landing_infra", "gate_ms": 0}),
        )
        .task(10, "task.landed", at(2))
        .assign(at(0), 11, 1, None, "spawn_supervisor")
        .rec(
            at(1),
            json!({"type": "task.gated", "id": 11, "verdict": "rejected", "reason": "verify_chain refused task #11: sig", "gate_ms": 0}),
        )
        .rec(
            at(1),
            json!({"type": "task.gated", "id": 11, "verdict": "rejected", "reason": "graft quarantine rejected: policy", "gate_ms": 0}),
        )
        .task(11, "task.landed", at(2))
        .assign(at(0), 12, 1, None, "spawn_supervisor")
        .rec(
            at(1),
            json!({"type": "task.gated", "id": 12, "verdict": "stale", "gate_ms": 15_000}),
        )
        .rec(at(1), json!({"type": "task.drifted", "id": 12}))
        .task(12, "task.landed", at(2))
        .rec(at(3), json!({"type": "mission.resumed", "id": 1, "by": "owner"}))
        .rec(at(3), json!({"type": "mission.resumed", "id": 1, "by": "auto-recovery"}))
        .rec(at(3), json!({"type": "mission.resumed", "id": 1}));
    let sem_h = sem.history();
    assert_eq!(
        ledger_of(&sem_h),
        vec![
            (10, "first_pass".into(), vec!["lease_or_patch_cap".into()]),
            (
                11,
                "first_pass".into(),
                vec!["lease_or_patch_cap".into(), "lease_or_patch_cap".into()]
            ),
            (
                12,
                "first_pass".into(),
                vec!["lease_or_patch_cap".into(), "drift_and_stall".into()]
            ),
        ]
    );
    let sem_d = dimensions(&counts(&sem_h, Scope::Fleet, win(0, 24)), None);
    assert_eq!(sem_d["first_pass"]["first_pass"], json!(3));
    assert_eq!(sem_d["rework"]["by_verdict"]["rejected"], json!(0));
    assert_eq!(
        sem_d["reliability"]["by_kind"]["gate_infrastructure"],
        json!(3)
    );
    assert_eq!(sem_d["autonomy"]["by_kind"]["resume"], json!(1));
}

#[test]
fn scorecard_excludes_note_infra_and_omitted_quality_remote_refusal() {
    let mut story = Story::default();
    story
        .mission(1, true)
        .assign(at(0), 20, 1, None, "spawn_supervisor")
        .rec(
            at(1),
            json!({"type": "task.reviewed", "id": 20, "accepted": false, "by": "remote-report-refused", "note": "handoff too large"}),
        )
        .task(20, "task.landed", at(2))
        .assign(at(0), 21, 1, None, "spawn_supervisor")
        .rec(
            at(1),
            json!({"type": "task.gated", "id": 21, "verdict": "rejected", "reason": "gate stopped", "note": "base does not build", "gate_ms": 0}),
        )
        .rec(
            at(1),
            json!({"type": "task.gated", "id": 21, "verdict": "rejected", "reason": "unrelated", "note": "verify_chain: untrusted_verifier_digest", "gate_ms": 0}),
        )
        .task(21, "task.landed", at(2));
    let h = story.history();
    assert_eq!(
        ledger_of(&h),
        vec![
            (
                20,
                "first_pass".into(),
                vec!["handoff_schema_reject".into()]
            ),
            (
                21,
                "first_pass".into(),
                vec!["lease_or_patch_cap".into(), "lease_or_patch_cap".into()],
            ),
        ]
    );
    let d = dimensions(&counts(&h, Scope::Fleet, win(0, 24)), None);
    assert_eq!(d["first_pass"]["first_pass"], json!(1));
    assert_eq!(d["rework"]["by_verdict"]["rejected"], json!(0));
    assert_eq!(d["reliability"]["by_kind"]["gate_infrastructure"], json!(2));
}

#[test]
fn review_handoff_schema_reject_records_elapsed_wasted_secs_capped_at_day() {
    let mut story = Story::default();
    story
        .mission(1, true)
        .assign(at(0), 30, 1, None, "spawn_supervisor")
        .task(30, "task.delivered", at(0) + 10_000)
        .rec(
            at(0) + 45_000,
            json!({"type": "task.reviewed", "id": 30, "accepted": false, "by": "remote-report-refused", "note": "handoff too large"}),
        )
        .rec(
            at(0) + 45_000 + 90_000_000,
            json!({"type": "task.reviewed", "id": 30, "accepted": false, "by": "remote-report-refused", "note": "handoff too large"}),
        )
        .rec(
            at(0) + 45_000 + 90_100_000,
            json!({"type": "task.reviewed", "id": 30, "accepted": false, "by": "remote-report-refused", "review_job_ms": 12_500, "note": "handoff too large"}),
        )
        .task(30, "task.landed", at(0) + 91_000_000);
    let h = story.history();
    let f = &h.tasks[&30].frictions;
    assert_eq!(f.len(), 3);
    assert_eq!(f[0].bucket.as_str(), "handoff_schema_reject");
    assert_eq!(f[0].wasted_secs, 35);
    assert_eq!(f[1].wasted_secs, 86_400);
    assert_eq!(f[2].wasted_secs, 12);
}

#[test]
fn refresh_facts_drift_is_not_counted_as_friction() {
    let mut s = Story::default();
    s.mission(1, true)
        .assign(at(0), 20, 1, None, "spawn_supervisor")
        .rec(
            at(1),
            json!({"type": "task.drifted", "id": 20, "drift_action": "refresh_facts"}),
        )
        .task(20, "task.landed", at(2));
    assert_eq!(
        ledger_of(&s.history()),
        vec![(20, "first_pass".into(), Vec::<String>::new())]
    );
}

#[test]
fn time_window_and_math_primitives_matrix() {
    assert_eq!(parse_rfc3339("1970-01-01T00:00:00Z"), Some(0));
    assert_eq!(
        parse_rfc3339("2026-10-02T02:00:00.123+02:00"),
        Some(t0() + 123)
    );
    assert_eq!(parse_rfc3339("2026-10-01T19:00:00-05:00"), Some(t0()));
    assert_eq!(parse_rfc3339("2026-10-02"), Some(t0()));
    for bad in [
        "2026-02-29T00:00:00Z",
        "2026-13-01T00:00:00Z",
        "2026-10-02T00:00:00",
        "36h",
        "",
    ] {
        assert_eq!(parse_rfc3339(bad), None, "{bad}");
    }
    assert_eq!(parse_span("36h"), Some(36 * HOUR_MS));
    assert_eq!(parse_span("2w"), Some(14 * DAY_MS));
    for bad in ["0h", "-3h", "3y", "3.5h", ""] {
        assert_eq!(parse_span(bad), None, "{bad}");
    }
    assert_eq!(format_rfc3339(t0() + 1), "2026-10-02T00:00:00.001Z");
    assert_eq!(day_of(t0() - 1), "2026-10-01");
    assert_eq!(
        days(at(6), at(30)),
        vec![
            ("2026-10-02".into(), at(6), at(24)),
            ("2026-10-03".into(), at(24), at(30)),
        ]
    );
    assert_eq!(
        window(
            Some(When::Ago(36 * HOUR_MS)),
            Some(When::At(at(48))),
            at(5000)
        ),
        Ok(win(12, 48))
    );
    assert!(matches!(
        window(Some(When::At(at(5))), Some(When::At(at(5))), at(100)),
        Err(Failure::Request(_))
    ));
    assert!(matches!(
        window(Some(When::Ago(401 * DAY_MS)), None, at(100)),
        Err(Failure::Request(_))
    ));
    for ((n, d), want) in [
        ((6, 35), Some(171)),
        ((1, 2000), Some(1)),
        ((-1, 2000), Some(-1)),
        ((999, 2_000_000), Some(0)),
        ((5, 0), None),
    ] {
        assert_eq!(ratio_milli(n, d), want);
    }
    assert_eq!(nearest_rank(&[2, 4, 5, 6, 7, 8], 50), Some(5));
    assert_eq!(nearest_rank(&[2, 4, 5, 6, 7, 8], 90), Some(8));
    assert_eq!(nearest_rank(&[], 50), None);
    assert_eq!(
        union_ms(
            &[(at(-30), Some(at(2))), (at(1), Some(at(5))), (at(40), None)],
            win(0, 48)
        ),
        13 * HOUR_MS
    );
    let m = |v| Some(Number::Milli(v));
    assert_eq!(trend(m(250), m(171), Better::Higher), Some("better"));
    assert_eq!(trend(m(171), m(250), Better::Lower), Some("better"));
    assert_eq!(trend(m(500), m(500), Better::Lower), Some("same"));
    assert_eq!(trend(None, m(500), Better::Lower), None);
    assert_eq!(delivery_of("deliver-6-2-retry-3"), Some((6, "deliver-6-2")));
    assert_eq!(delivery_of("deliver-6"), None);
    assert_eq!(
        stall_of("session_r1 stall-9-activity-1"),
        Some(("stall-9-activity-1", 9))
    );
    assert_eq!(stall_of("missions stall-mission-1-halted-5"), None);
}

#[test]
fn dimensions_min_n_throughput_lead_and_rework_matrix() {
    // Below MIN_N: values null, counts intact; 3rd landing unlocks values.
    let mut s = Story::default();
    s.mission(1, false).mission(2, true);
    for id in [1, 2] {
        s.assign(at(id), id, 1, None, "spawn_supervisor")
            .task(id, "task.delivered", at(id))
            .gated(at(id + 1), id, "rejected", Some(60_000))
            .reviewed(at(id + 2), id, true);
    }
    s.message("agent_1", at(1) + 1, "m", 500);
    let two = counts(&s.history(), Scope::Fleet, win(0, 24));
    let d2 = dimensions(&two, None);
    assert_eq!(MIN_N, 3);
    assert_eq!(
        (
            &d2["throughput"]["value"],
            &d2["throughput"]["enough"],
            &d2["cost"]["by_model"]["m"]["tokens"]
        ),
        (&Value::Null, &json!(false), &json!(500))
    );
    // Review only lands on ungated missions; over_budget closes task permanently.
    s.assign(at(5), 3, 1, None, "spawn_supervisor")
        .reviewed(at(7), 3, true)
        .reviewed(at(8), 3, true)
        .assign(at(0), 4, 2, Some(9), "spawn-integrate")
        .reviewed(at(1), 4, true)
        .task(4, "task.over_budget", at(4))
        .task(4, "task.landed", at(6));
    let h = s.history();
    assert_eq!(
        h.landings
            .iter()
            .map(|l| (l.task, l.at))
            .collect::<Vec<_>>(),
        vec![(1, at(3)), (2, at(4)), (3, at(7))]
    );
    let d3 = dimensions(&counts(&h, Scope::Fleet, win(0, 24)), None);
    assert_eq!(d3["throughput"]["enough"], json!(true));
    assert_eq!(d3["throughput"]["landed"], json!(3));

    // Lead time runs from objective's first try; first_pass & rework count send-backs by verdict.
    let mut lr = Story::default();
    lr.mission(1, true).mission(2, false);
    lr.assign(at(0), 1, 1, Some(5), "spawn-integrate")
        .cancelled(at(2), 1, None)
        .assign(at(2), 2, 1, Some(5), "spawn-integrate")
        .gated(at(3), 2, "rejected", None)
        .gated(at(4), 2, "conflict", None)
        .task(2, "task.landed", at(5))
        .assign(at(6), 3, 1, Some(5), "spawn-integrate")
        .gated(at(7), 3, "aborted", None)
        .task(3, "task.landed", at(8))
        .assign(at(9), 4, 2, None, "spawn_supervisor")
        .reviewed(at(10), 4, false)
        .reviewed(at(11), 4, true);
    let lh = lr.history();
    let leads: Vec<(i64, i64)> = lh
        .landings
        .iter()
        .map(|l| (l.task, l.lead_ms / HOUR_MS))
        .collect();
    assert_eq!(leads, vec![(2, 5), (3, 2), (4, 2)]);
    let fleet = counts(&lh, Scope::Fleet, win(0, 24));
    assert_eq!(dim(&fleet, None, "first_pass")["first_pass"], json!(1));
    assert_eq!(
        dim(&fleet, None, "rework")["by_verdict"],
        json!({"rejected": 1, "conflict": 1, "incompatible": 0, "reviewed": 1})
    );
}

fn build_autonomy_reliability_story() -> Story {
    let mut s = Story::default();
    s.mission(1, true).mission(2, false);
    s.assign(at(1), 1, 2, None, "human")
        .task(1, "task.delivered", at(1))
        .task(1, "task.landed", at(7))
        .assign(at(2), 2, 1, Some(7), "spawn-integrate")
        .cancelled(at(3), 2, None)
        .assign(at(4), 3, 1, Some(7), "spawn-integrate")
        .rec(
            at(8),
            json!({"type": "mission.resumed", "id": 1, "by": "human"}),
        )
        .rec(
            at(8),
            json!({"type": "mission.resumed", "id": 1, "by": "auto-recovery"}),
        )
        .rec(at(8), json!({"type": "mission.resumed", "id": 1}))
        .cmd(
            "human",
            "board-1",
            "session_1",
            at(9),
            (Some(false), None),
            &[],
        )
        .cmd(
            "human",
            "board-2",
            "session_1",
            at(10),
            (Some(true), None),
            &[],
        )
        .cmd(
            "spawn",
            "cli-1",
            "elsewhere",
            at(11),
            (Some(true), None),
            &[],
        )
        .cmd(
            "spawn-dispatch",
            "deliver-3-0",
            "session_3",
            at(5),
            (Some(false), Some("host")),
            &[],
        );
    for retry in 1..=3 {
        s.cmd(
            "spawn-dispatch",
            &format!("deliver-3-0-retry-{retry}"),
            "session_3",
            at(5) + retry * 60_000,
            (Some(false), Some("host")),
            &[],
        );
    }
    s.cmd(
        "spawn-dispatch",
        "dispatch-late",
        "session_3",
        at(24) - 500,
        (Some(false), Some("lost")),
        &[],
    )
    .cmd(
        "spawn-dispatch",
        "digest-1",
        "session_supervisor",
        at(12),
        (Some(true), None),
        &["session_3 stall-3-activity-1"],
    )
    .cmd(
        "spawn-dispatch",
        "digest-2",
        "session_supervisor",
        at(13),
        (Some(true), None),
        &[
            "session_3 stall-3-activity-1",
            "session_3 stall-3-judgement-2",
        ],
    )
    .message("agent_1", at(0), "opus", 1)
    .message("agent_1", at(2), "opus", 6500)
    .message("agent_supervisor", at(6), "opus", 100);
    s.commands[0].intent = Some(1);
    s.commands[0].intent_at_ms = Some(at(9));
    s.commands[1].intent = Some(1);
    s.commands[1].intent_at_ms = Some(at(9));
    s
}

#[test]
fn autonomy_reliability_tokens_and_command_attribution_matrix() {
    let mut h = build_autonomy_reliability_story().history();
    h.queue_posts(&[
        json!({"kind": "owner_decision", "at_ms": at(10), "line": "OWNER"}),
        json!({"kind": "steering", "at_ms": at(11), "line": "STEER"}),
        json!({"kind": "command", "at_ms": at(12), "line": "ignored"}),
    ]);
    let fl = counts(&h, Scope::Fleet, win(0, 24));
    let au = dim(&fl, None, "autonomy");
    assert_eq!(
        (
            &au["interventions"],
            &au["retries"],
            &au["by_kind"]["owner_decision"]
        ),
        (&json!(7), &json!(1), &json!(1))
    );
    let m1 = counts(&h, Scope::Mission(1), win(0, 24));
    assert_eq!(
        dim(&m1, None, "autonomy")["by_kind"]["owner_decision"],
        json!(0)
    );
    assert_eq!(
        dim(&m1, None, "reliability")["by_kind"],
        json!({"failed_command": 4, "spent_delivery": 1, "stall": 2, "gate_infrastructure": 0})
    );
    assert_eq!(
        dim(
            &counts(&h, Scope::Mission(1), win(24, 48)),
            None,
            "reliability"
        )["by_kind"]["failed_command"],
        json!(1)
    );
    assert_eq!(dim(&fl, None, "cost")["tokens"], json!(6601));
    assert_eq!(
        dim(&counts(&h, Scope::Mission(2), win(0, 24)), None, "cost")["tokens"],
        json!(6500)
    );
}

#[test]
fn gate_time_and_report_to_live_matrix() {
    let mut s = Story::default();
    s.mission(1, true).mission(2, true);
    for (task, m) in [(1, 1), (2, 1), (3, 1), (4, 1), (5, 2)] {
        s.assign(mins(0), task, m, None, "spawn-integrate");
    }
    // T1 lands before deploy record begins (120m): excluded from report_to_live.
    s.task(1, "task.reported", mins(60))
        .task(1, "task.landed", mins(100))
        .rec(
            mins(120),
            json!({"type": "deploy.finished", "ok": false, "head": "h"}),
        )
        .gated(mins(130), 2, "accepted", Some(600_000))
        .task(2, "task.reported", mins(130))
        .task(2, "task.landed", mins(140))
        .gated(mins(150), 3, "aborted", Some(1_200_000))
        .task(3, "task.reported", mins(200))
        .task(3, "task.landed", mins(210))
        .rec(
            mins(220),
            json!({"type": "task.gated", "id": 4, "verdict": "stale", "found": "accepted",
                   "main_now": "m", "revision": 0, "gate_ms": 420_000}),
        )
        .task(5, "task.reported", mins(230))
        .task(5, "task.landed", mins(235))
        .rec(
            mins(300),
            json!({"type": "deploy.finished", "ok": true, "head": "h"}),
        )
        .task(4, "task.reported", mins(320))
        .task(4, "task.landed", mins(330));

    let h = s.history();
    let fl = counts(&h, Scope::Fleet, win(0, 24));
    let gt = dim(&fl, None, "gate_time");
    assert_eq!(
        (
            &gt["runs"],
            &gt["total_ms"],
            &gt["undecided_ms"],
            &gt["undecided_runs"]
        ),
        (&json!(3), &json!(2_220_000), &json!(1_620_000), &json!(2))
    );
    let rtl = dim(&fl, None, "report_to_live");
    assert_eq!(
        (
            &rtl["n"],
            &rtl["not_live"],
            &rtl["covered"],
            &rtl["measured_from_ms"]
        ),
        (&json!(3), &json!(1), &json!(false), &json!(mins(120)))
    );

    // Undeployed mission 2 is live at landing (5m instead of waiting until deploy at 300m).
    let hu = s.history_with(None, Some(&[2]));
    let rtl_u = dim(
        &counts(&hu, Scope::Fleet, win(0, 24)),
        None,
        "report_to_live",
    );
    assert_eq!(rtl_u["live_at_landing"], json!(1));
    let m2 = hu.landings.iter().find(|l| l.task == 5).expect("task 5");
    assert_eq!(
        (m2.report_to_live_ms, m2.live_when_landed),
        (Some(5 * 60_000), true)
    );

    // live_from_ms override covers T1 too.
    let h_early = s.history_with(Some(mins(-60)), None);
    let rtl_e = dim(
        &counts(&h_early, Scope::Fleet, win(0, 24)),
        None,
        "report_to_live",
    );
    assert_eq!((&rtl_e["n"], &rtl_e["covered"]), (&json!(4), &json!(true)));
}

#[test]
fn accepted_events_fold_ab_benchmarks_into_chained_amdahl_and_eta() {
    use spawn_core::stage_progress::{amdahl_e2e_speedup, summarize_ab_gains};

    let amdahl_a = amdahl_e2e_speedup(0.5, 2.0).expect("a amdahl");
    let amdahl_b = amdahl_e2e_speedup(0.5, 2.0).expect("b amdahl");
    let benchmarks = json!([
        {
            "stage_id": "code_health_ab",
            "base_median_ms": 200.0,
            "cand_median_ms": 100.0,
            "speedup": 2.0,
            "e2e_weight": 0.5,
            "amdahl_e2e_speedup": amdahl_a,
            "verdict": {"verdict": "improved", "speedup_bps": 20000},
            "anchor_ref": "c521df74"
        },
        {
            "stage_id": "feature_coverage",
            "base_median_ms": 100.0,
            "cand_median_ms": 50.0,
            "speedup": 2.0,
            "e2e_weight": 0.5,
            "amdahl_e2e_speedup": amdahl_b,
            "verdict": {"verdict": "improved", "speedup_bps": 20000},
            "anchor_ref": "c521df74"
        }
    ]);

    let mut story = Story::default();
    story.mission(1, true);
    story.assign(at(1), 10, 1, None, "spawn-integrate");
    story.rec(
        at(2),
        json!({
            "type": "task.gated",
            "id": 10,
            "verdict": "accepted",
            "ab_benchmarks": benchmarks,
        }),
    );
    // A rejected event must not fold gains.
    story.rec(
        at(3),
        json!({
            "type": "task.gated",
            "id": 10,
            "verdict": "rejected",
            "ab_benchmarks": [{"stage_id": "ghost"}],
        }),
    );

    let history = story.history();
    assert_eq!(history.ab_gains.len(), 2);
    assert_eq!(history.ab_gains[0].0, at(2));
    assert_eq!(history.ab_gains[0].1, Some(1));

    let fleet_counts = counts(&history, Scope::Fleet, win(0, 24));
    assert_eq!(fleet_counts.ab_gains.len(), 2);
    let summary = summarize_ab_gains(&fleet_counts.ab_gains);
    assert_eq!(summary.samples, 2);
    assert_eq!(summary.improved, 2);
    assert_eq!(summary.neutral_plateau, 0);
    assert_eq!(summary.regressed, 0);
    // Two independent 0.5-weight 2x stages chain to (4/3)^2 = 16/9 -> 1.7778.
    assert_eq!(summary.chained_amdahl_e2e_speedup, Some(1.7778));
    assert_eq!(summary.latest_anchor_e2e_speedup, Some(1.3333));
    // Latest anchor eta = measured 2.0 / Amdahl 4/3 = 1.5.
    assert_eq!(summary.eta_conversion, Some(1.5));

    let card = card(&history, win(0, 24), None).expect("card");
    let fleet = &card["scopes"][0]["ab_gains"];
    assert_eq!(fleet["samples"], json!(2));
    assert_eq!(fleet["improved"], json!(2));
    assert_eq!(fleet["chained_amdahl_e2e_speedup"], json!(1.7778));
    assert_eq!(fleet["latest_anchor_e2e_speedup"], json!(1.3333));
    assert_eq!(fleet["eta_conversion"], json!(1.5));

    // Mission scope filters by the tuple's mission id; an unknown mission is empty.
    let mission_counts = counts(&history, Scope::Mission(1), win(0, 24));
    assert_eq!(mission_counts.ab_gains.len(), 2);
    let other_counts = counts(&history, Scope::Mission(99), win(0, 24));
    assert!(other_counts.ab_gains.is_empty());
    // Window exclusion drops the gains.
    let early = counts(&history, Scope::Fleet, win(-10, 0));
    assert!(early.ab_gains.is_empty());
}

#[test]
fn pg_accepted_event_ab_benchmarks_project_through_facts_and_fold() {
    let schema = spawn_postgres::testing::TestSchema::new("ab_gains_pg");
    let store = schema.store();
    let mut client = spawn_postgres::testing::common::admin(&schema);
    let src = "/srv/ab-cutover-src.git";
    let two = json!([
        {
            "stage_id": "code_health_ab", "base_median_ms": 200.0, "cand_median_ms": 100.0,
            "speedup": 2.0, "e2e_weight": 0.5, "amdahl_e2e_speedup": 1.333_333_333_333_333_3,
            "verdict": {"verdict": "improved", "speedup_bps": 20000}, "anchor_ref": "c521df74"
        },
        {
            "stage_id": "feature_coverage", "base_median_ms": 100.0, "cand_median_ms": 50.0,
            "speedup": 2.0, "e2e_weight": 0.5, "amdahl_e2e_speedup": 1.333_333_333_333_333_3,
            "verdict": {"verdict": "improved", "speedup_bps": 20000}, "anchor_ref": "c521df74"
        }
    ]);
    pg_rec(
        &mut client,
        "spawn_control_record",
        &json!({"type": "mission.added", "id": 1, "text": "m", "origin": "human", "sources": [src]}),
    );
    pg_rec(
        &mut client,
        "spawn_control_record",
        &json!({"type": "mission.configured", "id": 1, "accept": "gate", "gate": "/g"}),
    );
    pg_rec(
        &mut client,
        "spawn_control_record",
        &json!({"type": "task.assigned", "id": 7, "mission_id": 1, "objective": 7, "kind": "ephemeral",
                "created_by": "spawn-integrate", "agent_id": "a7", "session_id": "s7", "brief": "perf(coverage): cut scan latency"}),
    );
    pg_rec(
        &mut client,
        "spawn_control_record",
        &json!({"type": "task.contracted", "id": 7, "revision": 1, "mission": 1, "source": src,
                "digest": format!("sha256:{}", "a".repeat(64)),
                "contract": {"mission": 1, "source": src, "leases": [],
                             "goal": "Deliver verified feature `cap-pa-harness-core`: Memory store"}}),
    );
    pg_rec(
        &mut client,
        "spawn_control_record",
        &json!({"type": "task.gated", "id": 7, "verdict": "accepted", "candidate": "deadbeef12345678", "ab_benchmarks": two}),
    );
    pg_rec(
        &mut client,
        "spawn_control_record",
        &json!({"type": "task.gated", "id": 7, "verdict": "rejected", "candidate": "badc0ffee999",
        "ab_benchmarks": [{
            "stage_id": "policy_routing_ab", "base_median_ms": 100.0, "cand_median_ms": 120.0,
            "speedup": 0.8333, "e2e_weight": 0.5, "amdahl_e2e_speedup": 0.9091,
            "verdict": {"verdict": "regressed", "speedup_bps": 8333}, "anchor_ref": null
        }]}),
    );
    let now = store.database_now_ms().expect("now");
    let q = super::Query {
        mission: None,
        since: Some(format_rfc3339(now - HOUR_MS)),
        until: Some(format_rfc3339(now + HOUR_MS)),
    };
    let card = super::measure_api(&store, None, &q).expect("pg card");
    let fleet = &card["scopes"][0]["ab_gains"];
    assert_eq!(fleet["samples"], json!(2));
    assert_eq!(fleet["improved"], json!(2));
    assert_eq!(fleet["chained_amdahl_e2e_speedup"], json!(1.7778));
    assert_eq!(fleet["latest_anchor_e2e_speedup"], json!(1.3333));
    assert_eq!(fleet["eta_conversion"], json!(1.5));
    let exps = card["scopes"][0]["ab_experiments"]
        .as_array()
        .expect("ab_experiments");
    assert_eq!(exps.len(), 3);
    assert_eq!(exps[0]["feature_id"], json!("cap-pa-harness-core"));
    assert_eq!(exps[0]["category"], json!("performance"));
    assert_eq!(exps[0]["source_kind"], json!("paired_ab"));
    assert_eq!(exps[0]["candidate"], json!("deadbeef1234"));
    assert_eq!(exps[1]["chained_e2e_speedup"], json!(1.7778));
    assert_eq!(exps[2]["gate_verdict"], json!("rejected"));
    assert_eq!(exps[2]["category"], json!("policy"));
    assert_eq!(exps[2]["chained_e2e_speedup"], json!(1.7778));
}

#[test]
fn card_text_clip_settling_and_sibling_progress_matrix() {
    use spawn_core::id::{AgentId, ExecutionId, SessionId, WorkspaceId};
    use spawn_core::port::TranscriptArchive as _;
    use spawn_core::transcripts::{ArchiveProgress, settling};

    let mut story = small_card_story();
    story
        .assign(at(-6), 52, 1, None, "spawn-integrate")
        .task(52, "task.landed", at(-5));
    let whole = story.history();
    let mut clipped = story.history();
    clipped.clip(at(-48), at(48));
    let c = card(&whole, win(0, 48), None).expect("card");
    assert_eq!(c, card(&clipped, win(0, 48), None).expect("clipped card"));
    assert!(matches!(
        card(&whole, win(0, 48), Some(7)),
        Err(Failure::Request(_))
    ));
    let m1 = card(&whole, win(0, 48), Some(1)).expect("mission 1");
    assert_eq!(
        m1["scopes"][0]["dimensions"]["throughput"]["trend"],
        json!("better")
    );

    // Text rendering + settling + tokens_short + zero-tokens-per-landing contract (#457).
    let mut c_short = c.clone();
    reach_tokens(&mut c_short, Reach::From(None), at(0), at(-48));
    assert_eq!(c_short["tokens_short"], json!("window"));
    assert_eq!(
        c_short["scopes"][0]["dimensions"]["cost"]["value"],
        json!(0.0)
    );
    super::settle(&mut c_short, true);
    let rendered = text(&c_short);
    assert!(rendered.lines().next().unwrap_or("").contains("settling"));
    assert!(rendered.contains("not enough data (n 0, minimum 3)"));

    // Sibling `.transcripts-progress` drives `settling` even when `.transcripts` is absent.
    let root = temp_archive("progress");
    let archive_dir = root.join(spawn_host::TRANSCRIPT_DIRECTORY);
    let archive = spawn_host::LocalTranscriptArchive::new(archive_dir.clone());
    let rec = ArchiveProgress {
        agent: AgentId::new("agent_local").expect("agent"),
        native: "0b7c1d2e-0000-4000-8000-000000000001".into(),
        session: SessionId::new("session_local").expect("session"),
        execution: ExecutionId::new("exec_1").expect("exec"),
        workspace: WorkspaceId::new("w:/w").expect("ws"),
        live: false,
        known_ms: 0,
        archived: None,
        behind_ms: Some(at(30)),
    };
    archive.put_progress(&rec, false).expect("put progress");
    let (msgs, reach) = read_archive(&archive_dir, t0()).expect("absent archive");
    assert!(msgs.is_empty() && reach == Reach::From(None));
    let recs = archive.progress().expect("read progress");
    assert!(settling(&recs, at(48)) && !settling(&recs, at(20)));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn transcript_archive_dedup_reach_and_incremental_parse_matrix() {
    use std::io::Write;
    let root = temp_archive("incr");
    let a1 = root.join("agent_w1");
    let a2 = root.join("agent_sup");
    std::fs::create_dir_all(&a1).expect("a1");
    std::fs::create_dir_all(&a2).expect("a2");
    let f1 = a1.join("0a0a0a0a-0000-4000-8000-000000000001.jsonl");
    let f2 = a1.join("0a0a0a0a-0000-4000-8000-000000000001.1.jsonl");
    let f_sup = a2.join("0a0a0a0a-0000-4000-8000-000000000002.jsonl");
    std::fs::write(
        &f1,
        [
            transcript_line(
                "2026-10-02T02:00:01.000Z",
                "msg_a",
                "opus",
                [100, 1000, 5000, 400],
            ),
            transcript_line(
                "2026-10-02T02:00:00.000Z",
                "msg_a",
                "opus",
                [100, 1000, 5000, 400],
            ),
            "not json\n".to_string(),
        ]
        .concat(),
    )
    .expect("f1");
    std::fs::write(
        &f2,
        transcript_line(
            "2026-10-03T07:00:00.000Z",
            "msg_e",
            "sonnet",
            [10, 0, 2000, 90],
        ),
    )
    .expect("f2");
    std::fs::write(
        &f_sup,
        transcript_line("2026-10-02T22:00:00.000Z", "msg_a", "opus", [10, 0, 0, 90]),
    )
    .expect("f_sup");

    let (msgs, reach, parsed) = read_archive_parsed(&root, t0()).expect("first read");
    assert_eq!(msgs.len(), 3);
    assert_eq!(reach, Reach::From(Some(at(2))));
    assert_eq!(parsed.whole_files, 3);
    // Unchanged re-read parses 0 bytes.
    let (_, _, p2) = read_archive_parsed(&root, t0()).expect("second read");
    assert_eq!(p2, Parsed::default());
    // Append parses only added bytes.
    let add = transcript_line("2026-10-02T05:00:00.000Z", "msg_c", "opus", [50, 0, 0, 50]);
    std::fs::File::options()
        .append(true)
        .open(&f1)
        .and_then(|mut h| h.write_all(add.as_bytes()))
        .expect("append");
    let (grown, _, p3) = read_archive_parsed(&root, t0()).expect("grown");
    assert_eq!(
        (grown.len(), p3.whole_files, p3.bytes),
        (4, 0, add.len() as u64)
    );
    // Truncation re-parses whole file; aged file triggers Reach::Before.
    std::fs::write(
        &f1,
        transcript_line("2026-09-29T00:00:00.000Z", "msg_old", "opus", [1, 0, 0, 1]),
    )
    .expect("truncate");
    let old_time = std::time::UNIX_EPOCH
        + std::time::Duration::from_millis(u64::try_from(t0() - 2 * DAY_MS).expect("ms"));
    std::fs::File::options()
        .write(true)
        .open(&f1)
        .and_then(|h| h.set_modified(old_time))
        .expect("age");
    let (_, reach_old, _) = read_archive_parsed(&root, t0()).expect("aged");
    assert_eq!(reach_old, Reach::Before);
    let _ = std::fs::remove_dir_all(&root);
}

fn pg_rec(c: &mut postgres::Client, f: &str, v: &Value) -> i64 {
    c.query_one(&format!("select {f}($1)"), &[v])
        .expect("rec")
        .get(0)
}

fn seed_owner_judgings_missions(client: &mut postgres::Client, src: &str) {
    for (m, t, ms) in [(1, 1, 600_000), (2, 2, 400_000)] {
        for v in [
            json!({"type": "mission.added", "id": m, "text": "m", "origin": "human", "sources": [src]}),
            json!({"type": "mission.configured", "id": m, "accept": "gate", "gate": "/g"}),
            json!({"type": "task.assigned", "id": t, "mission_id": m, "objective": t,
                   "kind": "ephemeral", "created_by": "spawn-integrate",
                   "agent_id": format!("agent_w_{t}"), "session_id": format!("session_w_{t}"), "brief": "b"}),
            json!({"type": "task.reported", "id": t, "commit": "c"}),
            json!({"type": "task.gated", "id": t, "verdict": "rejected", "revision": 0, "base": "b", "gate_ms": ms}),
        ] {
            pg_rec(client, "spawn_control_record", &v);
        }
    }
}

#[test]
fn owner_judgings_and_from_ms_through_postgres_store() {
    let schema = spawn_postgres::testing::TestSchema::new("gate_owner");
    let store = schema.store();
    let root = temp_archive("pg-owner");
    let mut client = spawn_postgres::testing::common::admin(&schema);
    let src = "/srv/source.git";
    seed_owner_judgings_missions(&mut client, src);

    let (base, cand) = ("a".repeat(40), "b".repeat(40));
    let req = |c: &mut postgres::Client, commit: &str| {
        pg_rec(
            c,
            "spawn_control_record",
            &json!({"type": "source.push_requested", "source": src, "commit": commit,
                    "ref": format!("refs/spawn-owner/{commit}"), "by": "human", "gated": true}),
        )
    };
    let before = req(&mut client, &cand);
    pg_rec(
        &mut client,
        "spawn_integrator_record",
        &json!({"type": "source.moved", "source": src, "from": base, "to": cand,
                "request": before, "by": "human", "verdict": "accepted"}),
    );
    let now = store.database_now_ms().expect("now");
    let q_now = super::Query {
        mission: None,
        since: Some(format_rfc3339(now - HOUR_MS)),
        until: Some(format_rfc3339(now + 60_000)),
    };
    assert_eq!(
        super::measure(&store, Some(&root), &q_now).expect("c0")["owner_runs_from_ms"],
        Value::Null
    );
    let refused = req(&mut client, &"c".repeat(40));
    pg_rec(
        &mut client,
        "spawn_integrator_record",
        &json!({"type": "source.push_refused", "request": refused, "reason": "rejected",
                "verdict": "rejected", "mission": 1, "gate_ms": 500_000}),
    );
    let first_at: i64 = client
        .query_one(
            "select max(recorded_at_ms) from spawn_events where session_id = 'session_control' \
             and kind -> 'detail' -> 'record' ->> 'type' = 'source.push_refused'",
            &[],
        )
        .expect("at")
        .get(0);
    let accepted = req(&mut client, &"d".repeat(40));
    pg_rec(
        &mut client,
        "spawn_integrator_record",
        &json!({"type": "source.moved", "source": src, "from": base, "to": "d".repeat(40),
                "request": accepted, "by": "human", "verdict": "accepted", "mission": 1, "gate_ms": 300_000}),
    );
    let measured = super::measure(&store, Some(&root), &q_now).expect("c1");
    assert_eq!(measured["owner_runs_from_ms"], json!(first_at));
    let gate = |scope: &str, m: Value| {
        let d = &measured["scopes"]
            .as_array()
            .expect("scopes")
            .iter()
            .find(|e| e["scope"] == scope && e["mission"] == m)
            .expect("scope")["dimensions"]["gate_time"];
        json!({"value": d["value"], "runs": d["runs"], "task_runs": d["task_runs"], "owner_runs": d["owner_runs"]})
    };
    assert_eq!(
        gate("fleet", Value::Null),
        json!({"value": 400_000, "runs": 4, "task_runs": 2, "owner_runs": 2})
    );
    assert_eq!(
        gate("mission", json!(1)),
        json!({"value": 500_000, "runs": 3, "task_runs": 1, "owner_runs": 2})
    );
    assert_eq!(
        gate("mission", json!(2)),
        json!({"value": null, "runs": 1, "task_runs": 1, "owner_runs": 0})
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn query_and_command_flag_validation_precedence() {
    assert!(
        super::validate_query(&super::Query {
            mission: Some("4".into()),
            since: Some("7d".into()),
            until: Some("2026-10-02T00:00:00Z".into()),
        })
        .is_ok()
    );
    for (argv, needle) in [
        (
            &["--mission", "abc", "--json"][..],
            "--mission abc: not a mission id",
        ),
        (&["--mission", "0"], "--mission 0: not a mission id"),
        (
            &["--since", "yesterday"],
            "--since yesterday: not an RFC 3339",
        ),
        (&["--until", "garbage"], "--until garbage: not an RFC 3339"),
        (&["--bogus"], "unexpected argument --bogus"),
    ] {
        let args: Vec<String> = argv.iter().map(|s| (*s).to_string()).collect();
        let err = super::command(&args).expect_err("malformed flag fails before root/store");
        assert!(err.contains(needle), "{argv:?}: {err}");
        assert!(!err.contains("SPAWN_WORKSPACE_ROOT is not set"), "{err}");
    }
}

#[test]
fn trustworthiness_four_pillars_cancellation_and_rolling_verification() {
    let mut s = Story::default();
    s.mission(1, true);
    // 2 clean landings, 1 landed with host_fault friction, 1 cancelled (completion = 3/4 = 75%)
    for id in 1..=4 {
        s.assign(at(1), id, 1, None, "auto");
    }
    s.task(1, "task.landed", at(2))
        .task(2, "task.landed", at(3))
        .gated(at(3), 3, "host_fault", Some(10_000))
        .task(3, "task.landed", at(4))
        .cancelled(at(5), 4, Some("human"))
        .cmd("human", "k1", "session_1", at(1) + 1000, (Some(true), None), &[])
        // 4 verifications in prior 6d (rolling 7d fallback for 24h window: 3/4 = 75%)
        .rec(at(-48), json!({"type": "backup.verified", "ok": true}))
        .rec(at(-36), json!({"type": "backup.drilled.missions", "ok": true}))
        .rec(at(-24), json!({"type": "backup.drilled.sync", "ok": false}))
        .rec(at(-12), json!({"type": "backup.drilled.transcripts", "ok": true}));

    let h = History::from_record(
        &Facts {
            control: s.control,
            commands: s.commands,
            ..Facts::default()
        },
        &[],
    );
    let c = counts(&h, Scope::Fleet, win(0, 24));
    let t = super::measure::trust(&c, None);
    assert_eq!(t["enough"], json!(true));
    assert_eq!(t["n"], json!(4));
    assert_eq!(t["pillars"]["completion"]["value"], json!(0.75));
    assert_eq!(t["pillars"]["clean_first_pass"]["value"], json!(0.667));
    assert_eq!(t["pillars"]["hands_off"]["value"], json!(0.75));
    assert_eq!(t["pillars"]["verification"]["value"], json!(0.75));
    assert_eq!(t["pillars"]["verification"]["rolling_7d"], json!(true));
    // 0.75*0.35 + 0.667*0.25 + 0.75*0.20 + 0.75*0.20 = 0.72925 -> 0.729
    assert_eq!(t["value"], json!(0.729));

    // Mission scope omits fleet backup verification and renormalizes weights (35:25:20)
    let cm = counts(&h, Scope::Mission(1), win(0, 24));
    let tm = super::measure::trust(&cm, None);
    assert_eq!(tm["pillars"]["verification"]["total"], json!(0));
    assert_eq!(tm["value"], json!(0.724));

    // All cancelled (0 landed, 3 cancelled) must report 0% trust, never hide as null
    let mut s0 = Story::default();
    s0.mission(2, true);
    for id in 10..=12 {
        s0.assign(at(1), id, 2, None, "auto")
            .cancelled(at(2), id, Some("human"));
    }
    let h0 = History::from_record(
        &Facts {
            control: s0.control,
            ..Facts::default()
        },
        &[],
    );
    let t0 = super::measure::trust(&counts(&h0, Scope::Fleet, win(0, 24)), None);
    assert_eq!(t0["enough"], json!(true));
    assert_eq!(t0["value"], json!(0.0));
}

#[test]
fn usd_cost_trend_reflects_pg_usd_per_landing_direction() {
    assert_eq!(
        super::usd_cost_trend(Some(1.9129), Some(8.9747), true),
        Some("better")
    );
    assert_eq!(
        super::usd_cost_trend(Some(8.9747), Some(1.9129), true),
        Some("worse")
    );
    assert_eq!(
        super::usd_cost_trend(Some(1.9129), Some(1.9129), true),
        Some("same")
    );
    assert_eq!(super::usd_cost_trend(Some(1.9129), None, true), None);
    assert_eq!(
        super::usd_cost_trend(Some(1.9129), Some(8.9747), false),
        None
    );
    assert_eq!(super::usd_cost_trend(Some(f64::NAN), Some(1.0), true), None);
}

#[test]
fn scorecard_clip_retains_rolling_seven_day_verifications_for_previous_and_day_windows() {
    use super::history::Verification;

    let prev = Window {
        since: 8 * DAY_MS,
        until: 9 * DAY_MS,
    };
    let current = Window {
        since: 9 * DAY_MS,
        until: 10 * DAY_MS,
    };
    let mut history = History {
        verifications: vec![
            Verification {
                at: 5 * DAY_MS / 2,
                ok: true,
            },
            Verification {
                at: 26 * DAY_MS / 10,
                ok: true,
            },
            Verification {
                at: 27 * DAY_MS / 10,
                ok: false,
            },
            Verification {
                at: 17 * DAY_MS / 2,
                ok: true,
            },
        ],
        ..History::default()
    };

    history.clip(prev.since, current.until);
    assert_eq!(history.verifications.len(), 4);

    let before = counts(&history, Scope::Fleet, prev);
    assert_eq!(
        (before.verifications.ok, before.verifications.total),
        (3, 4)
    );
    assert!(before.verifications.rolling_7d);

    let now = counts(&history, Scope::Fleet, current);
    assert_eq!((now.verifications.ok, now.verifications.total), (1, 1));
    assert!(now.verifications.rolling_7d);
}

#[test]
fn scorecard_clamps_negative_durations_and_saturates_arithmetic() {
    let mut s = Story::default();
    s.mission(1, false);
    s.assign(at(5), 1, 1, None, "spawn_supervisor");
    s.task(1, "task.landed", at(2));
    s.assign(at(0), 2, 1, None, "spawn_supervisor");
    s.rec(at(10), json!({"type": "task.reported", "id": 2}));
    s.task(2, "task.landed", at(2));
    let history = s.history_with(None, Some(&[1]));
    let lead = history.landings.iter().find(|l| l.task == 1).unwrap();
    assert_eq!(lead.lead_ms, 0);
    let live = history.landings.iter().find(|l| l.task == 2).unwrap();
    assert_eq!(live.report_to_live_ms, Some(0));
    assert_eq!(
        union_ms(
            &[(i64::MIN, Some(i64::MAX))],
            Window {
                since: i64::MIN,
                until: i64::MAX,
            },
        ),
        i64::MAX
    );

    let mut g = Story::default();
    g.mission(1, true);
    g.assign(at(0), 10, 1, None, "spawn_supervisor");
    g.gated(at(1), 10, "rejected", Some(i64::MAX));
    g.gated(at(2), 10, "rejected", Some(i64::MAX));
    let counts = counts(&g.history(), Scope::Fleet, win(0, 24));
    let dims = dimensions(&counts, None);
    assert_eq!(dims["gate_time"]["total_ms"], json!(i64::MAX));

    let fleet = super::fleet::answer(
        &json!({"interventions": {"command": i64::MAX, "resume": i64::MAX}}),
        "24h",
        win(-1, 24),
    );
    assert_eq!(fleet["interventions"]["total"], json!(i64::MAX));
    let iv = super::interventions::answer(
        &json!({"agent_ms": 1, "items": [
            {"kind": "command", "attempts": i64::MAX},
            {"kind": "command", "attempts": i64::MAX}
        ]}),
        "24h",
        win(-1, 24),
    );
    assert_eq!(iv["retries"], json!(i64::MAX));

    let entry = super::ab::AbExperimentEntry {
        gate_verdict: "accepted".into(),
        amdahl_e2e_speedup: Some(1e308),
        ..Default::default()
    };
    let folded = super::ab::fold_ab_trail(&[entry.clone(), entry]);
    assert!(
        folded
            .iter()
            .all(|item| item.chained_e2e_speedup.is_some_and(f64::is_finite))
    );
    assert!(
        folded
            .iter()
            .all(|item| item.amdahl_e2e_speedup.is_some_and(f64::is_finite))
    );
}

#[test]
fn collect_scope_buckets_matches_counts_across_scopes_prev_and_days() {
    let mut s = Story::default();
    s.mission(1, true);
    s.mission(2, false);
    // Previous window (hours -48..0) and current 2-day window (hours 0..48)
    s.assign(at(-20), 1, 1, None, "spawn_supervisor");
    s.task(1, "task.landed", at(-10));
    s.assign(at(2), 2, 1, None, "spawn_supervisor");
    s.gated(at(4), 2, "rejected", Some(12_000));
    s.task(2, "task.landed", at(6));
    s.assign(at(26), 3, 2, None, "spawn_supervisor");
    s.rec(at(28), json!({"type": "task.reported", "id": 3}));
    s.task(3, "task.landed", at(30));
    s.assign(at(32), 4, 2, None, "spawn_supervisor");
    s.task(4, "task.cancelled", at(36));

    let history = s.history_with(Some(at(0)), Some(&[2, 3]));
    let current = win(0, 48);
    let prev = Window {
        since: current.since - (current.until - current.since),
        until: current.since,
    };
    let day_windows = vec![("d0".into(), at(0), at(24)), ("d1".into(), at(24), at(48))];
    let scopes = vec![Scope::Fleet, Scope::Mission(1), Scope::Mission(2)];
    let buckets =
        super::measure::collect_scope_buckets(&history, &scopes, current, prev, &day_windows);
    assert_eq!(buckets.len(), scopes.len());

    for (b, &scope) in buckets.iter().zip(&scopes) {
        assert_eq!(b.scope, scope);
        let ref_now = counts(&history, scope, current);
        let ref_prev = counts(&history, scope, prev);
        assert_eq!(
            dimensions(&b.now, Some(&b.before)),
            dimensions(&ref_now, Some(&ref_prev))
        );
        assert_eq!(b.now.ledger, ref_now.ledger);
        for (dc, &(_, ds, du)) in b.days.iter().zip(&day_windows) {
            let ref_day = counts(
                &history,
                scope,
                Window {
                    since: ds,
                    until: du,
                },
            );
            assert_eq!(dimensions(dc, None), dimensions(&ref_day, None));
        }
    }
}

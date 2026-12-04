//! The feature map's reads that no other page needs: the newest deploy
//! records (what has actually been shipped, and when), the newest successful
//! deploy over the whole log (the live anchor), and every open mission's
//! current blocker (a halt, the owner's pause, a red main).
//!
//! The map itself is derived in `spawn serve` from reads that already
//! exist: an objective mission's backlog and tasks (`objective_missions`),
//! the landings and verifications (`verification_facts`), these deploys and
//! these blockers. Nothing here stores a capability's status: the four
//! states are computed from the records every time the page reads, so the
//! log stays the only truth.

use serde_json::Value;
use spawn_core::port::StoreError;

use crate::PostgresStore;

/// The newest `deploy.finished` records, newest first: `[{event, at_ms, ok,
/// head, by, reason}]`. `$1` is the limit. A deploy is how a change reached
/// the running controller (`deploy/deploy.sh`), so it is the only evidence a
/// feature map may call live.
pub(crate) const DEPLOY_RECORDS: &str = r"
select coalesce(jsonb_agg(jsonb_build_object(
         'event', e.id, 'at_ms', e.recorded_at_ms,
         'ok', e.kind -> 'detail' -> 'record' -> 'ok',
         'head', e.kind -> 'detail' -> 'record' ->> 'head',
         'by', e.kind -> 'detail' -> 'record' ->> 'by',
         'reason', e.kind -> 'detail' -> 'record' ->> 'reason')
         order by e.session_seq desc), '[]'::jsonb)
  from (select e.id, e.session_seq, e.recorded_at_ms, e.kind
          from spawn_events e
         where e.session_id = 'session_control' and e.event_name = 'control.recorded'
           and e.kind -> 'detail' -> 'record' ->> 'type' = 'deploy.finished'
         order by e.session_seq desc limit $1) e";

/// The newest successful `deploy.finished` over the whole log, or `null`:
/// `{event, at_ms, ok, head, by, reason}`. The live anchor is not bounded by
/// the display window [`DEPLOY_RECORDS`] reads: a run of failed deploys must
/// not hide the success that shipped the source.
pub(crate) const LIVE_DEPLOY: &str = r"
select coalesce((select jsonb_build_object(
         'event', e.id, 'at_ms', e.recorded_at_ms,
         'ok', e.kind -> 'detail' -> 'record' -> 'ok',
         'head', e.kind -> 'detail' -> 'record' ->> 'head',
         'by', e.kind -> 'detail' -> 'record' ->> 'by',
         'reason', e.kind -> 'detail' -> 'record' ->> 'reason')
          from spawn_events e
         where e.session_id = 'session_control' and e.event_name = 'control.recorded'
           and e.kind -> 'detail' -> 'record' ->> 'type' = 'deploy.finished'
           and e.kind -> 'detail' -> 'record' -> 'ok' = 'true'::jsonb
         order by e.session_seq desc limit 1), 'null'::jsonb)";

/// Every open or active mission's current blocker, by mission:
/// `[{id, halt, paused, main_red}]`, each of the three null when absent.
/// `halt` is the `mission.halted` record the fold keeps (`{reason, event,
/// at_ms}`), `paused` the owner's `mission.paused` (`{reason, event,
/// at_ms}`), and `main_red` the mission-baseline-matched NEWEST red episode
/// (`{scenario, main, since_ms, red_ms, probed_ms, failures}` — the same
/// pick rule as GATED's `red`, so the feature map and the integrator name
/// the same scenario), which stops the integrator starting a gate. A stale
/// episode on an older main is filtered out by the commit-mapped baseline
/// match. A blocker names a fact, not a judgement: the feature
/// map decides which capabilities it holds back.
pub(crate) const MISSION_BLOCKERS: &str = r"
select coalesce(jsonb_agg(jsonb_build_object(
         'id', m.id,
         'halt', case when m.halted is not null then jsonb_build_object(
                     'reason', m.halted, 'event', m.halt_event, 'at_ms', m.halt_at_ms) end,
         'paused', case when m.pause_event is not null then jsonb_build_object(
                     'reason', m.pause_reason, 'event', m.pause_event,
                     'at_ms', m.pause_at_ms) end,
         'main_red', (select jsonb_build_object(
                             'scenario', pick.scenario,
                             'main', coalesce(rm.now, pick.main),
                             'since_ms', pick.since_ms,
                             'red_ms', pick.red_ms,
                             'probed_ms', p.probed_ms,
                             'failures', pick.failures)
                        from lateral (
                          select r.*,
                                 row_number() over (order by r.red_ms desc,
                                                           r.since_ms desc,
                                                           r.scenario asc) as pick_rn
                            from mission_source_reds r
                            cross join lateral spawn_commit_now_rows(r.main) rmap
                           where r.source = m.sources ->> 0
                             and (m.baseline is null
                                  or coalesce(rmap.now, r.main)
                                     = coalesce(mb.now, m.baseline))
                        ) pick
                        cross join lateral spawn_commit_now_rows(pick.main) rm
                        left join mission_source_red_probes p on p.source = pick.source
                       where pick.pick_rn = 1))
         order by m.id), '[]'::jsonb)
  from mission_missions m
  cross join lateral spawn_commit_now_rows(m.baseline) mb
 where m.state in ('open', 'active')";

impl PostgresStore {
    /// The newest `deploy.finished` records, newest first, at most `limit`
    /// (clamped to 1..=100), each `{event, at_ms, ok, head, by, reason}`
    /// (`DEPLOY_RECORDS`).
    pub fn deploy_facts(&self, limit: i64) -> Result<Value, StoreError> {
        self.query_json(DEPLOY_RECORDS, &[&limit.clamp(1, 100)])
    }

    /// The newest successful `deploy.finished` over the whole log, or
    /// `null` (`LIVE_DEPLOY`): `{event, at_ms, ok, head, by, reason}`.
    pub fn live_deploy_fact(&self) -> Result<Value, StoreError> {
        self.query_json(LIVE_DEPLOY, &[])
    }

    /// Every open or active mission's blocker, by mission
    /// (`MISSION_BLOCKERS`): `[{id, halt, paused, main_red}]`.
    pub fn mission_blockers(&self) -> Result<Value, StoreError> {
        self.query_json(MISSION_BLOCKERS, &[])
    }
}

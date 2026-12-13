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

use std::collections::BTreeSet;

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

/// Every mission's live feature-map snapshot (`mission_feature_maps`) by id.
pub(crate) const FEATURE_MAP_ROWS: &str = r"
select coalesce(jsonb_object_agg(f.mission_id::text, to_jsonb(f) - 'mission_id'), '{}'::jsonb)
  from mission_feature_maps f";

/// One mission's snapshot (`$1`..`$5`, `$7` its relative backlog's files);
/// `$6`, clean, resets its sync attempts.
pub(crate) const FEATURE_MAP_UPSERT: &str = r"
insert into mission_feature_maps
       (mission_id, head_commit, registry_path, registry, counts, updated_at_ms, backlog)
values ($1, $2, $3, $4, $5, spawn_now_ms(), $7)
on conflict (mission_id) do update
   set (head_commit, registry_path, registry, counts, updated_at_ms, sync_attempts, backlog) =
       (excluded.head_commit, excluded.registry_path, excluded.registry, excluded.counts,
        excluded.updated_at_ms, case when $6 then 0 else mission_feature_maps.sync_attempts end,
        excluded.backlog)";

/// One online runtime probe observation stored in `mission_feature_runtime_probes`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeatureRuntimeProbe<'a> {
    /// Mission owning the probed capability.
    pub mission_id: i64,
    /// Closed attribution kind: `"scenario"`, `"file"`, or `"route"`.
    pub target_kind: &'a str,
    /// Normalized target identifier for `target_kind`.
    pub target: &'a str,
    /// 40-char lowercase hex commit observed running.
    pub commit: &'a str,
    /// Closed runtime probe status: `"healthy"` or `"red"`.
    pub status: &'a str,
    /// Observer identity (e.g. `"http_probe"`, `"canary"`).
    pub source: &'a str,
    /// Optional concise observation detail or failure summary.
    pub detail: Option<&'a str>,
    /// UTC epoch milliseconds when the probe ran.
    pub observed_at_ms: i64,
    /// UTC epoch milliseconds when the observation expires.
    pub expires_at_ms: i64,
}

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

    /// Every mission's live feature-map snapshot (`FEATURE_MAP_ROWS`).
    pub fn feature_map_rows(&self) -> Result<Value, StoreError> {
        self.query_json(FEATURE_MAP_ROWS, &[])
    }

    /// Only the fields needed to decide whether a sync is due. Registry
    /// and backlog contents stay in PostgreSQL even on an active pass.
    pub fn feature_sync_rows(&self) -> Result<Value, StoreError> {
        self.query_json(
            "select coalesce(jsonb_object_agg(mission_id::text, jsonb_build_object(
                'head_commit', head_commit, 'sync_commit', sync_commit, 'sync_task', sync_task,
                'sync_attempts', sync_attempts, 'has_backlog', backlog is not null)), '{}'::jsonb)
               from mission_feature_maps",
            &[],
        )
    }

    /// Store `mission`'s snapshot at `head` (`FEATURE_MAP_UPSERT`): its
    /// registry, coverage and, for a relative backlog, `backlog`
    /// (`{path, files: [{path, text}]}`) as main holds it.
    #[allow(clippy::too_many_arguments)]
    pub fn feature_map_upsert(
        &self,
        mission: i64,
        head: &str,
        path: &str,
        registry: Option<&str>,
        counts: &Value,
        clean: bool,
        backlog: Option<&Value>,
    ) -> Result<u64, StoreError> {
        let params: [&(dyn postgres::types::ToSql + Sync); 7] =
            [&mission, &head, &path, &registry, counts, &clean, &backlog];
        self.execute(FEATURE_MAP_UPSERT, &params)
    }

    /// Store `mission`'s signed baseline `statement` at `commit`, replacing it.
    pub fn feature_attestation_upsert(
        &self,
        mission: i64,
        commit: &str,
        statement: &str,
        signature: &str,
    ) -> Result<u64, StoreError> {
        let sql = "insert into mission_feature_attestations values ($1, $2, $3, $4, spawn_now_ms()) \
                   on conflict (mission_id, commit) do update set (statement, signature, at_ms) \
                   = (excluded.statement, excluded.signature, excluded.at_ms)";
        self.execute(sql, &[&mission, &commit, &statement, &signature])
    }

    /// `mission`'s signed baseline at `commit`: `{statement, signature, at_ms}`.
    pub fn feature_attestation_get(
        &self,
        mission: i64,
        commit: &str,
    ) -> Result<Option<Value>, StoreError> {
        let sql = "select jsonb_build_object('statement', statement, 'signature', signature, \
                   'at_ms', at_ms) from mission_feature_attestations where mission_id = $1 and commit = $2";
        self.query_opt_json(sql, &[&mission, &commit])
    }

    /// The commits any of `missions` holds a baseline attestation at.
    pub fn feature_attestation_commits(
        &self,
        missions: &[i64],
    ) -> Result<BTreeSet<String>, StoreError> {
        let sql = "select coalesce(jsonb_agg(distinct commit), '[]') \
                   from mission_feature_attestations where mission_id = any($1)";
        let commits = self.query_json(sql, &[&missions])?;
        serde_json::from_value(commits).map_err(|error| StoreError::Corrupt(error.to_string()))
    }

    /// Upsert one attributable online runtime probe observation keyed by
    /// `(mission_id, target_kind, target)`.
    pub fn feature_runtime_probe_upsert(
        &self,
        probe: &FeatureRuntimeProbe<'_>,
    ) -> Result<u64, StoreError> {
        let sql = "insert into mission_feature_runtime_probes \
                   (mission_id, target_kind, target, commit, status, source, detail, \
                    observed_at_ms, expires_at_ms) \
                   values ($1, $2, $3, $4, $5, $6, $7, $8, $9) \
                   on conflict (mission_id, target_kind, target) do update set \
                   (commit, status, source, detail, observed_at_ms, expires_at_ms) = \
                   (excluded.commit, excluded.status, excluded.source, excluded.detail, \
                    excluded.observed_at_ms, excluded.expires_at_ms)";
        self.execute(
            sql,
            &[
                &probe.mission_id,
                &probe.target_kind,
                &probe.target,
                &probe.commit,
                &probe.status,
                &probe.source,
                &probe.detail,
                &probe.observed_at_ms,
                &probe.expires_at_ms,
            ],
        )
    }

    /// All recorded online runtime probe observations for `missions`, newest first.
    pub fn feature_runtime_probes_get(&self, missions: &[i64]) -> Result<Value, StoreError> {
        let sql = "select coalesce(jsonb_agg(jsonb_build_object(\
                   'mission_id', mission_id, \
                   'target_kind', target_kind, \
                   'target', target, \
                   'commit', commit, \
                   'status', status, \
                   'source', source, \
                   'detail', detail, \
                   'observed_at_ms', observed_at_ms, \
                   'expires_at_ms', expires_at_ms) \
                   order by observed_at_ms desc, target_kind asc, target asc), '[]'::jsonb) \
                   from mission_feature_runtime_probes where mission_id = any($1)";
        self.query_json(sql, &[&missions])
    }

    /// Every open `mission_source_reds` episode across `sources`, commit-mapped
    /// to current `main`, so per-feature runtime attribution sees every active
    /// red scenario rather than only the single mission-header pick.
    pub fn feature_source_reds(&self, sources: &[&str]) -> Result<Value, StoreError> {
        let sql = "select coalesce(jsonb_agg(jsonb_build_object(\
                   'source', r.source, \
                   'scenario', r.scenario, \
                   'main', coalesce(rm.now, r.main), \
                   'since_ms', r.since_ms, \
                   'red_ms', r.red_ms, \
                   'probed_ms', p.probed_ms, \
                   'failures', r.failures) \
                   order by r.red_ms desc, r.since_ms desc, r.scenario asc), '[]'::jsonb) \
                   from mission_source_reds r \
                   cross join lateral spawn_commit_now_rows(r.main) rm \
                   left join mission_source_red_probes p on p.source = r.source \
                   where r.source = any($1)";
        self.query_json(sql, &[&sources])
    }

    /// Set `mission`'s sync head, pending task and attempts.
    pub fn feature_map_sync_mark(
        &self,
        mission: i64,
        commit: Option<&str>,
        task: Option<i64>,
        attempts: i32,
    ) -> Result<u64, StoreError> {
        let sql = "update mission_feature_maps \
                   set (sync_commit, sync_task, sync_attempts) = ($2, $3, $4) where mission_id = $1";
        self.execute(sql, &[&mission, &commit, &task, &attempts])
    }
}

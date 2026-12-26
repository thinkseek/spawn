//! Feature-map reads and writes: deploys, mission blockers, snapshots, attestations, and runtime probes.

use std::collections::BTreeSet;

use serde_json::Value;
use spawn_core::port::StoreError;

use crate::PostgresStore;

macro_rules! deploy_obj {
    () => {
        "jsonb_build_object('event', e.id, 'at_ms', e.recorded_at_ms, \
         'ok', e.kind -> 'detail' -> 'record' -> 'ok', \
         'head', e.kind -> 'detail' -> 'record' ->> 'head', \
         'by', e.kind -> 'detail' -> 'record' ->> 'by', \
         'reason', e.kind -> 'detail' -> 'record' ->> 'reason')"
    };
}

pub(crate) const DEPLOY_RECORDS: &str = concat!(
    "select coalesce(jsonb_agg(",
    deploy_obj!(),
    " order by e.session_seq desc), '[]'::jsonb) \
       from (select e.id, e.session_seq, e.recorded_at_ms, e.kind from spawn_events e \
              where e.session_id = 'session_control' and e.event_name = 'control.recorded' \
                and e.kind -> 'detail' -> 'record' ->> 'type' = 'deploy.finished' \
              order by e.session_seq desc limit $1) e"
);

pub(crate) const LIVE_DEPLOY: &str = concat!(
    "select coalesce((select ",
    deploy_obj!(),
    " from spawn_events e \
       where e.session_id = 'session_control' and e.event_name = 'control.recorded' \
         and e.kind -> 'detail' -> 'record' ->> 'type' = 'deploy.finished' \
         and e.kind -> 'detail' -> 'record' -> 'ok' = 'true'::jsonb \
       order by e.session_seq desc limit 1), 'null'::jsonb)"
);

pub(crate) const MISSION_BLOCKERS: &str = r"
select coalesce(jsonb_agg(jsonb_build_object(
         'id', m.id,
         'halt', case when m.halted is not null then jsonb_build_object('reason', m.halted, 'event', m.halt_event, 'at_ms', m.halt_at_ms) end,
         'paused', case when m.pause_event is not null then jsonb_build_object('reason', m.pause_reason, 'event', m.pause_event, 'at_ms', m.pause_at_ms) end,
         'main_red', (select jsonb_build_object('scenario', pick.scenario, 'main', coalesce(rm.now, pick.main),
                                                'since_ms', pick.since_ms, 'red_ms', pick.red_ms,
                                                'probed_ms', p.probed_ms, 'failures', pick.failures)
                        from lateral (
                          select r.*, row_number() over (order by r.red_ms desc, r.since_ms desc, r.scenario asc) as pick_rn
                            from mission_source_reds r cross join lateral spawn_commit_now_rows(r.main) rmap
                           where r.source = m.sources ->> 0
                             and (m.baseline is null or coalesce(rmap.now, r.main) = coalesce(mb.now, m.baseline))
                        ) pick
                        cross join lateral spawn_commit_now_rows(pick.main) rm
                        left join mission_source_red_probes p on p.source = pick.source
                       where pick.pick_rn = 1))
         order by m.id), '[]'::jsonb)
  from mission_missions m cross join lateral spawn_commit_now_rows(m.baseline) mb
 where m.state in ('open', 'active')";

pub(crate) const FEATURE_MAP_ROWS: &str = "select coalesce(jsonb_object_agg(f.mission_id::text, to_jsonb(f) - 'mission_id'), '{}'::jsonb) from mission_feature_maps f";
pub(crate) const FEATURE_MAP_ROWS_FOR: &str = "select coalesce(jsonb_object_agg(f.mission_id::text, to_jsonb(f) - 'mission_id'), '{}'::jsonb) from mission_feature_maps f where f.mission_id = any($1)";

pub(crate) const FEATURE_MAP_UPSERT: &str = "insert into mission_feature_maps \
    (mission_id, head_commit, registry_path, registry, counts, updated_at_ms, backlog) \
    values ($1, $2, $3, $4, $5, spawn_now_ms(), $7) \
    on conflict (mission_id) do update set \
    (head_commit, registry_path, registry, counts, updated_at_ms, sync_attempts, backlog) = \
    (excluded.head_commit, excluded.registry_path, excluded.registry, excluded.counts, \
     excluded.updated_at_ms, case when $6 then 0 else mission_feature_maps.sync_attempts end, excluded.backlog)";

/// One online runtime probe observation stored in `mission_feature_runtime_probes`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeatureRuntimeProbe<'a> {
    /// Owning mission id.
    pub mission_id: i64,
    /// Target kind (`"scenario"`, `"file"`, or `"route"`).
    pub target_kind: &'a str,
    /// Normalized target identifier.
    pub target: &'a str,
    /// 40-char lowercase hex commit observed running.
    pub commit: &'a str,
    /// Probe status (`"healthy"` or `"red"`).
    pub status: &'a str,
    /// Observer identity.
    pub source: &'a str,
    /// Optional concise failure summary.
    pub detail: Option<&'a str>,
    /// Observation timestamp (ms).
    pub observed_at_ms: i64,
    /// Expiration timestamp (ms).
    pub expires_at_ms: i64,
}

impl PostgresStore {
    pg_methods! {
        /// Newest `deploy.finished` records up to `limit` (clamped to `1..=100`).
        pub fn deploy_facts(&self, limit: i64) -> Result<Value, StoreError> {
            query_json(DEPLOY_RECORDS, &limit.clamp(1, 100))
        }
        /// Newest successful `deploy.finished` over the whole log, or `null`.
        pub fn live_deploy_fact(&self) -> Result<Value, StoreError> { query_json(LIVE_DEPLOY) }
        /// Every open or active mission's blockers (`MISSION_BLOCKERS`).
        pub fn mission_blockers(&self) -> Result<Value, StoreError> { query_json(MISSION_BLOCKERS) }
        /// Every mission's live feature-map snapshot (`FEATURE_MAP_ROWS`).
        pub fn feature_map_rows(&self) -> Result<Value, StoreError> { query_json(FEATURE_MAP_ROWS) }
        /// Live feature-map snapshots for `mission_ids` (`FEATURE_MAP_ROWS_FOR`).
        pub fn feature_map_rows_for(&self, mission_ids: &[i64]) -> Result<Value, StoreError> {
            query_json(FEATURE_MAP_ROWS_FOR, &mission_ids)
        }
        /// Minimal sync-decision fields from `mission_feature_maps`.
        pub fn feature_sync_rows(&self) -> Result<Value, StoreError> {
            query_json(
                "select coalesce(jsonb_object_agg(mission_id::text, jsonb_build_object( \
                    'head_commit', head_commit, 'sync_commit', sync_commit, 'sync_task', sync_task, \
                    'sync_attempts', sync_attempts, 'has_backlog', backlog is not null)), '{}'::jsonb) \
                   from mission_feature_maps"
            )
        }
        /// Upsert `mission`'s signed baseline `statement` at `commit` for `signer`.
        pub fn feature_attestation_upsert_for_signer(&self, mission: i64, commit: &str, signer: &str, statement: &str, signature: &str) -> Result<u64, StoreError> {
            execute(
                "insert into mission_feature_attestations (mission_id, commit, signer, statement, signature, at_ms) \
                 values ($1, $2, $3, $4, $5, spawn_now_ms()) \
                 on conflict (mission_id, commit, signer) do update set (statement, signature, at_ms) \
                 = (excluded.statement, excluded.signature, excluded.at_ms)",
                &mission, &commit, &signer, &statement, &signature
            )
        }
        /// Fetch `mission`'s signed baseline at `commit` for `signer`.
        pub fn feature_attestation_get_for_signer(&self, mission: i64, commit: &str, signer: &str) -> Result<Option<Value>, StoreError> {
            query_opt_json(
                "select jsonb_build_object('statement', statement, 'signature', signature, 'at_ms', at_ms, 'signer', signer) \
                   from mission_feature_attestations where mission_id = $1 and commit = $2 and signer = $3",
                &mission, &commit, &signer
            )
        }
        /// Fetch all signed baselines for `mission` at `commit`, ordered by `signer` ascending.
        pub fn feature_attestations_list(&self, mission: i64, commit: &str) -> Result<Vec<Value>, StoreError> {
            query_decoded(
                "select coalesce(jsonb_agg( \
                    jsonb_build_object('statement', statement, 'signature', signature, 'at_ms', at_ms, 'signer', signer) \
                    order by signer asc), '[]'::jsonb) \
                   from mission_feature_attestations where mission_id = $1 and commit = $2",
                &mission, &commit
            )
        }
        /// Fetch `mission`'s signed baseline at `commit` (legacy single-row helper).
        pub fn feature_attestation_get(&self, mission: i64, commit: &str) -> Result<Option<Value>, StoreError> {
            query_opt_json(
                "select jsonb_build_object('statement', statement, 'signature', signature, 'at_ms', at_ms, 'signer', signer) \
                   from mission_feature_attestations where mission_id = $1 and commit = $2 \
                  order by signer asc, at_ms desc limit 1",
                &mission, &commit
            )
        }
        /// Commits with baseline attestations across `missions`.
        pub fn feature_attestation_commits(&self, missions: &[i64]) -> Result<BTreeSet<String>, StoreError> {
            query_decoded(
                "select coalesce(jsonb_agg(distinct commit), '[]') from mission_feature_attestations where mission_id = any($1)",
                &missions
            )
        }
        /// Recent signed baselines across `missions`, newest first (clamped to `1..=256`).
        pub fn feature_attestations_for_missions(&self, missions: &[i64], limit: i64) -> Result<Vec<Value>, StoreError> {
            query_decoded(
                "select coalesce(jsonb_agg( \
                    jsonb_build_object('mission_id', mission_id, 'commit', commit, 'statement', statement, \
                        'signature', signature, 'at_ms', at_ms, 'signer', signer) \
                    order by at_ms desc, commit desc, signer asc), '[]'::jsonb) \
                   from (select mission_id, commit, statement, signature, at_ms, signer \
                           from mission_feature_attestations \
                          where mission_id = any($1) \
                          order by at_ms desc, commit desc, signer asc \
                          limit $2) t",
                &missions, &limit.clamp(1, 256)
            )
        }
        /// Upsert one online runtime probe observation.
        pub fn feature_runtime_probe_upsert(&self, probe: &FeatureRuntimeProbe<'_>) -> Result<u64, StoreError> {
            execute(
                "insert into mission_feature_runtime_probes \
                 (mission_id, target_kind, target, commit, status, source, detail, observed_at_ms, expires_at_ms) \
                 values ($1, $2, $3, $4, $5, $6, $7, $8, $9) \
                 on conflict (mission_id, target_kind, target) do update set \
                 (commit, status, source, detail, observed_at_ms, expires_at_ms) = \
                 (excluded.commit, excluded.status, excluded.source, excluded.detail, excluded.observed_at_ms, excluded.expires_at_ms) \
                 where excluded.observed_at_ms > mission_feature_runtime_probes.observed_at_ms \
                    or (excluded.observed_at_ms = mission_feature_runtime_probes.observed_at_ms \
                        and excluded.status = 'red' and mission_feature_runtime_probes.status = 'healthy')",
                &probe.mission_id, &probe.target_kind, &probe.target, &probe.commit, &probe.status,
                &probe.source, &probe.detail, &probe.observed_at_ms, &probe.expires_at_ms
            )
        }
        /// Recorded online runtime probe observations for `missions`, newest first.
        pub fn feature_runtime_probes_get(&self, missions: &[i64]) -> Result<Value, StoreError> {
            query_json(
                "select coalesce(jsonb_agg(jsonb_build_object( \
                   'mission_id', mission_id, 'target_kind', target_kind, 'target', target, \
                   'commit', commit, 'status', status, 'source', source, 'detail', detail, \
                   'observed_at_ms', observed_at_ms, 'expires_at_ms', expires_at_ms) \
                   order by observed_at_ms desc, target_kind asc, target asc), '[]'::jsonb) \
                   from mission_feature_runtime_probes where mission_id = any($1)",
                &missions
            )
        }
        /// Open `mission_source_reds` episodes across `sources`, commit-mapped to current `main`.
        pub fn feature_source_reds(&self, sources: &[&str]) -> Result<Value, StoreError> {
            query_json(
                "select coalesce(jsonb_agg(jsonb_build_object( \
                   'source', r.source, 'scenario', r.scenario, 'main', coalesce(rm.now, r.main), \
                   'since_ms', r.since_ms, 'red_ms', r.red_ms, 'probed_ms', p.probed_ms, 'failures', r.failures) \
                   order by r.red_ms desc, r.since_ms desc, r.scenario asc), '[]'::jsonb) \
                   from mission_source_reds r cross join lateral spawn_commit_now_rows(r.main) rm \
                   left join mission_source_red_probes p on p.source = r.source where r.source = any($1)",
                &sources
            )
        }
        /// Set `mission`'s sync head, pending task, and attempts.
        pub fn feature_map_sync_mark(&self, mission: i64, commit: Option<&str>, task: Option<i64>, attempts: i32) -> Result<u64, StoreError> {
            execute(
                "update mission_feature_maps set (sync_commit, sync_task, sync_attempts) = ($2, $3, $4) where mission_id = $1",
                &mission, &commit, &task, &attempts
            )
        }
    }

    /// Upsert `mission`'s signed baseline `statement` at `commit` under the legacy `""` signer.
    pub fn feature_attestation_upsert(
        &self,
        mission: i64,
        commit: &str,
        statement: &str,
        signature: &str,
    ) -> Result<u64, StoreError> {
        self.feature_attestation_upsert_for_signer(mission, commit, "", statement, signature)
    }

    /// Store one mission's feature-map snapshot (`FEATURE_MAP_UPSERT`).
    pub fn feature_map_upsert(&self, map: &crate::FeatureMapUpsert<'_>) -> Result<u64, StoreError> {
        self.execute(
            FEATURE_MAP_UPSERT,
            &[
                &map.mission,
                &map.head,
                &map.path,
                &map.registry,
                map.counts,
                &map.clean,
                &map.backlog,
            ],
        )
    }
}

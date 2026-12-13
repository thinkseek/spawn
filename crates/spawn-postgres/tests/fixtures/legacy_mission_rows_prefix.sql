-- Frozen pre-Perf-Slice-P2 oracle for `mission_rows!` (origin/main). The only
-- difference from the current query is the `gates` correlated subquery, which
-- used to detoast `spawn_events.kind`; everything below is the unchanged
-- projection. The integration test appends the feature/objective predicate
-- and the closing `) x`, exactly as the `mission_rows!` macro does. This is
-- the `old_sql` side of the exact-JSONB-equality proof.
select coalesce(jsonb_agg(row_to_json(x) order by x.id), '[]'::jsonb)
from (
  select m.id, m.text, m.state, m.sources, m.gate, m.accept, m.budget, m.baseline, m.halted,
         m.scenario_floor, m.gate_rejections, m.gate_aborts, m.objectives,
         m.created_at_ms, m.updated_at_ms,
         (select max(e.recorded_at_ms) from spawn_events e
           where e.session_id = 'session_control' and e.event_name = 'control.recorded'
             and e.kind -> 'detail' -> 'record' ->> 'type' = 'mission.configured'
             and e.kind -> 'detail' -> 'record' ->> 'id' = m.id::text) as configured_ms,
         coalesce((select jsonb_agg(jsonb_build_object(
                     'event', e.id,
                     'objective', (e.kind -> 'detail' -> 'record' ->> 'objective')::integer,
                     'task', (e.kind -> 'detail' -> 'record' ->> 'task')::bigint,
                     'base', e.kind -> 'detail' -> 'record' ->> 'base',
                     'at_ms', e.recorded_at_ms) order by e.session_seq, e.id)
                     from spawn_events e
                    where e.session_id = 'session_control' and e.event_name = 'control.recorded'
                      and e.kind -> 'detail' -> 'record' ->> 'type' = 'objective.solved'
                      and e.kind -> 'detail' -> 'record' ->> 'id' = m.id::text), '[]'::jsonb)
           as solved_on_base,
         coalesce((select jsonb_agg(jsonb_build_object(
                     'objective', o.objective, 'by', o.by, 'reason', o.reason,
                     'caller', o.caller, 'at_ms', o.at_ms) order by o.at_ms, o.event)
                     from mission_retired_objectives o where o.mission_id = m.id), '[]'::jsonb)
           as retired,
         (select jsonb_build_object('name', r.name, 'agent_id', r.agent_id,
                                    'session_id', r.session_id, 'state', r.state)
            from mission_residents r where r.name = m.objectives ->> 'resident') as resident,
         coalesce((select jsonb_agg(jsonb_build_object(
                     'id', k.id, 'kind', k.kind, 'agent_id', k.agent_id,
                     'session_id', k.session_id, 'state', k.state, 'revisions', k.revisions,
                     'objective', k.objective, 'candidate', k.candidate, 'base', k.base,
                     'metric', k.metric, 'scenario', k.scenario,
                     'brief', left(k.brief, 600), 'review_note', left(k.review_note, 2000),
                     'created_by', k.created_by, 'created_at_ms', k.created_at_ms,
                     'delivered_at_ms', k.delivered_at_ms, 'updated_at_ms', k.updated_at_ms,
                     'landed_seq', case when k.state = 'landed' then (
                       select max(e.session_seq)
                         from spawn_events e
                        where e.session_id = 'session_control'
                          and e.event_name = 'control.recorded'
                          and e.kind -> 'detail' -> 'record' ->> 'type' = 'task.landed'
                          and e.kind -> 'detail' -> 'record' ->> 'id' = k.id::text
                     ) end,
                     'chain', case when exists (select 1 from coord_contracts c where c.task = k.id) then (
                       select jsonb_build_object(
                                'contract_digest', ch.contract_digest,
                                'base_commit', ch.base_commit,
                                'handoff_digest', rp.handoff_digest,
                                'commit', rp.commit,
                                'touched', coalesce(rp.touched, '[]'::jsonb),
                                'gate_verdict', gt.gate_verdict,
                                'gate_verifier', gt.gate_verifier,
                                'verifier_digest', gt.verifier_digest,
                                'gate_signed', coalesce(gt.gate_signed, false),
                                'review_by', rv.review_by,
                                'review_signed', coalesce(rv.review_signed, false))
                         from (select c.digest as contract_digest,
                                      c.contract -> 'base' ->> 'commit' as base_commit
                                 from coord_contracts c
                                where c.task = k.id
                                order by c.revision desc limit 1) ch
                         left join lateral (
                           select e.session_seq as reported_seq,
                                  rec ->> 'handoff_digest' as handoff_digest,
                                  rec -> 'handoff' ->> 'commit' as commit,
                                  rec -> 'handoff' -> 'touched' as touched
                             from spawn_events e
                            cross join lateral (select e.kind -> 'detail' -> 'record' as rec) x
                            where e.session_id = 'session_control'
                              and e.event_name = 'control.recorded'
                              and rec ->> 'type' = 'task.reported'
                              and rec ->> 'id' = k.id::text
                              and rec -> 'handoff' ->> 'contract' = ch.contract_digest
                            order by e.session_seq desc limit 1) rp on true
                         left join lateral (
                           select gr ->> 'verdict' as gate_verdict,
                                  gr ->> 'verifier' as gate_verifier,
                                  gr ->> 'verifier_digest' as verifier_digest,
                                  nullif(gr ->> 'attestation_signature', '') is not null as gate_signed
                             from spawn_events e
                            cross join lateral (select e.kind -> 'detail' -> 'record' as gr) gx
                            where rp.handoff_digest is not null
                              and e.session_id = 'session_control'
                              and e.event_name = 'control.recorded'
                              and e.session_seq > rp.reported_seq
                              and gr ->> 'type' = 'task.gated'
                              and gr ->> 'id' = k.id::text
                              and gr ->> 'verdict' = 'accepted'
                              and gr ->> 'handoff_digest' = rp.handoff_digest
                            order by e.session_seq desc limit 1) gt on true
                         left join lateral (
                           select rr ->> 'by' as review_by,
                                  nullif(rr ->> 'attestation_signature', '') is not null as review_signed
                             from spawn_events e
                            cross join lateral (select e.kind -> 'detail' -> 'record' as rr) rx
                            where rp.handoff_digest is not null
                              and e.session_id = 'session_control'
                              and e.event_name = 'control.recorded'
                              and e.session_seq > rp.reported_seq
                              and rr ->> 'type' = 'task.reviewed'
                              and rr ->> 'id' = k.id::text
                              and rr ->> 'accepted' = 'true'
                              and rr ->> 'handoff_digest' = rp.handoff_digest
                            order by e.session_seq desc limit 1) rv on true
                     ) end,
                     'gates', coalesce((
                        select jsonb_agg(jsonb_build_object(
                                 'verdict', r ->> 'verdict', 'reason', r ->> 'reason',
                                 'metric', r ->> 'metric', 'candidate', r ->> 'candidate',
                                 'at_ms', e.recorded_at_ms) order by e.session_seq)
                          from spawn_events e
                         cross join lateral (select e.kind -> 'detail' -> 'record' as r) g
                         where e.session_id = 'session_control'
                           and e.event_name = 'control.recorded'
                           and r ->> 'type' = 'task.gated'
                           and r ->> 'id' = k.id::text), '[]'::jsonb))
                     order by k.id desc)
                   from mission_tasks k where k.mission_id = m.id), '[]'::jsonb) as tasks
    from mission_missions m
   where

-- =========================================================================
-- Unified dispatch admission, relaxation grants, atomic budget reservations,
-- and sanitized allow/deny audit trail (#734).
-- Row lock order across all budget/grant mutators:
--   mission_missions -> spawn_dispatch_grants -> spawn_budget_accounts -> spawn_budget_reservations
-- =========================================================================

create table if not exists spawn_dispatch_policies (
    scope_kind    text   not null check (scope_kind in ('global', 'project')),
    scope_id      text   not null check (scope_id <> ''),
    policy        jsonb  not null check (jsonb_typeof(policy) = 'object'),
    updated_by    text   not null check (updated_by <> ''),
    updated_at_ms bigint not null,
    primary key (scope_kind, scope_id)
);

create table if not exists spawn_dispatch_grants (
    grant_id       text    primary key check (grant_id <> ''),
    issued_by      text    not null check (issued_by <> ''),
    reason         text    not null,
    scope          jsonb   not null check (jsonb_typeof(scope) = 'object'),
    relaxation     jsonb   not null check (jsonb_typeof(relaxation) = 'object'),
    max_uses       integer not null check (max_uses >= 1),
    uses_consumed  integer not null default 0 check (uses_consumed >= 0),
    created_at_ms  bigint  not null,
    expires_at_ms  bigint  not null,
    revoked_at_ms  bigint,
    revoked_by     text,
    revoke_reason  text
);

create index if not exists spawn_dispatch_grants_active
    on spawn_dispatch_grants (expires_at_ms desc)
    where revoked_at_ms is null;

create table if not exists spawn_budget_accounts (
    account_id          text    primary key check (account_id <> ''),
    provider            text    not null check (provider <> ''),
    billing_kind        text    not null check (billing_kind in ('subscription', 'paid', 'free')),
    status              text    not null default 'active'
                        check (status in ('active', 'revoked', 'expired', 'unavailable')),
    status_reason       text,
    budget_micro_usd    bigint  check (budget_micro_usd is null or budget_micro_usd >= 0),
    base_spent_micro_usd bigint not null default 0 check (base_spent_micro_usd >= 0),
    budget_verified     boolean not null default false,
    pool_id             text,
    updated_at_ms       bigint  not null
);

create table if not exists spawn_budget_reservations (
    reservation_id      text    primary key check (reservation_id <> ''),
    idempotency_key     text    not null unique check (idempotency_key <> ''),
    account_id          text    not null references spawn_budget_accounts(account_id),
    mission_id          bigint,
    task_id             bigint,
    execution_id        text,
    grant_id            text    references spawn_dispatch_grants(grant_id),
    reserved_micro_usd  bigint  not null check (reserved_micro_usd > 0),
    settled_micro_usd   bigint  not null default 0 check (settled_micro_usd >= 0),
    late_debit_micro_usd bigint not null default 0 check (late_debit_micro_usd >= 0),
    state               text    not null
                        check (state in ('reserved', 'timed_out_unconfirmed', 'settled', 'cancelled_before_outbound')),
    outbound_dispatched boolean not null default false,
    created_at_ms       bigint  not null,
    expires_at_ms       bigint  not null,
    updated_at_ms       bigint  not null
);

create index if not exists spawn_budget_reservations_account_state
    on spawn_budget_reservations (account_id, state);
create index if not exists spawn_budget_reservations_mission_time
    on spawn_budget_reservations (mission_id, created_at_ms)
    where mission_id is not null;

create table if not exists spawn_budget_receipts (
    reservation_id   text   not null references spawn_budget_reservations(reservation_id),
    receipt_id       text   not null check (receipt_id <> ''),
    kind             text   not null check (kind in ('final', 'late_debit')),
    amount_micro_usd bigint not null check (amount_micro_usd >= 0),
    recorded_at_ms   bigint not null,
    primary key (reservation_id, receipt_id)
);

-- Outbound idempotency fence for non-metered dispatch (subscription/free),
-- which intentionally creates no spawn_budget_reservations row. One row per
-- caller idempotency key; 'outbound' is fail-closed and never downgraded.
create table if not exists spawn_dispatch_idempotency (
    idempotency_key text    primary key check (idempotency_key <> ''),
    billing_kind    text    not null check (billing_kind in ('subscription', 'free')),
    account_id      text,
    mission_id      bigint,
    task_id         bigint,
    grant_id        text,
    claim_token     text    not null default '',
    state           text    not null
                    check (state in ('admitted', 'outbound', 'cancelled_before_outbound')),
    created_at_ms   bigint  not null,
    updated_at_ms   bigint  not null
);

-- Upgrade pre-claim-token deployments; the default keeps old rows unowned, so
-- only an explicit owner token can ever release or advance them.
alter table spawn_dispatch_idempotency
    add column if not exists claim_token text not null default '';

create table if not exists spawn_dispatch_audit (
    id                  bigint generated by default as identity primary key,
    at_ms               bigint not null,
    entry_point         text   not null check (entry_point in ('initial', 'redispatch', 'fallback', 'automation')),
    decision            text   not null check (decision in ('allow', 'wait', 'deny')),
    reason_code         text   not null check (reason_code <> ''),
    reason_text         text   not null,
    mission_id          bigint,
    task_id             bigint,
    session_id          text,
    execution_id        text,
    principal           text   not null,
    engine              text   not null,
    model               text,
    account_id          text,
    billing_kind        text   not null check (billing_kind in ('subscription', 'paid', 'free')),
    grant_id            text,
    reservation_id      text,
    max_spend_micro_usd bigint,
    effective_policy    jsonb  not null default '{}'::jsonb,
    evidence            jsonb  not null default '{}'::jsonb
);

drop index if exists spawn_dispatch_audit_task;
create index if not exists spawn_dispatch_audit_mission
    on spawn_dispatch_audit (mission_id, id desc) where mission_id is not null;
drop index if exists spawn_dispatch_audit_time;

create or replace function spawn_dispatch_policy_set(
    p_scope_kind text,
    p_scope_id text,
    p_policy jsonb,
    p_by text
) returns jsonb language plpgsql as $$
declare
    v_now bigint := spawn_now_ms();
begin
    perform spawn_lock_migrate_shared();
    if p_scope_kind not in ('global', 'project') then
        raise exception 'invalid policy scope_kind %', p_scope_kind using errcode = '22023';
    end if;
    if p_scope_id is null or trim(p_scope_id) = '' then
        raise exception 'policy scope_id must not be empty' using errcode = '22023';
    end if;
    if p_policy is null or jsonb_typeof(p_policy) <> 'object' then
        raise exception 'policy must be a JSON object' using errcode = '22023';
    end if;
    if lower(trim(coalesce(p_by, ''))) not in ('owner', 'admin') then
        raise exception 'principal % is not authorized to change dispatch policy', p_by
            using errcode = '42501';
    end if;
    insert into spawn_dispatch_policies (scope_kind, scope_id, policy, updated_by, updated_at_ms)
    values (p_scope_kind, trim(p_scope_id), p_policy, trim(p_by), v_now)
    on conflict (scope_kind, scope_id) do update
       set policy = excluded.policy,
           updated_by = excluded.updated_by,
           updated_at_ms = excluded.updated_at_ms;
    return jsonb_build_object(
        'scope_kind', p_scope_kind,
        'scope_id', trim(p_scope_id),
        'policy', p_policy,
        'updated_by', trim(p_by),
        'updated_at_ms', v_now
    );
end $$;

create or replace function spawn_dispatch_grant_issue(
    p_grant_id text,
    p_issued_by text,
    p_reason text,
    p_scope jsonb,
    p_relaxation jsonb,
    p_max_uses integer,
    p_expires_at_ms bigint
) returns jsonb language plpgsql as $$
declare
    v_now bigint := spawn_now_ms();
begin
    perform spawn_lock_migrate_shared();
    if lower(trim(coalesce(p_issued_by, ''))) not in ('owner', 'admin') then
        raise exception 'principal % is not authorized to issue relaxation grants', p_issued_by
            using errcode = '42501';
    end if;
    if p_grant_id is null or trim(p_grant_id) = '' then
        raise exception 'grant_id must not be empty' using errcode = '22023';
    end if;
    if p_max_uses is null or p_max_uses < 1 then
        raise exception 'max_uses must be >= 1' using errcode = '22023';
    end if;
    if p_expires_at_ms is null or p_expires_at_ms <= v_now then
        raise exception 'expires_at_ms must be in the future' using errcode = '22023';
    end if;
    if p_scope is null or jsonb_typeof(p_scope) <> 'object'
       or p_relaxation is null or jsonb_typeof(p_relaxation) <> 'object' then
        raise exception 'scope and relaxation must be JSON objects' using errcode = '22023';
    end if;
    insert into spawn_dispatch_grants (
        grant_id, issued_by, reason, scope, relaxation, max_uses,
        uses_consumed, created_at_ms, expires_at_ms
    ) values (
        trim(p_grant_id), trim(p_issued_by), coalesce(p_reason, ''), p_scope, p_relaxation,
        p_max_uses, 0, v_now, p_expires_at_ms
    );
    return jsonb_build_object(
        'grant_id', trim(p_grant_id),
        'issued_by', trim(p_issued_by),
        'reason', coalesce(p_reason, ''),
        'scope', p_scope,
        'relaxation', p_relaxation,
        'max_uses', p_max_uses,
        'uses_consumed', 0,
        'created_at_ms', v_now,
        'expires_at_ms', p_expires_at_ms,
        'revoked_at_ms', null,
        'revoked_by', null
    );
end $$;

create or replace function spawn_dispatch_grant_revoke(
    p_grant_id text,
    p_revoked_by text,
    p_reason text
) returns jsonb language plpgsql as $$
declare
    v_now bigint := spawn_now_ms();
    v_row spawn_dispatch_grants%rowtype;
begin
    perform spawn_lock_migrate_shared();
    if lower(trim(coalesce(p_revoked_by, ''))) not in ('owner', 'admin') then
        raise exception 'principal % is not authorized to revoke relaxation grants', p_revoked_by
            using errcode = '42501';
    end if;
    select * into v_row from spawn_dispatch_grants where grant_id = p_grant_id for update;
    if not found then
        raise exception 'grant % not found', p_grant_id using errcode = 'P0002';
    end if;
    if v_row.revoked_at_ms is null then
        update spawn_dispatch_grants
           set revoked_at_ms = v_now,
               revoked_by = trim(p_revoked_by),
               revoke_reason = coalesce(p_reason, '')
         where grant_id = p_grant_id
        returning * into v_row;
    end if;
    return jsonb_build_object(
        'grant_id', v_row.grant_id,
        'issued_by', v_row.issued_by,
        'reason', v_row.reason,
        'scope', v_row.scope,
        'relaxation', v_row.relaxation,
        'max_uses', v_row.max_uses,
        'uses_consumed', v_row.uses_consumed,
        'created_at_ms', v_row.created_at_ms,
        'expires_at_ms', v_row.expires_at_ms,
        'revoked_at_ms', v_row.revoked_at_ms,
        'revoked_by', v_row.revoked_by,
        'revoke_reason', v_row.revoke_reason
    );
end $$;

create or replace function spawn_budget_account_summary(p_account_id text)
returns jsonb language sql stable as $$
    select coalesce(
        (select jsonb_build_object(
            'account_id', a.account_id,
            'provider', a.provider,
            'billing_kind', a.billing_kind,
            'status', a.status,
            'status_reason', a.status_reason,
            'pool_id', a.pool_id,
            'budget_micro_usd', a.budget_micro_usd,
            'budget_verified', a.budget_verified,
            'spent_micro_usd', a.base_spent_micro_usd + r.spent,
            'committed_micro_usd', r.committed,
            'in_flight_reserved_micro_usd', r.in_flight,
            'available_micro_usd', case
                when a.budget_micro_usd is not null then
                    greatest(0::bigint, a.budget_micro_usd - (a.base_spent_micro_usd + r.spent + r.committed + r.in_flight))
                else null
            end,
            'updated_at_ms', a.updated_at_ms
        )
        from spawn_budget_accounts a
        cross join lateral (
            select coalesce(sum(case
                       when b.state = 'settled' then b.settled_micro_usd + b.late_debit_micro_usd
                       when b.state = 'timed_out_unconfirmed' then b.late_debit_micro_usd
                       else 0::bigint
                   end), 0::bigint) as spent,
                   coalesce(sum(case
                       when b.state = 'timed_out_unconfirmed' then
                           greatest(0::bigint, b.reserved_micro_usd - b.late_debit_micro_usd)
                       else 0::bigint
                   end), 0::bigint) as committed,
                   coalesce(sum(case
                       when b.state = 'reserved' then b.reserved_micro_usd
                       else 0::bigint
                   end), 0::bigint) as in_flight
              from spawn_budget_reservations b
             where b.account_id = a.account_id
        ) r
        where a.account_id = p_account_id),
        'null'::jsonb
    )
$$;

create or replace function spawn_budget_account_upsert(
    p_account_id text,
    p_provider text,
    p_billing_kind text,
    p_status text,
    p_status_reason text,
    p_budget_micro_usd bigint,
    p_budget_verified boolean,
    p_pool_id text
) returns jsonb language plpgsql as $$
declare
    v_now bigint := spawn_now_ms();
begin
    perform spawn_lock_migrate_shared();
    if p_account_id is null or trim(p_account_id) = '' then
        raise exception 'account_id must not be empty' using errcode = '22023';
    end if;
    if p_provider is null or trim(p_provider) = '' then
        raise exception 'provider must not be empty' using errcode = '22023';
    end if;
    if p_billing_kind not in ('subscription', 'paid', 'free') then
        raise exception 'invalid billing_kind %', p_billing_kind using errcode = '22023';
    end if;
    if p_status not in ('active', 'revoked', 'expired', 'unavailable') then
        raise exception 'invalid account status %', p_status using errcode = '22023';
    end if;
    if p_budget_micro_usd is not null and p_budget_micro_usd < 0 then
        raise exception 'budget_micro_usd must be >= 0' using errcode = '22023';
    end if;
    insert into spawn_budget_accounts (
        account_id, provider, billing_kind, status, status_reason,
        budget_micro_usd, budget_verified, pool_id, updated_at_ms
    ) values (
        trim(p_account_id), trim(p_provider), p_billing_kind, p_status, p_status_reason,
        p_budget_micro_usd, coalesce(p_budget_verified, false), p_pool_id, v_now
    )
    on conflict (account_id) do update
       set provider = excluded.provider,
           billing_kind = excluded.billing_kind,
           status = excluded.status,
           status_reason = excluded.status_reason,
           budget_micro_usd = excluded.budget_micro_usd,
           budget_verified = excluded.budget_verified,
           pool_id = excluded.pool_id,
           updated_at_ms = excluded.updated_at_ms;
    return spawn_budget_account_summary(trim(p_account_id));
end $$;

create or replace function spawn_budget_reserve(
    p_reservation_id text,
    p_idempotency_key text,
    p_account_id text,
    p_mission_id bigint,
    p_task_id bigint,
    p_execution_id text,
    p_grant_id text,
    p_reserved_micro_usd bigint,
    p_effective_account_cap_micro_usd bigint,
    p_project_daily_cap_micro_usd bigint,
    p_day_start_ms bigint,
    p_ttl_ms bigint
) returns jsonb language plpgsql as $$
declare
    v_now bigint := spawn_now_ms();
    v_key text;
    v_existing spawn_budget_reservations%rowtype;
    v_grant spawn_dispatch_grants%rowtype;
    v_acct spawn_budget_accounts%rowtype;
    v_spent bigint := 0;
    v_committed bigint := 0;
    v_in_flight bigint := 0;
    v_effective_budget bigint;
    v_mission_cost bigint := 0;
    v_mission_res bigint := 0;
    v_inserted integer;
begin
    perform spawn_lock_migrate_shared();
    if p_reservation_id is null or trim(p_reservation_id) = ''
       or p_idempotency_key is null or trim(p_idempotency_key) = '' then
        raise exception 'reservation_id and idempotency_key must not be empty'
            using errcode = '22023';
    end if;
    if p_idempotency_key ~ '[[:space:]]' then
        raise exception 'idempotency_key must not contain whitespace'
            using errcode = '22023';
    end if;
    v_key := trim(p_idempotency_key);
    if p_reserved_micro_usd is null or p_reserved_micro_usd <= 0 then
        raise exception 'reserved_micro_usd must be > 0' using errcode = '22023';
    end if;
    if p_ttl_ms is null or p_ttl_ms <= 0 then
        raise exception 'ttl_ms must be > 0' using errcode = '22023';
    end if;

    -- Idempotent replay check before consuming budget or grant uses.
    select * into v_existing
      from spawn_budget_reservations
     where idempotency_key = v_key;
    if found then
        if v_existing.account_id is distinct from p_account_id
           or coalesce(v_existing.grant_id, '') is distinct from coalesce(p_grant_id, '') then
            return jsonb_build_object(
                'admitted', false,
                'code', 'idempotency_key_conflict',
                'reason', format('idempotency key %s is already bound to another account or grant', v_key),
                'accounting', spawn_budget_account_summary(p_account_id)
            );
        end if;
        return jsonb_build_object(
            'admitted', true,
            'idempotent', true,
            'reservation_id', v_existing.reservation_id,
            'accounting', spawn_budget_account_summary(v_existing.account_id)
        );
    end if;

    -- Deterministic lock order: mission -> grant -> account -> reservations.
    if p_mission_id is not null then
        perform 1 from mission_missions where id = p_mission_id for update;
    end if;
    if p_grant_id is not null then
        select * into v_grant
          from spawn_dispatch_grants
         where grant_id = p_grant_id
           for update;
        if not found then
            return jsonb_build_object(
                'admitted', false,
                'code', 'grant_scope_mismatch',
                'reason', format('grant %s does not exist', p_grant_id)
            );
        end if;
        -- A concurrent same-key retry may have committed while this call waited
        -- for the grant row; replay it before reporting the grant exhausted.
        select * into v_existing
          from spawn_budget_reservations
         where idempotency_key = v_key;
        if found then
            if v_existing.account_id is distinct from p_account_id
               or coalesce(v_existing.grant_id, '') is distinct from coalesce(p_grant_id, '') then
                return jsonb_build_object(
                    'admitted', false,
                    'code', 'idempotency_key_conflict',
                    'reason', format('idempotency key %s is already bound to another account or grant', v_key),
                    'accounting', spawn_budget_account_summary(p_account_id)
                );
            end if;
            return jsonb_build_object(
                'admitted', true,
                'idempotent', true,
                'reservation_id', v_existing.reservation_id,
                'accounting', spawn_budget_account_summary(v_existing.account_id)
            );
        end if;
        if v_grant.revoked_at_ms is not null then
            return jsonb_build_object(
                'admitted', false,
                'code', 'grant_revoked',
                'reason', format('grant %s was revoked', p_grant_id)
            );
        end if;
        if v_now >= v_grant.expires_at_ms then
            return jsonb_build_object(
                'admitted', false,
                'code', 'grant_expired',
                'reason', format('grant %s expired at %s', p_grant_id, v_grant.expires_at_ms)
            );
        end if;
        if v_grant.uses_consumed >= v_grant.max_uses then
            return jsonb_build_object(
                'admitted', false,
                'code', 'grant_exhausted',
                'reason', format('grant %s exhausted (%s/%s)', p_grant_id, v_grant.uses_consumed, v_grant.max_uses)
            );
        end if;
    end if;

    select * into v_acct
      from spawn_budget_accounts
     where account_id = p_account_id
       for update;
    if not found then
        return jsonb_build_object(
            'admitted', false,
            'code', 'unverifiable_budget',
            'reason', format('budget account %s does not exist', p_account_id)
        );
    end if;
    if v_acct.status = 'revoked' then
        return jsonb_build_object(
            'admitted', false,
            'code', 'account_revoked',
            'reason', coalesce(v_acct.status_reason, 'account authorization revoked'),
            'accounting', spawn_budget_account_summary(p_account_id)
        );
    end if;
    if v_acct.status <> 'active' then
        return jsonb_build_object(
            'admitted', false,
            'code', 'account_unavailable',
            'reason', coalesce(v_acct.status_reason, format('account status is %s', v_acct.status)),
            'accounting', spawn_budget_account_summary(p_account_id)
        );
    end if;
    if not v_acct.budget_verified or v_acct.budget_micro_usd is null then
        return jsonb_build_object(
            'admitted', false,
            'code', 'unverifiable_budget',
            'reason', format('account %s budget is not verified', p_account_id),
            'accounting', spawn_budget_account_summary(p_account_id)
        );
    end if;

    -- Re-check idempotency key after acquiring account lock to serialize races.
    select * into v_existing
      from spawn_budget_reservations
     where idempotency_key = v_key;
    if found then
        if v_existing.account_id is distinct from p_account_id
           or coalesce(v_existing.grant_id, '') is distinct from coalesce(p_grant_id, '') then
            return jsonb_build_object(
                'admitted', false,
                'code', 'idempotency_key_conflict',
                'reason', format('idempotency key %s is already bound to another account or grant', v_key),
                'accounting', spawn_budget_account_summary(p_account_id)
            );
        end if;
        return jsonb_build_object(
            'admitted', true,
            'idempotent', true,
            'reservation_id', v_existing.reservation_id,
            'accounting', spawn_budget_account_summary(v_existing.account_id)
        );
    end if;

    select coalesce(sum(case
               when state = 'settled' then settled_micro_usd + late_debit_micro_usd
               when state = 'timed_out_unconfirmed' then late_debit_micro_usd
               else 0::bigint
           end), 0::bigint),
           coalesce(sum(case
               when state = 'timed_out_unconfirmed' then
                   greatest(0::bigint, reserved_micro_usd - late_debit_micro_usd)
               else 0::bigint
           end), 0::bigint),
           coalesce(sum(case
               when state = 'reserved' then reserved_micro_usd
               else 0::bigint
           end), 0::bigint)
      into v_spent, v_committed, v_in_flight
      from spawn_budget_reservations
     where account_id = p_account_id;

    v_spent := v_spent + v_acct.base_spent_micro_usd;
    v_effective_budget := case
        when p_effective_account_cap_micro_usd is not null then
            least(v_acct.budget_micro_usd, p_effective_account_cap_micro_usd)
        else v_acct.budget_micro_usd
    end;

    if v_spent + v_committed + v_in_flight + p_reserved_micro_usd > v_effective_budget then
        return jsonb_build_object(
            'admitted', false,
            'code', 'insufficient_budget',
            'reason', format(
                'account %s budget exhausted: encumbered %s + requested %s > budget %s micro_usd',
                p_account_id, v_spent + v_committed + v_in_flight, p_reserved_micro_usd, v_effective_budget
            ),
            'accounting', spawn_budget_account_summary(p_account_id)
        );
    end if;

    if p_project_daily_cap_micro_usd is not null and p_mission_id is not null then
        select coalesce(round(sum(coalesce(usd, 0)) * 1000000), 0)::bigint
          into v_mission_cost
          from spawn_cost_messages
         where mission_id = p_mission_id
           and at_ms >= coalesce(p_day_start_ms, 0);
        select coalesce(sum(case
                   when state = 'reserved' then reserved_micro_usd
                   when state = 'timed_out_unconfirmed' then
                       greatest(reserved_micro_usd, late_debit_micro_usd)
                   when state = 'settled' then settled_micro_usd + late_debit_micro_usd
                   else 0::bigint
               end), 0::bigint)
          into v_mission_res
          from spawn_budget_reservations
         where mission_id = p_mission_id
           and created_at_ms >= coalesce(p_day_start_ms, 0);
        if greatest(v_mission_cost, v_mission_res) + p_reserved_micro_usd > p_project_daily_cap_micro_usd then
            return jsonb_build_object(
                'admitted', false,
                'code', 'exceeds_project_daily_cap',
                'reason', format(
                    'mission %s daily spend cap %s micro_usd would be exceeded',
                    p_mission_id, p_project_daily_cap_micro_usd
                ),
                'accounting', spawn_budget_account_summary(p_account_id)
            );
        end if;
    end if;

    insert into spawn_budget_reservations (
        reservation_id, idempotency_key, account_id, mission_id, task_id,
        execution_id, grant_id, reserved_micro_usd, state, outbound_dispatched,
        created_at_ms, expires_at_ms, updated_at_ms
    ) values (
        trim(p_reservation_id), v_key, p_account_id, p_mission_id, p_task_id,
        p_execution_id, p_grant_id, p_reserved_micro_usd, 'reserved', false,
        v_now, v_now + p_ttl_ms, v_now
    )
    on conflict (idempotency_key) do nothing;
    get diagnostics v_inserted = row_count;

    -- Concurrent first-inserts converge on the winner's row instead of raising
    -- 23505 or consuming a second grant use. A winner bound to another account
    -- or grant is a hard conflict, never an idempotent replay.
    if v_inserted = 0 then
        select * into v_existing
          from spawn_budget_reservations
         where idempotency_key = v_key;
        if not found then
            raise exception 'idempotency conflict for % vanished', v_key
                using errcode = 'P0002';
        end if;
        if v_existing.account_id is distinct from p_account_id
           or coalesce(v_existing.grant_id, '') is distinct from coalesce(p_grant_id, '') then
            return jsonb_build_object(
                'admitted', false,
                'code', 'idempotency_key_conflict',
                'reason', format('idempotency key %s is already bound to another account or grant', v_key),
                'accounting', spawn_budget_account_summary(p_account_id)
            );
        end if;
        return jsonb_build_object(
            'admitted', true,
            'idempotent', true,
            'reservation_id', v_existing.reservation_id,
            'accounting', spawn_budget_account_summary(v_existing.account_id)
        );
    end if;

    if p_grant_id is not null then
        update spawn_dispatch_grants
           set uses_consumed = uses_consumed + 1
         where grant_id = p_grant_id;
    end if;

    return jsonb_build_object(
        'admitted', true,
        'idempotent', false,
        'reservation_id', trim(p_reservation_id),
        'accounting', spawn_budget_account_summary(p_account_id)
    );
end $$;

create or replace function spawn_budget_mark_outbound(p_reservation_id text)
returns jsonb language plpgsql as $$
declare
    v_now bigint := spawn_now_ms();
    v_acct_id text;
    v_grant_id text;
    v_grant spawn_dispatch_grants%rowtype;
    v_acct spawn_budget_accounts%rowtype;
    v_res spawn_budget_reservations%rowtype;
begin
    perform spawn_lock_migrate_shared();
    select account_id, grant_id into v_acct_id, v_grant_id
      from spawn_budget_reservations
     where reservation_id = p_reservation_id;
    if not found then
        return jsonb_build_object('ok', false, 'code', 'reservation_not_found',
                                  'reason', format('reservation %s not found', p_reservation_id));
    end if;

    if v_grant_id is not null then
        select * into v_grant from spawn_dispatch_grants where grant_id = v_grant_id for update;
    end if;
    select * into v_acct from spawn_budget_accounts where account_id = v_acct_id for update;
    select * into v_res from spawn_budget_reservations where reservation_id = p_reservation_id for update;

    if v_res.state <> 'reserved' then
        return jsonb_build_object(
            'ok', false,
            'code', 'reservation_not_active',
            'reason', format('reservation %s is in state %s', p_reservation_id, v_res.state),
            'accounting', spawn_budget_account_summary(v_acct_id)
        );
    end if;

    -- A concurrent in-flight replay must be refused before any grant/account
    -- cancellation side effects; outbound_dispatched is the fail-closed fence.
    if v_res.outbound_dispatched then
        return jsonb_build_object(
            'ok', false,
            'code', 'outbound_already_dispatched',
            'reason', format('reservation %s already dispatched outbound', p_reservation_id),
            'accounting', spawn_budget_account_summary(v_acct_id)
        );
    end if;

    if v_grant_id is not null and (v_grant.revoked_at_ms is not null or v_now >= v_grant.expires_at_ms) then
        if not v_res.outbound_dispatched then
            update spawn_budget_reservations
               set state = 'cancelled_before_outbound', updated_at_ms = v_now
             where reservation_id = p_reservation_id;
            update spawn_dispatch_grants
               set uses_consumed = greatest(0, uses_consumed - 1)
             where grant_id = v_grant_id;
        end if;
        return jsonb_build_object(
            'ok', false,
            'code', case when v_grant.revoked_at_ms is not null then 'grant_revoked' else 'grant_expired' end,
            'reason', case when v_grant.revoked_at_ms is not null
                then format('grant %s revoked before outbound execution', v_grant_id)
                else format('grant %s expired before outbound execution', v_grant_id) end,
            'accounting', spawn_budget_account_summary(v_acct_id)
        );
    end if;

    if v_acct.status <> 'active' then
        if not v_res.outbound_dispatched then
            update spawn_budget_reservations
               set state = 'cancelled_before_outbound', updated_at_ms = v_now
             where reservation_id = p_reservation_id;
            if v_grant_id is not null then
                update spawn_dispatch_grants
                   set uses_consumed = greatest(0, uses_consumed - 1)
                 where grant_id = v_grant_id;
            end if;
        end if;
        return jsonb_build_object(
            'ok', false,
            'code', case when v_acct.status = 'revoked' then 'account_revoked' else 'account_unavailable' end,
            'reason', coalesce(v_acct.status_reason, format('account %s is %s before outbound execution', v_acct_id, v_acct.status)),
            'accounting', spawn_budget_account_summary(v_acct_id)
        );
    end if;

    update spawn_budget_reservations
       set outbound_dispatched = true, updated_at_ms = v_now
     where reservation_id = p_reservation_id;

    return jsonb_build_object(
        'ok', true,
        'reservation_id', p_reservation_id,
        'accounting', spawn_budget_account_summary(v_acct_id)
    );
end $$;

create or replace function spawn_budget_settle(
    p_reservation_id text,
    p_receipt_id text,
    p_actual_micro_usd bigint
) returns jsonb language plpgsql as $$
declare
    v_now bigint := spawn_now_ms();
    v_acct_id text;
    v_res spawn_budget_reservations%rowtype;
    v_inserted integer := 0;
begin
    perform spawn_lock_migrate_shared();
    if p_receipt_id is null or trim(p_receipt_id) = '' then
        raise exception 'receipt_id must not be empty' using errcode = '22023';
    end if;
    if p_actual_micro_usd is null or p_actual_micro_usd < 0 then
        raise exception 'actual_micro_usd must be >= 0' using errcode = '22023';
    end if;

    select account_id into v_acct_id
      from spawn_budget_reservations
     where reservation_id = p_reservation_id;
    if not found then
        raise exception 'reservation % not found', p_reservation_id using errcode = 'P0002';
    end if;

    perform 1 from spawn_budget_accounts where account_id = v_acct_id for update;
    select * into v_res
      from spawn_budget_reservations
     where reservation_id = p_reservation_id
       for update;

    insert into spawn_budget_receipts (reservation_id, receipt_id, kind, amount_micro_usd, recorded_at_ms)
    values (p_reservation_id, trim(p_receipt_id), 'final', p_actual_micro_usd, v_now)
    on conflict (reservation_id, receipt_id) do nothing;
    get diagnostics v_inserted = row_count;

    if v_inserted = 0 then
        return jsonb_build_object(
            'settled', true,
            'duplicate', true,
            'reservation_id', p_reservation_id,
            'state', v_res.state,
            'accounting', spawn_budget_account_summary(v_acct_id)
        );
    end if;

    if v_res.state = 'cancelled_before_outbound' then
        raise exception 'cannot settle cancelled_before_outbound reservation %', p_reservation_id
            using errcode = '22023';
    end if;
    if v_res.state = 'settled' then
        raise exception 'reservation % already settled; use spawn_budget_late_debit for additional debits',
            p_reservation_id using errcode = '22023';
    end if;

    update spawn_budget_reservations
       set state = 'settled',
           settled_micro_usd = p_actual_micro_usd,
           updated_at_ms = v_now
     where reservation_id = p_reservation_id;

    return jsonb_build_object(
        'settled', true,
        'duplicate', false,
        'reservation_id', p_reservation_id,
        'state', 'settled',
        'accounting', spawn_budget_account_summary(v_acct_id)
    );
end $$;

create or replace function spawn_budget_timeout(p_reservation_id text)
returns jsonb language plpgsql as $$
declare
    v_now bigint := spawn_now_ms();
    v_acct_id text;
    v_res spawn_budget_reservations%rowtype;
begin
    perform spawn_lock_migrate_shared();
    select account_id into v_acct_id
      from spawn_budget_reservations
     where reservation_id = p_reservation_id;
    if not found then
        raise exception 'reservation % not found', p_reservation_id using errcode = 'P0002';
    end if;

    perform 1 from spawn_budget_accounts where account_id = v_acct_id for update;
    select * into v_res
      from spawn_budget_reservations
     where reservation_id = p_reservation_id
       for update;

    if v_res.state = 'reserved' then
        update spawn_budget_reservations
           set state = 'timed_out_unconfirmed',
               updated_at_ms = v_now
         where reservation_id = p_reservation_id
        returning * into v_res;
    end if;

    return jsonb_build_object(
        'reservation_id', p_reservation_id,
        'state', v_res.state,
        'accounting', spawn_budget_account_summary(v_acct_id)
    );
end $$;

create or replace function spawn_budget_late_debit(
    p_reservation_id text,
    p_receipt_id text,
    p_debit_micro_usd bigint
) returns jsonb language plpgsql as $$
declare
    v_now bigint := spawn_now_ms();
    v_acct_id text;
    v_res spawn_budget_reservations%rowtype;
    v_inserted integer := 0;
begin
    perform spawn_lock_migrate_shared();
    if p_receipt_id is null or trim(p_receipt_id) = '' then
        raise exception 'receipt_id must not be empty' using errcode = '22023';
    end if;
    if p_debit_micro_usd is null or p_debit_micro_usd < 0 then
        raise exception 'debit_micro_usd must be >= 0' using errcode = '22023';
    end if;

    select account_id into v_acct_id
      from spawn_budget_reservations
     where reservation_id = p_reservation_id;
    if not found then
        raise exception 'reservation % not found', p_reservation_id using errcode = 'P0002';
    end if;

    perform 1 from spawn_budget_accounts where account_id = v_acct_id for update;
    select * into v_res
      from spawn_budget_reservations
     where reservation_id = p_reservation_id
       for update;

    insert into spawn_budget_receipts (reservation_id, receipt_id, kind, amount_micro_usd, recorded_at_ms)
    values (p_reservation_id, trim(p_receipt_id), 'late_debit', p_debit_micro_usd, v_now)
    on conflict (reservation_id, receipt_id) do nothing;
    get diagnostics v_inserted = row_count;

    if v_inserted = 0 then
        return jsonb_build_object(
            'applied', true,
            'duplicate', true,
            'reservation_id', p_reservation_id,
            'state', v_res.state,
            'accounting', spawn_budget_account_summary(v_acct_id)
        );
    end if;

    update spawn_budget_reservations
       set late_debit_micro_usd = late_debit_micro_usd + p_debit_micro_usd,
           updated_at_ms = v_now
     where reservation_id = p_reservation_id
    returning * into v_res;

    return jsonb_build_object(
        'applied', true,
        'duplicate', false,
        'reservation_id', p_reservation_id,
        'state', v_res.state,
        'accounting', spawn_budget_account_summary(v_acct_id)
    );
end $$;

create or replace function spawn_budget_cancel_before_outbound(p_reservation_id text)
returns jsonb language plpgsql as $$
declare
    v_now bigint := spawn_now_ms();
    v_acct_id text;
    v_grant_id text;
    v_res spawn_budget_reservations%rowtype;
begin
    perform spawn_lock_migrate_shared();
    select account_id, grant_id into v_acct_id, v_grant_id
      from spawn_budget_reservations
     where reservation_id = p_reservation_id;
    if not found then
        raise exception 'reservation % not found', p_reservation_id using errcode = 'P0002';
    end if;

    if v_grant_id is not null then
        perform 1 from spawn_dispatch_grants where grant_id = v_grant_id for update;
    end if;
    perform 1 from spawn_budget_accounts where account_id = v_acct_id for update;
    select * into v_res
      from spawn_budget_reservations
     where reservation_id = p_reservation_id
       for update;

    if v_res.state = 'reserved' and not v_res.outbound_dispatched then
        update spawn_budget_reservations
           set state = 'cancelled_before_outbound',
               updated_at_ms = v_now
         where reservation_id = p_reservation_id;
        if v_grant_id is not null then
            update spawn_dispatch_grants
               set uses_consumed = greatest(0, uses_consumed - 1)
             where grant_id = v_grant_id;
        end if;
        return jsonb_build_object(
            'cancelled', true,
            'reservation_id', p_reservation_id,
            'accounting', spawn_budget_account_summary(v_acct_id)
        );
    end if;

    return jsonb_build_object(
        'cancelled', false,
        'reservation_id', p_reservation_id,
        'state', v_res.state,
        'outbound_dispatched', v_res.outbound_dispatched,
        'accounting', spawn_budget_account_summary(v_acct_id)
    );
end $$;

drop function if exists spawn_dispatch_fence_claim(text, text, text, bigint, bigint, text);
drop function if exists spawn_dispatch_fence_mark_outbound(text);
drop function if exists spawn_dispatch_fence_cancel(text);

create or replace function spawn_dispatch_fence_claim(
    p_idempotency_key text,
    p_claim_token text,
    p_billing_kind text,
    p_account_id text,
    p_mission_id bigint,
    p_task_id bigint,
    p_grant_id text
) returns jsonb language plpgsql as $$
declare
    v_now bigint := spawn_now_ms();
    v_key text;
    v_token text;
    v_row spawn_dispatch_idempotency%rowtype;
    v_inserted integer;
begin
    perform spawn_lock_migrate_shared();
    if p_idempotency_key is null or trim(p_idempotency_key) = ''
       or p_idempotency_key ~ '[[:space:]]' then
        raise exception 'idempotency_key must be non-empty and contain no whitespace'
            using errcode = '22023';
    end if;
    if p_claim_token is null or trim(p_claim_token) = ''
       or p_claim_token ~ '[[:space:]]' then
        raise exception 'claim_token must be non-empty and contain no whitespace'
            using errcode = '22023';
    end if;
    if p_billing_kind not in ('subscription', 'free') then
        raise exception 'billing_kind must be subscription or free' using errcode = '22023';
    end if;
    v_key := trim(p_idempotency_key);
    v_token := trim(p_claim_token);

    insert into spawn_dispatch_idempotency (
        idempotency_key, claim_token, billing_kind, account_id, mission_id,
        task_id, grant_id, state, created_at_ms, updated_at_ms
    ) values (
        v_key, v_token, p_billing_kind, p_account_id, p_mission_id,
        p_task_id, p_grant_id, 'admitted', v_now, v_now
    )
    on conflict (idempotency_key) do nothing;
    get diagnostics v_inserted = row_count;

    select * into v_row
      from spawn_dispatch_idempotency
     where idempotency_key = v_key
     for update;
    if not found then
        raise exception 'dispatch fence % missing after claim', v_key
            using errcode = 'P0002';
    end if;

    -- A pre-outbound cancellation (dry-run, automation admission, failed
    -- revalidation) releases the key. The next attempt re-arms it and becomes
    -- its owner under the fresh token; an admitted/outbound row keeps the
    -- original owner token below.
    if v_row.state = 'cancelled_before_outbound' then
        update spawn_dispatch_idempotency
           set claim_token = v_token,
               billing_kind = p_billing_kind,
               account_id = p_account_id,
               mission_id = p_mission_id,
               task_id = p_task_id,
               grant_id = p_grant_id,
               state = 'admitted',
               updated_at_ms = v_now
         where idempotency_key = v_row.idempotency_key;
        return jsonb_build_object(
            'admitted', true,
            'idempotent', false,
            'claim_token', v_token,
            'state', 'admitted'
        );
    end if;

    -- An existing admitted/outbound row keeps its original owner token; a
    -- concurrent claimant never receives the owner's token and must present
    -- its own matching token to cancel or advance the fence.
    return jsonb_build_object(
        'admitted', true,
        'idempotent', v_inserted = 0,
        'claim_token', case when v_inserted > 0 then v_token else null end,
        'state', v_row.state
    );
end $$;

create or replace function spawn_dispatch_fence_mark_outbound(
    p_idempotency_key text,
    p_claim_token text
)
returns jsonb language plpgsql as $$
declare
    v_now bigint := spawn_now_ms();
    v_key text;
    v_row spawn_dispatch_idempotency%rowtype;
begin
    perform spawn_lock_migrate_shared();
    if p_idempotency_key is null or trim(p_idempotency_key) = ''
       or p_idempotency_key ~ '[[:space:]]' then
        raise exception 'idempotency_key must be non-empty and contain no whitespace'
            using errcode = '22023';
    end if;
    v_key := trim(p_idempotency_key);

    select * into v_row
      from spawn_dispatch_idempotency
     where idempotency_key = v_key
     for update;
    if not found then
        return jsonb_build_object(
            'ok', false,
            'code', 'fence_not_found',
            'reason', format('dispatch fence %s not found', v_key)
        );
    end if;

    if v_row.state = 'outbound' then
        return jsonb_build_object(
            'ok', false,
            'code', 'outbound_already_dispatched',
            'reason', format('dispatch fence %s already dispatched outbound', v_row.idempotency_key)
        );
    end if;

    if v_row.state <> 'admitted' then
        return jsonb_build_object(
            'ok', false,
            'code', 'fence_not_active',
            'reason', format('dispatch fence %s is in state %s', v_row.idempotency_key, v_row.state)
        );
    end if;

    if trim(v_row.claim_token) = ''
       or v_row.claim_token is distinct from nullif(trim(coalesce(p_claim_token, '')), '') then
        return jsonb_build_object(
            'ok', false,
            'code', 'fence_claim_mismatch',
            'reason', format(
                'dispatch fence %s is held by another admitted attempt',
                v_row.idempotency_key
            )
        );
    end if;

    update spawn_dispatch_idempotency
       set state = 'outbound', updated_at_ms = v_now
     where idempotency_key = v_row.idempotency_key;

    return jsonb_build_object(
        'ok', true,
        'idempotency_key', v_row.idempotency_key,
        'state', 'outbound'
    );
end $$;

create or replace function spawn_dispatch_fence_cancel(
    p_idempotency_key text,
    p_claim_token text
)
returns jsonb language plpgsql as $$
declare
    v_now bigint := spawn_now_ms();
    v_key text;
    v_rows integer := 0;
begin
    perform spawn_lock_migrate_shared();
    if p_idempotency_key is null or trim(p_idempotency_key) = ''
       or p_idempotency_key ~ '[[:space:]]' then
        raise exception 'idempotency_key must be non-empty and contain no whitespace'
            using errcode = '22023';
    end if;
    v_key := trim(p_idempotency_key);

    -- Only the owning admitted attempt (non-empty token) can release its fence.
    update spawn_dispatch_idempotency
       set state = 'cancelled_before_outbound', updated_at_ms = v_now
     where idempotency_key = v_key
       and state = 'admitted'
       and trim(claim_token) <> ''
       and claim_token = nullif(trim(coalesce(p_claim_token, '')), '');
    get diagnostics v_rows = row_count;

    return jsonb_build_object(
        'cancelled', v_rows > 0,
        'idempotency_key', v_key
    );
end $$;

create or replace function spawn_dispatch_audit_record(
    p_entry_point text,
    p_decision text,
    p_reason_code text,
    p_reason_text text,
    p_mission_id bigint,
    p_task_id bigint,
    p_session_id text,
    p_execution_id text,
    p_principal text,
    p_engine text,
    p_model text,
    p_account_id text,
    p_billing_kind text,
    p_grant_id text,
    p_reservation_id text,
    p_max_spend_micro_usd bigint,
    p_effective_policy jsonb,
    p_evidence jsonb
) returns bigint language plpgsql as $$
declare
    v_id bigint;
begin
    perform spawn_lock_migrate_shared();
    insert into spawn_dispatch_audit (
        at_ms, entry_point, decision, reason_code, reason_text,
        mission_id, task_id, session_id, execution_id, principal,
        engine, model, account_id, billing_kind, grant_id,
        reservation_id, max_spend_micro_usd, effective_policy, evidence
    ) values (
        spawn_now_ms(), p_entry_point, p_decision, p_reason_code, coalesce(p_reason_text, ''),
        p_mission_id, p_task_id, p_session_id, p_execution_id, coalesce(p_principal, 'unknown'),
        coalesce(p_engine, ''), p_model, p_account_id, p_billing_kind, p_grant_id,
        p_reservation_id, p_max_spend_micro_usd,
        coalesce(p_effective_policy, '{}'::jsonb), coalesce(p_evidence, '{}'::jsonb)
    ) returning id into v_id;
    return v_id;
end $$;

create or replace function spawn_budget_reconcile()
returns jsonb language plpgsql as $$
declare
    v_now bigint;
    v_cand record;
    v_res spawn_budget_reservations%rowtype;
    v_settled integer := 0;
    v_timed_out integer := 0;
    v_terminal boolean;
    v_priced_count bigint;
    v_actual_micro bigint;
    v_next_created bigint;
    v_out jsonb;
begin
    perform spawn_lock_migrate_shared();
    if not exists (
        select 1 from spawn_budget_reservations
         where state in ('reserved', 'timed_out_unconfirmed')
    ) then
        return jsonb_build_object('settled', 0, 'timed_out', 0);
    end if;
    v_now := spawn_now_ms();
    for v_cand in
        select reservation_id, account_id
          from spawn_budget_reservations
         where state in ('reserved', 'timed_out_unconfirmed')
         order by created_at_ms asc, reservation_id asc
    loop
        perform 1 from spawn_budget_accounts where account_id = v_cand.account_id for update;
        select * into v_res
          from spawn_budget_reservations
         where reservation_id = v_cand.reservation_id
           and state in ('reserved', 'timed_out_unconfirmed')
         for update skip locked;
        if not found then
            continue;
        end if;
        v_terminal := false;
        v_priced_count := 0;
        v_actual_micro := 0;

        if v_res.execution_id is not null then
            select exists (
                       select 1 from spawn_remote_jobs j
                        where v_res.execution_id like 'exec_%'
                          and j.job_id = substr(v_res.execution_id, 6)
                          and j.state in ('completed', 'dead_letter', 'cancelled', 'fallback_local')
                   )
                   or exists (
                       select 1 from spawn_events e
                        where e.execution_id = v_res.execution_id
                          and e.event_name = 'execution.ended'
                   )
              into v_terminal;
            if v_terminal then
                select count(*) filter (where usd is not null),
                       coalesce(round(sum(coalesce(usd, 0)) * 1000000), 0)::bigint
                  into v_priced_count, v_actual_micro
                  from spawn_cost_messages
                 where execution_id = v_res.execution_id;
                if v_priced_count > 0 then
                    v_out := spawn_budget_settle(
                        v_res.reservation_id,
                        'reconcile:exec:' || v_res.execution_id,
                        v_actual_micro
                    );
                    if not coalesce((v_out ->> 'duplicate')::boolean, false) then
                        v_settled := v_settled + 1;
                    end if;
                    continue;
                elsif v_res.state = 'reserved' then
                    perform spawn_budget_timeout(v_res.reservation_id);
                    v_timed_out := v_timed_out + 1;
                    continue;
                end if;
            end if;
        elsif v_res.task_id is not null then
            select exists (
                       select 1 from mission_tasks t
                        where t.id = v_res.task_id
                          and t.state in ('reported', 'accepted', 'landed', 'cancelled')
                   )
              into v_terminal;
            if v_terminal then
                select min(r.created_at_ms) into v_next_created
                  from spawn_budget_reservations r
                 where r.task_id = v_res.task_id
                   and r.execution_id is null
                   and (r.created_at_ms, r.reservation_id) > (v_res.created_at_ms, v_res.reservation_id);
                select count(*) filter (where usd is not null),
                       coalesce(round(sum(coalesce(usd, 0)) * 1000000), 0)::bigint
                  into v_priced_count, v_actual_micro
                  from spawn_cost_messages
                 where task_id = v_res.task_id
                   and at_ms >= v_res.created_at_ms
                   and (v_next_created is null or at_ms < v_next_created);
                if v_priced_count > 0 then
                    v_out := spawn_budget_settle(
                        v_res.reservation_id,
                        'reconcile:task:' || v_res.task_id || ':' || v_res.reservation_id,
                        v_actual_micro
                    );
                    if not coalesce((v_out ->> 'duplicate')::boolean, false) then
                        v_settled := v_settled + 1;
                    end if;
                    continue;
                elsif v_res.state = 'reserved' and exists (
                    select 1 from mission_tasks t
                     where t.id = v_res.task_id
                       and t.state in ('accepted', 'landed', 'cancelled')
                ) then
                    perform spawn_budget_timeout(v_res.reservation_id);
                    v_timed_out := v_timed_out + 1;
                    continue;
                end if;
            end if;
        end if;

        if v_res.state = 'reserved' and v_res.expires_at_ms <= v_now then
            perform spawn_budget_timeout(v_res.reservation_id);
            v_timed_out := v_timed_out + 1;
        end if;
    end loop;

    return jsonb_build_object('settled', v_settled, 'timed_out', v_timed_out);
end $$;

do $$
declare
    v_login text;
    v_fn text;
    v_tbl text;
begin
    foreach v_fn in array array[
        'spawn_dispatch_policy_set(text, text, jsonb, text)',
        'spawn_dispatch_grant_issue(text, text, text, jsonb, jsonb, integer, bigint)',
        'spawn_dispatch_grant_revoke(text, text, text)',
        'spawn_budget_account_summary(text)',
        'spawn_budget_account_upsert(text, text, text, text, text, bigint, boolean, text)',
        'spawn_budget_reserve(text, text, text, bigint, bigint, text, text, bigint, bigint, bigint, bigint, bigint)',
        'spawn_budget_mark_outbound(text)',
        'spawn_budget_settle(text, text, bigint)',
        'spawn_budget_timeout(text)',
        'spawn_budget_late_debit(text, text, bigint)',
        'spawn_budget_cancel_before_outbound(text)',
        'spawn_budget_reconcile()',
        'spawn_dispatch_fence_claim(text, text, text, text, bigint, bigint, text)',
        'spawn_dispatch_fence_mark_outbound(text, text)',
        'spawn_dispatch_fence_cancel(text, text)',
        'spawn_dispatch_audit_record(text, text, text, text, bigint, bigint, text, text, text, text, text, text, text, text, text, bigint, jsonb, jsonb)'
    ] loop
        execute format('alter function %s set search_path = %I, pg_temp', v_fn, current_schema());
        execute format('revoke all on function %s from public', v_fn);
        foreach v_login in array array[
            'spawn_reader', 'spawn_supervisor', 'spawn_human', 'spawn_node_gateway'] loop
            execute format('revoke all on function %s from %I', v_fn, spawn_login_role(v_login));
        end loop;
    end loop;

    foreach v_tbl in array array[
        'spawn_dispatch_policies',
        'spawn_dispatch_grants',
        'spawn_budget_accounts',
        'spawn_budget_reservations',
        'spawn_budget_receipts',
        'spawn_dispatch_idempotency',
        'spawn_dispatch_audit'
    ] loop
        execute format('revoke all on table %I from public', v_tbl);
        foreach v_login in array array[
            'spawn_reader', 'spawn_supervisor', 'spawn_human', 'spawn_node_gateway'] loop
            execute format('revoke all on table %I from %I', v_tbl, spawn_login_role(v_login));
        end loop;
        execute format('grant select on table %I to %I', v_tbl, spawn_login_role('spawn_reader'));
    end loop;
end
$$;

-- ============================================================================ Follow-up ledger (issue #417, epic #426).
create sequence if not exists spawn_follow_ups_id_seq;

create table if not exists spawn_follow_ups (
    id              bigint primary key check (id > 0),
    session_id      text   not null,
    -- The blank test trims exactly the 25 Unicode White_Space code points Rust's `char::is_whitespace` reports.
    key             text   not null check (
                        octet_length(key) between 1 and 240
                    and btrim(key, E' \u0009\u000a\u000b\u000c\u000d\u0085\u00a0\u1680\u2000\u2001\u2002\u2003\u2004\u2005\u2006\u2007\u2008\u2009\u200a\u2028\u2029\u202f\u205f\u3000') <> ''
                    and key !~ '[[:cntrl:]]'),
    due_ms          bigint not null,
    note            text   not null check (
                        octet_length(note) between 1 and 1024
                    and btrim(note, E' \u0009\u000a\u000b\u000c\u000d\u0085\u00a0\u1680\u2000\u2001\u2002\u2003\u2004\u2005\u2006\u2007\u2008\u2009\u200a\u2028\u2029\u202f\u205f\u3000') <> ''
                    and note !~ '[[:cntrl:]]'),
    set_by          text   not null,
    set_at_ms       bigint not null,
    status          text   not null default 'open'
                           check (status in ('open', 'told', 'cancelled')),
    closed_at_ms    bigint,
    told_command_id bigint,
    unique (session_id, key),
    check (
        (status = 'open'      and closed_at_ms is null     and told_command_id is null)
     or (status = 'told'      and closed_at_ms is not null and told_command_id is not null and told_command_id > 0)
     or (status = 'cancelled' and closed_at_ms is not null and told_command_id is null)
    ));

-- The dispatcher's wake scan reads only open rows, in due order; the partial index keeps the closed history out of the hot path.
create index if not exists spawn_follow_ups_open on spawn_follow_ups (due_ms, id)
    where status = 'open';
revoke all on spawn_follow_ups from public;

-- Set (or idempotently re-return) a follow-up reminder.
create or replace function spawn_follow_up_set(p_session text, p_key text, p_due_ms bigint, p_note text
) returns bigint language plpgsql security definer as $$
declare
    v_caller text := spawn_mission_caller();
    v_now bigint;
    v_id bigint;
    v_existing_id bigint;
    v_existing_due bigint;
    v_existing_note text;
    v_existing_status text;
    v_open_count bigint;
begin
    perform spawn_lock_migrate_shared();
    perform pg_advisory_xact_lock(1399957402, 0);
    if v_caller is null then
        raise exception '% may not set follow-ups', session_user using errcode = '42501';
    end if;
    -- Scope first: the supervisor may touch only its own session, and this check precedes every lookup so no cross-session key can be.
    if v_caller = 'spawn_supervisor' and p_session <> 'session_supervisor' then
        raise exception 'the supervisor may set follow-ups only for session_supervisor' using errcode = '42501';
    end if;
    if p_due_ms is null then
        raise exception 'follow-up due time must be a non-null epoch millisecond' using errcode = '22023';
    end if;
    if p_session is null or octet_length(p_session) not between 1 and 256 or p_session !~ '^session_[A-Za-z0-9_-]+$' then
        raise exception 'follow-up session id must be session_ followed by 1..256 url-safe bytes' using errcode = '22023';
    end if;
    if p_key is null or octet_length(p_key) not between 1 and 240
       or btrim(p_key, E' \u0009\u000a\u000b\u000c\u000d\u0085\u00a0\u1680\u2000\u2001\u2002\u2003\u2004\u2005\u2006\u2007\u2008\u2009\u200a\u2028\u2029\u202f\u205f\u3000') = ''
       or p_key ~ '[[:cntrl:]]' then
        raise exception 'follow-up key must be 1..240 non-blank bytes without control characters' using errcode = '22023';
    end if;
    if p_note is null or octet_length(p_note) not between 1 and 1024
       or btrim(p_note, E' \u0009\u000a\u000b\u000c\u000d\u0085\u00a0\u1680\u2000\u2001\u2002\u2003\u2004\u2005\u2006\u2007\u2008\u2009\u200a\u2028\u2029\u202f\u205f\u3000') = ''
       or p_note ~ '[[:cntrl:]]' then
        raise exception 'follow-up note must be 1..1024 non-blank bytes without control characters' using errcode = '22023';
    end if;
    -- Idempotency identity before the lead window.
    select id, due_ms, note, status into v_existing_id, v_existing_due, v_existing_note, v_existing_status
      from spawn_follow_ups
     where session_id = p_session and key = p_key;
    if v_existing_id is not null then
        if v_existing_status in ('open', 'told') and v_existing_due = p_due_ms and v_existing_note = p_note then
            return v_existing_id;
        end if;
        if v_existing_status = 'cancelled' then
            raise exception 'a follow-up with the same session and key was already cancelled' using errcode = '23505';
        end if;
        raise exception 'a follow-up with the same session and key already exists with different fields'
            using errcode = '23505';
    end if;
    v_now := spawn_now_ms();
    -- Numeric arithmetic so an extreme bigint argument cannot overflow the subtraction before the window check rejects it.
    if (p_due_ms::numeric - v_now::numeric) not between 55000 and 7776000000 then
        raise exception 'follow-up due time must be within 55000..7776000000 ms ahead of the database clock (60 s minimum with a 5 s validation-to-commit grace)'
            using errcode = '22023';
    end if;
    -- One session holds at most 32 open reminders; closing one frees a slot.
    select count(*) into v_open_count
      from spawn_follow_ups
     where session_id = p_session and status = 'open';
    if v_open_count >= 32 then
        raise exception 'a session may hold at most 32 open follow-ups' using errcode = '23514';
    end if;
    v_id := nextval('spawn_follow_ups_id_seq');
    perform spawn_control_record(jsonb_build_object('type', 'follow_up.set', 'id', v_id, 'session_id', p_session, 'key', p_key,
        'due_ms', p_due_ms, 'note', p_note, 'set_by', spawn_task_cancel_by()));
    return v_id;
end $$;

-- Cancel an open reminder.
create or replace function spawn_follow_up_cancel(p_id bigint) returns void language plpgsql security definer as $$
declare
    v_caller text := spawn_mission_caller();
    v_session text;
    v_status text;
begin
    perform spawn_lock_migrate_shared();
    perform pg_advisory_xact_lock(1399957402, 0);
    if v_caller is null then
        raise exception '% may not cancel follow-ups', session_user using errcode = '42501';
    end if;
    select session_id, status into v_session, v_status
      from spawn_follow_ups
     where id = p_id;
    if v_session is null then
        raise exception 'follow-up % does not exist', p_id using errcode = 'P0002';
    end if;
    if v_caller = 'spawn_supervisor' and v_session <> 'session_supervisor' then
        raise exception 'the supervisor may cancel only session_supervisor follow-ups' using errcode = '42501';
    end if;
    if v_status = 'cancelled' then
        return;
    end if;
    if v_status = 'told' then
        raise exception 'a told follow-up cannot be cancelled' using errcode = '23514';
    end if;
    perform spawn_control_record(jsonb_build_object('type', 'follow_up.cancelled', 'id', p_id, 'by', spawn_task_cancel_by()));
end $$;

-- Mark a reminder told by the command that delivered it.
create or replace function spawn_follow_up_told(p_id bigint, p_command_id bigint)
returns void language plpgsql security definer as $$
declare
    v_caller text := spawn_mission_caller();
    v_status text;
    v_existing_command bigint;
begin
    perform spawn_lock_migrate_shared();
    perform pg_advisory_xact_lock(1399957402, 0);
    if v_caller is distinct from 'owner' then
        raise exception 'only the owner may mark a follow-up told' using errcode = '42501';
    end if;
    if p_command_id is null or p_command_id <= 0 then
        raise exception 'follow-up command id must be a positive bigint' using errcode = '22023';
    end if;
    select status, told_command_id into v_status, v_existing_command
      from spawn_follow_ups
     where id = p_id;
    if v_status is null then
        raise exception 'follow-up % does not exist', p_id using errcode = 'P0002';
    end if;
    if v_status = 'told' then
        if v_existing_command = p_command_id then
            return;
        end if;
        raise exception 'follow-up is already told with a different command' using errcode = '23505';
    end if;
    if v_status = 'cancelled' then
        raise exception 'a cancelled follow-up cannot be told' using errcode = '23514';
    end if;
    perform spawn_control_record(jsonb_build_object('type', 'follow_up.told', 'id', p_id, 'command_id', p_command_id));
end $$;

-- Every apply: pin each definer function's search path (a caller's temp schema must not shadow these tables/functions), take back the.
-- #379 Goal 3 (docs/design.md §13 "启动折叠"): per-session cold-start fold snapshots.
create table if not exists spawn_session_fold_snapshots (
    session_id    text primary key,
    fold_version  integer not null check (fold_version > 0),
    last_event_id bigint not null check (last_event_id >= 0),
    payload       bytea not null,
    updated_at_ms bigint not null);
revoke all on table spawn_session_fold_snapshots from public;

-- #620: the owner's triage of Home's attention items (`/api/home` `action_required` keys), server-authoritative so every page and every.
create table if not exists spawn_attention_triage (
    target   text   primary key check (length(target) between 1 and 512),
    state    text   not null check (state in ('settled', 'snoozed')),
    at_ms    bigint not null,
    until_ms bigint,
    check ((state = 'snoozed') = (until_ms is not null)));
revoke all on spawn_attention_triage from public;

-- Visual deliverables (screenshots, images, diagrams, report cards) served via `/api/deliverables`.
create table if not exists spawn_deliverable_media (
    sha256        text    primary key check (sha256 ~ '^[0-9a-f]{64}$'),
    mission_id    bigint  not null references mission_missions(id) on delete cascade,
    task_id       bigint  references mission_tasks(id) on delete set null,
    kind          text    not null check (kind in ('screenshot', 'image', 'diagram', 'video_poster', 'report_card')),
    title         text    not null check (length(btrim(title)) between 1 and 200),
    caption       text    not null default '' check (length(caption) <= 1000),
    rel_path      text    not null default '' check (length(rel_path) <= 500),
    mime          text    not null check (mime in ('image/png', 'image/jpeg', 'image/webp', 'image/gif', 'image/svg+xml')),
    bytes         bytea   not null check (octet_length(bytes) between 1 and 4194304),
    created_at_ms bigint  not null);
create index if not exists spawn_deliverable_media_mission
    on spawn_deliverable_media (mission_id, created_at_ms desc);
create index if not exists spawn_deliverable_media_task
    on spawn_deliverable_media (task_id, created_at_ms desc) where task_id is not null;
revoke all on spawn_deliverable_media from public;

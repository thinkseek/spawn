//! Lock-free schema fingerprint fast-path for [`crate::PostgresStore::migrate`].

use std::sync::OnceLock;

use postgres::{Client, GenericClient, Transaction};
use spawn_core::node_proto::codec::{sha256, sha256_hex};
use spawn_core::port::StoreError;

use crate::{
    PostgresStore, SchemaScope, SecretString, backend, db_logins_ready, parallel_map,
    quote_pg_ident, role_password,
};

const SCHEMA_STATE_DDL: &str = "create table if not exists spawn_schema_state (\
  id smallint primary key check (id = 1), fingerprint text not null, applied_at_ms bigint not null);\
  revoke all on table spawn_schema_state from public;\
  do $$ begin execute format('grant select on table spawn_schema_state to %I', \
  spawn_login_role('spawn_reader')); end $$;";

const CONCURRENT_INDEXES: [&str; 4] = [
    "spawn_events_node",
    "spawn_events_remote_execution",
    "spawn_events_dispatch_watermark",
    "spawn_events_control_record_task",
];

const PROBE_SQL: &str = "select current_schema()::text, \
  coalesce(to_regclass(format('%I.spawn_schema_state', current_schema())) is not null, false), \
  case when current_schema() is null then false else (select count(*) = cardinality($1::text[]) \
    from pg_index i join pg_class c on c.oid = i.indexrelid \
    join pg_namespace n on n.oid = c.relnamespace \
    where n.nspname = current_schema() and i.indisvalid and c.relname = any($1::text[])) end";

const SALTS_SQL: &str = "with db as (select current_database()::text as d) \
  select r.rolname::text, \
    substring(shobj_description(r.oid, 'pg_authid') from '^spawn login salt ([0-9a-f]{64})$'), \
    has_table_privilege('pg_catalog.pg_authid', 'SELECT') \
  from db cross join unnest($1::text[]) with ordinality as u(base, ord) \
  join pg_roles r on r.rolname = case \
    when d ~ '^[a-z0-9_]+$' and length(u.base) + 1 + length(d) <= 63 then u.base || '_' || d \
    else left(u.base || '_' || regexp_replace(lower(d), '[^a-z0-9_]+', '_', 'g'), 54) \
         || '_' || left(md5(d), 8) end order by u.ord";

/// Deterministic SHA-256 over all static SQL, index, and login config applied by `migrate_locked`.
pub(crate) fn sql_fingerprint() -> &'static str {
    static FP: OnceLock<String> = OnceLock::new();
    FP.get_or_init(|| {
        let mut buf = Vec::with_capacity(512);
        let mut add = |data: &[u8]| buf.extend_from_slice(&sha256(data));
        add(b"spawn-schema-fp-v1");
        add(crate::SCHEMA.as_bytes());
        add(crate::ADMISSION_SCHEMA.as_bytes());
        add(SCHEMA_STATE_DDL.as_bytes());
        for s in CONCURRENT_INDEXES.iter().chain(&crate::LOGINS) {
            add(s.as_bytes());
        }
        for (k, v) in crate::remote_jobs::GATEWAY_TIMEOUTS {
            add(k.as_bytes());
            add(v.as_bytes());
        }
        sha256_hex(&buf)
    })
}

/// Ensure `spawn_schema_state` and its reader grant exist inside a migration transaction.
pub(crate) fn ensure_table(tx: &mut Transaction<'_>) -> Result<(), postgres::Error> {
    tx.batch_execute(SCHEMA_STATE_DDL)
}

/// Record the applied schema + login commitment fingerprint inside the migration transaction.
pub(crate) fn record(
    tx: &mut Transaction<'_>,
    password: &SecretString,
) -> Result<(), postgres::Error> {
    ensure_table(tx)?;
    if let Some(fp) = expected_fingerprint(tx, password.expose_secret())? {
        tx.execute(
            "insert into spawn_schema_state (id, fingerprint, applied_at_ms) \
             values (1, $1, spawn_now_ms()) on conflict (id) do update \
             set fingerprint = excluded.fingerprint, applied_at_ms = excluded.applied_at_ms",
            &[&fp],
        )?;
    }
    Ok(())
}

/// Double-checked migration execution inside the migration lock.
pub(crate) fn migrate_if_stale(store: &PostgresStore, db: &mut Client) -> Result<(), StoreError> {
    if is_current(store.schema_scope(), db, &store.password)? {
        return Ok(());
    }
    store.migrate_schema(db)?;
    PostgresStore::node_index(db)?;
    PostgresStore::remote_execution_index(db)?;
    PostgresStore::dispatch_watermark_index(db)?;
    PostgresStore::control_record_task_index(db)
}

/// Fail-closed, read-only check proving schema, indexes, and logins match with zero locks or DDL.
pub(crate) fn is_current(
    scope: &SchemaScope,
    client: &mut Client,
    password: &SecretString,
) -> Result<bool, StoreError> {
    if !matches!(scope, SchemaScope::Default) {
        return Ok(false);
    }
    let r = client
        .query_one(PROBE_SQL, &[&&CONCURRENT_INDEXES[..]])
        .map_err(|e| backend(&e))?;
    let Some(schema) = r
        .get::<_, Option<String>>(0)
        .filter(|_| r.get::<_, bool>(1) && r.get::<_, bool>(2))
    else {
        return Ok(false);
    };
    let owner_pw = password.expose_secret();
    if !db_logins_ready(client, !owner_pw.is_empty())? {
        return Ok(false);
    }
    let sql = format!(
        "select fingerprint from {}.spawn_schema_state where id = 1",
        quote_pg_ident(&schema)
    );
    let stored: String = match client.query_opt(&sql, &[]) {
        Ok(Some(row)) => row.get(0),
        Ok(None) => return Ok(false),
        Err(e)
            if e.as_db_error()
                .is_some_and(|d| *d.code() == postgres::error::SqlState::UNDEFINED_TABLE) =>
        {
            return Ok(false);
        }
        Err(e) => return Err(backend(&e)),
    };
    let expected = expected_fingerprint(client, owner_pw).map_err(|e| backend(&e))?;
    Ok(expected.is_some_and(|fp| stored == fp))
}

fn expected_fingerprint(
    client: &mut impl GenericClient,
    owner_pw: &str,
) -> Result<Option<String>, postgres::Error> {
    if owner_pw.is_empty() {
        return Ok(Some(format!("{}:nologin", sql_fingerprint())));
    }
    let rows = client.query(SALTS_SQL, &[&&crate::LOGINS[..]])?;
    let can_authid = rows.first().is_some_and(|r| r.get::<_, bool>(2));
    let Some(pairs): Option<Vec<(String, String)>> = (rows.len() == crate::LOGINS.len())
        .then(|| {
            rows.into_iter()
                .map(|r| Some((r.get(0), r.get::<_, Option<String>>(1)?)))
                .collect()
        })
        .flatten()
    else {
        return Ok(None);
    };
    let derived = parallel_map(pairs, |(role, salt)| {
        let pw = role_password(owner_pw, &salt, &role);
        (role, pw)
    });
    let mut buf = Vec::with_capacity(512);
    buf.extend_from_slice(b"spawn-login-commit-v1\0");
    let mut push = |a: &str, b: &str| {
        buf.extend_from_slice(a.as_bytes());
        buf.push(0);
        buf.extend_from_slice(b.as_bytes());
        buf.push(0);
    };
    for (role, pw) in &derived {
        push(role, pw.expose_secret());
    }
    if can_authid {
        let names: Vec<&str> = derived.iter().map(|(n, _)| n.as_str()).collect();
        for row in client.query(
            "select rolname::text, coalesce(rolpassword, '') from pg_catalog.pg_authid \
             where rolname = any($1::text[]) order by rolname",
            &[&names],
        )? {
            push(&row.get::<_, String>(0), &row.get::<_, String>(1));
        }
    }
    let commit = sha256_hex(&buf);
    buf.fill(0);
    std::hint::black_box(buf.as_slice());
    Ok(Some(format!("{}:login:{commit}", sql_fingerprint())))
}

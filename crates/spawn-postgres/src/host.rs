//! Host-level control records (`host.*`, `backup.*`) and PostgreSQL connection identity helpers.

use serde_json::Value;
use spawn_core::port::StoreError;

use crate::PostgresStore;

macro_rules! ctrl_type {
    ($ty:literal) => {
        concat!(
            "e.session_id = 'session_control' and e.event_name = 'control.recorded' \
             and e.kind -> 'detail' -> 'record' ->> 'type' = '",
            $ty,
            "'"
        )
    };
}

macro_rules! latest_by_key {
    ($ty:literal, $key:literal) => {
        concat!(
            "select coalesce(jsonb_agg(d.record order by d.record ->> '",
            $key,
            "'), '[]'::jsonb) from ( \
               select distinct on (e.kind -> 'detail' -> 'record' ->> '",
            $key,
            "') (e.kind -> 'detail' -> 'record') \
                 || jsonb_build_object('event_id', e.id, 'at_ms', e.recorded_at_ms) as record \
                 from spawn_events e where ",
            ctrl_type!($ty),
            " order by e.kind -> 'detail' -> 'record' ->> '",
            $key,
            "', e.session_seq desc) d"
        )
    };
}

macro_rules! schemas_count_sql {
    () => {
        "(select count(*) from pg_namespace n \
          where n.nspname not like 'pg\\_%' and n.nspname not in ('information_schema', 'public'))"
    };
}

pub(crate) const HOST_DISK: &str = latest_by_key!("host.disk", "path");
pub(crate) const HOST_JUDGE: &str = latest_by_key!("host.judge", "judge");
pub(crate) const HOST_ENVELOPE: &str = concat!(
    "select coalesce((select (e.kind -> 'detail' -> 'record') \
        || jsonb_build_object('event_id', e.id, 'at_ms', e.recorded_at_ms) \
        from spawn_events e where ",
    ctrl_type!("host.envelope"),
    " order by e.session_seq desc limit 1), 'null'::jsonb)"
);
pub(crate) const ADMISSION_OPEN_WAIT: &str = "select r.at_ms \
    from (select e.recorded_at_ms as at_ms, e.kind -> 'detail' -> 'record' as rec \
            from spawn_events e \
           where e.session_id = 'session_control' and e.event_name = 'control.recorded' \
             and e.kind -> 'detail' -> 'record' ->> 'type' in ('admission.waiting', 'admission.admitted') \
             and e.kind -> 'detail' -> 'record' ->> 'kind' = $1 \
             and e.kind -> 'detail' -> 'record' ->> $2 = $3 \
           order by e.session_seq desc limit 1) r \
   where r.rec ->> 'type' = 'admission.waiting'";
pub(crate) const TASK_GATED_COUNT: &str = "select count(*)::bigint from mission_task_stage_facts where task_id = $1 and event_type = 'task.gated'";
pub(crate) const ADMISSION_OPEN_WAITS: &str = "select coalesce(jsonb_agg(jsonb_build_object(\
    'agent_id', r.rec ->> 'agent_id', 'session_id', r.rec ->> 'session_id', \
    'command_id', (r.rec ->> 'command_id')::bigint, 'envelope_bytes', (r.rec ->> 'envelope_bytes')::bigint, \
    'measure', r.rec ->> 'measure', 'measured_bytes', (r.rec ->> 'measured_bytes')::bigint, \
    'threshold_bytes', (r.rec ->> 'threshold_bytes')::bigint, 'at_ms', r.at_ms) order by r.at_ms), '[]'::jsonb) \
    from (select distinct on (e.kind -> 'detail' -> 'record' ->> 'agent_id') \
            e.recorded_at_ms as at_ms, e.kind -> 'detail' -> 'record' as rec \
            from spawn_events e \
           where e.session_id = 'session_control' and e.event_name = 'control.recorded' \
             and e.kind -> 'detail' -> 'record' ->> 'type' in ('admission.waiting', 'admission.admitted') \
             and e.kind -> 'detail' -> 'record' ->> 'kind' = 'execution' \
           order by e.kind -> 'detail' -> 'record' ->> 'agent_id', e.session_seq desc) r \
   where r.rec ->> 'type' = 'admission.waiting'";

pub(crate) const HOST_STORAGE: &str = concat!(
    "with samples as ( \
       select e.recorded_at_ms, e.id, \
              (e.kind -> 'detail' -> 'record') - 'type' || jsonb_build_object('at_ms', e.recorded_at_ms) as sample \
         from spawn_events e where ",
    ctrl_type!("host.storage"),
    ") \
     select jsonb_build_object( \
       'oldest', (select s.sample from samples s where s.recorded_at_ms >= $1 order by s.recorded_at_ms, s.id limit 1), \
       'carrying', (select jsonb_object_agg(f.field, ( \
                      select s.sample from samples s \
                       where s.recorded_at_ms >= $1 and jsonb_typeof(s.sample -> f.field) = 'number' \
                       order by s.recorded_at_ms, s.id limit 1)) \
                      from unnest(array['archive_bytes', 'projects_bytes', 'database_bytes', 'session_backup_bytes']) f(field)), \
       'before', (select s.sample from samples s where s.recorded_at_ms <= $2 order by s.recorded_at_ms desc, s.id desc limit 1))"
);

pub(crate) const HOST_CORE_LINES: &str = concat!(
    "select coalesce(jsonb_agg(jsonb_build_object('at_ms', s.recorded_at_ms, 'values', s.vals) \
                               order by s.recorded_at_ms, s.id), '[]'::jsonb) \
       from (select e.recorded_at_ms, e.id, e.kind -> 'detail' -> 'record' -> 'values' as vals \
               from spawn_events e where ",
    ctrl_type!("host.core_lines"),
    " and e.recorded_at_ms >= $1) s"
);

pub(crate) const FIRST_CORE_LINES_VALUE: &str = concat!(
    "select coalesce(to_jsonb(( \
       select e.recorded_at_ms from spawn_events e where ",
    ctrl_type!("host.core_lines"),
    " and jsonb_typeof(e.kind -> 'detail' -> 'record' -> 'values' -> $1::text) = 'number' \
       order by e.recorded_at_ms limit 1)), 'null'::jsonb)"
);

pub(crate) const HOST_STORAGE_BYTES: &str = concat!(
    "with readings as not materialized ( \
       select e.session_seq as seq, e.recorded_at_ms as at_ms, e.kind -> 'detail' -> 'record' -> 'sources' as sources \
         from spawn_events e where ",
    ctrl_type!("host.storage_bytes"),
    "), newest as (select * from readings order by seq desc limit 1), \
     older as (select r.* from readings r, newest n where r.at_ms <= n.at_ms - 86400000 order by r.seq desc limit 1) \
     select jsonb_build_object( \
       'now_ms', (floor(extract(epoch from clock_timestamp()) * 1000))::bigint, \
       'newest', (select jsonb_build_object('at_ms', n.at_ms, 'sources', n.sources) from newest n), \
       'older', (select jsonb_build_object('at_ms', o.at_ms, 'sources', o.sources) from older o), \
       'landings', (select count(*) from spawn_events e, newest n, older o \
                     where e.session_id = 'session_control' and e.event_name = 'control.recorded' \
                       and e.kind -> 'detail' -> 'record' ->> 'type' in ('task.landed', 'source.moved', 'deploy.finished') \
                       and e.session_seq > o.seq and e.session_seq <= n.seq \
                       and (e.kind -> 'detail' -> 'record' ->> 'type' = 'task.landed' \
                            or e.kind -> 'detail' -> 'record' ->> 'type' = 'source.moved' \
                               and jsonb_typeof(e.kind -> 'detail' -> 'record' -> 'request') is distinct from 'null' \
                               and e.kind -> 'detail' -> 'record' ? 'request')))"
);

pub(crate) const DATABASE_SIZE: &str = concat!(
    "select jsonb_build_object( \
       'name', current_database(), \
       'bytes', pg_database_size(current_database()), \
       'schemas', ",
    schemas_count_sql!(),
    ", 'log_bytes', (select coalesce(sum(pg_column_size(e.kind)), 0)::bigint from spawn_events e), \
       'tables', coalesce(( \
         select jsonb_agg(jsonb_build_object('name', t.relname, 'bytes', t.bytes) order by t.bytes desc, t.relname) \
           from (select c.relname, pg_total_relation_size(c.oid) as bytes \
                   from pg_class c join pg_namespace n on n.oid = c.relnamespace \
                  where c.relkind in ('r', 'p') and n.nspname = current_schema() \
                  order by pg_total_relation_size(c.oid) desc, c.relname limit 5) t), '[]'::jsonb))"
);

const TEST_DATABASE_SIZE: &str = concat!(
    "select jsonb_build_object( \
       'name', current_database(), \
       'bytes', pg_database_size(current_database()), \
       'schemas', ",
    schemas_count_sql!(),
    ")"
);

const TEST_SCHEMAS: &str = "select coalesce(jsonb_agg(jsonb_build_object('name', n.nspname, 'comment', obj_description(n.oid, 'pg_namespace'), 'held', exists (select 1 from pg_stat_activity a where a.application_name = n.nspname::text)) order by n.nspname), '[]'::jsonb) \
 from pg_namespace n where n.nspname not like 'pg\\_%' and n.nspname not in ('information_schema', 'public')";

pub(crate) const BACKUP_RECORDS: &str = "select coalesce(jsonb_agg(jsonb_build_object('event_id', x.id, 'at_ms', x.recorded_at_ms, 'record', x.record) order by x.id), '[]'::jsonb) \
 from (select e.id, e.recorded_at_ms, e.kind -> 'detail' -> 'record' as record from spawn_events e where e.session_id = 'session_control' and e.event_name = 'control.recorded' and e.kind -> 'detail' -> 'record' ->> 'type' = $1 and e.recorded_at_ms >= $2 order by e.id limit $3) x";

macro_rules! newest_backup_sub {
    ($ty:literal) => {
        concat!("(select jsonb_build_object('at_ms', x.recorded_at_ms, 'key', x.record -> 'keys' ->> 0, 'bytes', x.record -> 'bytes') from (select e.recorded_at_ms, e.kind -> 'detail' -> 'record' as record from spawn_events e where ", ctrl_type!($ty), " order by e.id desc limit 1) x)")
    };
}

pub(crate) const NEWEST_BACKUPS: &str = concat!(
    "select jsonb_build_object('dump', ",
    newest_backup_sub!("backup.dumped"),
    ", 'bundle', ",
    newest_backup_sub!("backup.bundled"),
    ")"
);

pub(crate) const NEWEST_PASSED: &str = "select e.recorded_at_ms from spawn_events e where e.session_id = 'session_control' and e.event_name = 'control.recorded' and e.kind -> 'detail' -> 'record' ->> 'type' = $1 and e.kind -> 'detail' -> 'record' -> 'ok' = 'true'::jsonb order by e.recorded_at_ms desc, e.id desc limit 1";

pub(crate) const DRILL_OF_TYPE: &str = concat!(
    "with newest as (select e.recorded_at_ms as at_ms, e.kind -> 'detail' -> 'record' as record from spawn_events e where e.session_id = 'session_control' and e.event_name = 'control.recorded' and e.kind -> 'detail' -> 'record' ->> 'type' = $1 order by e.recorded_at_ms desc, e.id desc limit 1) \
     select jsonb_build_object('at_ms', n.at_ms, 'record', n.record, 'passed_at_ms', case when n.record -> 'ok' = 'true'::jsonb then n.at_ms else (",
    "select e.recorded_at_ms from spawn_events e where e.session_id = 'session_control' and e.event_name = 'control.recorded' and e.kind -> 'detail' -> 'record' ->> 'type' = $1 and e.kind -> 'detail' -> 'record' -> 'ok' = 'true'::jsonb order by e.recorded_at_ms desc, e.id desc limit 1",
    ") end) from newest n"
);

pub(crate) const SOURCES: &str = "select coalesce(jsonb_agg(distinct s.source order by s.source), '[]'::jsonb) from mission_missions m cross join lateral jsonb_array_elements_text(coalesce(m.sources, '[]'::jsonb)) s(source)";

const TEST_DATABASE_LIMIT: std::time::Duration = std::time::Duration::from_secs(5);

fn test_database_read(
    url: &str,
    statement: &str,
    passfile: Option<&std::path::Path>,
) -> Result<Value, StoreError> {
    let mut config = crate::passfile::config(url, passfile).map_err(|error| match error {
        crate::passfile::PassfileConfigError::InvalidUrl(_) => {
            StoreError::Backend("the URL is not a postgres URL".to_string())
        }
        crate::passfile::PassfileConfigError::PassfileRead { .. } => {
            StoreError::Backend(error.to_string())
        }
    })?;
    let limit = format!("-c statement_timeout={}", TEST_DATABASE_LIMIT.as_millis());
    let options = match config.get_options() {
        Some(options) if !options.trim().is_empty() => format!("{options} {limit}"),
        _ => limit,
    };
    config
        .options(&options)
        .connect_timeout(TEST_DATABASE_LIMIT);
    let mut client = config
        .connect(postgres::NoTls)
        .map_err(|error| crate::backend(&error))?;
    client
        .query_one(statement, &[])
        .map_err(|error| crate::backend(&error))?
        .try_get(0)
        .map_err(|error| crate::backend(&error))
}

/// Name, byte size, and non-system schema count of the test database at `url`.
pub fn test_database_size_with_passfile(
    url: &str,
    passfile: Option<&std::path::Path>,
) -> Result<Value, StoreError> {
    test_database_read(url, TEST_DATABASE_SIZE, passfile)
}

/// Non-system schemas of the test database at `url` as `[{name, comment, held}]`.
pub fn test_schemas_with_passfile(
    url: &str,
    passfile: Option<&std::path::Path>,
) -> Result<Value, StoreError> {
    test_database_read(url, TEST_SCHEMAS, passfile)
}

/// Explicit fallback defaults corresponding to libpq's `PGPORT`, `PGUSER`, and `PGDATABASE`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LibpqDefaults {
    /// Fallback port when omitted from the connection URL (defaults to `5432`).
    pub port: Option<u16>,
    /// Fallback user name when omitted from the connection URL.
    pub user: Option<String>,
    /// Fallback database name when omitted from the connection URL (falls back to `user`).
    pub database: Option<String>,
}

fn is_loopback_ip(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => v4.is_loopback(),
        std::net::IpAddr::V6(v6) => {
            v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
        }
    }
}

fn strip_brackets(raw: &str) -> Result<&str, &'static str> {
    let trimmed = raw.trim();
    let bare = trimmed
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(trimmed)
        .trim();
    if bare.is_empty() {
        return Err("names an empty host");
    }
    if bare.chars().any(char::is_whitespace) || bare.contains(['[', ']']) {
        return Err("malformed remote host");
    }
    Ok(bare)
}

/// Validated non-empty, non-loopback PostgreSQL remote host name or IP address.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RemoteHost(String);

impl RemoteHost {
    /// Parse and normalize a remote PostgreSQL TCP host name or IP address.
    pub fn parse(raw: &str) -> Result<Self, String> {
        let bare = strip_brackets(raw)?;
        if bare.starts_with('/') {
            return Err("unix socket path is local, not a remote host".to_string());
        }
        if bare.eq_ignore_ascii_case("localhost") {
            return Err("localhost is local, not a remote host".to_string());
        }
        if let Ok(ip) = bare.parse::<std::net::IpAddr>() {
            if is_loopback_ip(ip) {
                return Err("loopback address is local, not a remote host".to_string());
            }
            return Ok(Self(ip.to_string()));
        }
        Ok(Self(bare.to_ascii_lowercase()))
    }

    /// Borrow the normalized remote host string.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for RemoteHost {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// Whether a PostgreSQL server is local to this host or at a remote address.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum HostLocality {
    /// Unix socket, `localhost`, or loopback IP.
    Local,
    /// Validated non-loopback remote host name or IP.
    Remote(RemoteHost),
}

impl HostLocality {
    /// Whether this server is local to this host.
    #[must_use]
    pub const fn is_local(&self) -> bool {
        matches!(self, Self::Local)
    }

    /// Normalized remote host string, or `None` when local.
    #[must_use]
    pub fn remote_host(&self) -> Option<&str> {
        match self {
            Self::Local => None,
            Self::Remote(host) => Some(host.as_str()),
        }
    }
}

/// Resolved PostgreSQL database identity after libpq defaults.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DatabaseIdentity {
    /// Server locality.
    pub locality: HostLocality,
    /// Port number.
    pub port: u16,
    /// Target database name.
    pub database: String,
}

impl DatabaseIdentity {
    /// Whether this server is local to this host.
    #[must_use]
    pub const fn is_local(&self) -> bool {
        self.locality.is_local()
    }
}

/// Resolve [`DatabaseIdentity`] using caller-supplied [`LibpqDefaults`] without leaking the URL.
pub fn database_identity_with_defaults(
    url: &str,
    defaults: &LibpqDefaults,
) -> Result<DatabaseIdentity, String> {
    let config: postgres::Config = url
        .trim()
        .parse()
        .map_err(|_: postgres::Error| "not a postgres URL".to_string())?;
    let (hosts, hostaddrs) = (config.get_hosts(), config.get_hostaddrs());
    if hosts.len() > 1 || hostaddrs.len() > 1 {
        return Err("names more than one host".to_string());
    }
    let locality = if let Some(&ip) = hostaddrs.first() {
        if is_loopback_ip(ip) {
            HostLocality::Local
        } else {
            HostLocality::Remote(RemoteHost::parse(&ip.to_string())?)
        }
    } else {
        match hosts.first() {
            None | Some(postgres::config::Host::Unix(_)) => HostLocality::Local,
            Some(postgres::config::Host::Tcp(name)) => {
                let bare = strip_brackets(name)?;
                let loopback = bare.eq_ignore_ascii_case("localhost")
                    || bare.parse::<std::net::IpAddr>().is_ok_and(is_loopback_ip);
                if loopback {
                    HostLocality::Local
                } else {
                    HostLocality::Remote(RemoteHost::parse(bare)?)
                }
            }
        }
    };
    let ports = config.get_ports();
    if ports.len() > 1 {
        return Err("names more than one port".to_string());
    }
    let port = ports.first().copied().or(defaults.port).unwrap_or(5432);
    let user = config
        .get_user()
        .map(str::to_string)
        .or_else(|| defaults.user.clone())
        .unwrap_or_default();
    let database = config
        .get_dbname()
        .map(str::to_string)
        .or_else(|| defaults.database.clone())
        .unwrap_or(user);
    Ok(DatabaseIdentity {
        locality,
        port,
        database,
    })
}

impl PostgresStore {
    pg_methods! {
        /// `host.storage` samples needed for storage growth figures.
        pub fn host_storage(&self, since_ms: i64, before_ms: i64) -> Result<Value, StoreError> {
            query_json(HOST_STORAGE, &since_ms, &before_ms)
        }
        /// `host.core_lines` samples at or after `since_ms`.
        pub fn host_core_lines(&self, since_ms: i64) -> Result<Value, StoreError> {
            query_json(HOST_CORE_LINES, &since_ms)
        }
        /// Latest `host.storage_bytes` readings and clock.
        pub fn host_storage_bytes(&self) -> Result<Value, StoreError> { query_json(HOST_STORAGE_BYTES) }
        /// Database size, schema count, event log bytes, and top five tables.
        pub fn database_size(&self) -> Result<Value, StoreError> { query_json(DATABASE_SIZE) }
        /// Record a masked `host.*` fact through `spawn_host_record`.
        pub fn host_record(&self, record: &Value) -> Result<i64, StoreError> {
            query_scalar("select spawn_host_record($1)", &crate::control_mask::masked(record))
        }
        /// Latest `host.disk` record per path.
        pub fn host_disk(&self) -> Result<Value, StoreError> { query_json(HOST_DISK) }
        /// Latest `host.envelope` record, or JSON `null` if none exists.
        pub fn host_envelope(&self) -> Result<Value, StoreError> { query_json(HOST_ENVELOPE) }
        /// Timestamp (`at_ms`) of an open `admission.waiting` record for `(kind, subject_key = subject_id)`, if un-admitted.
        pub fn admission_open_wait(&self, kind: &str, subject_key: &str, subject_id: i64) -> Result<Option<i64>, StoreError> {
            query_opt_scalar(ADMISSION_OPEN_WAIT, &kind, &subject_key, &subject_id.to_string())
        }
        /// Number of `task.gated` records recorded for `task_id`.
        pub fn task_gated_count(&self, task_id: i64) -> Result<i64, StoreError> {
            query_scalar(TASK_GATED_COUNT, &task_id)
        }
        /// Currently open `admission.waiting` records for execution starts.
        pub fn admission_open_waits(&self) -> Result<Value, StoreError> {
            query_json(ADMISSION_OPEN_WAITS)
        }
        /// Latest `host.judge` record per judge.
        pub fn host_judge(&self) -> Result<Value, StoreError> { query_json(HOST_JUDGE) }
        /// Record a masked `backup.*` fact through `spawn_backup_record`.
        pub fn backup_record(&self, record: &Value) -> Result<i64, StoreError> {
            query_scalar("select spawn_backup_record($1)", &crate::control_mask::masked(record))
        }
        /// Records of one `backup.*` type at or after `since_ms`.
        pub fn backup_records(&self, kind: &str, since_ms: i64, limit: i64) -> Result<Value, StoreError> {
            query_json(BACKUP_RECORDS, &kind, &since_ms, &limit)
        }
        /// Newest `backup.dumped` and `backup.bundled` records.
        pub fn newest_backups(&self) -> Result<Value, StoreError> { query_json(NEWEST_BACKUPS) }
        /// Timestamp of the newest passing (`ok = true`) control record of type `kind`.
        pub fn newest_passed_record(&self, kind: &str) -> Result<Option<i64>, StoreError> {
            query_opt_scalar(NEWEST_PASSED, &kind)
        }
        /// Newest control record of type `kind` and its last pass timestamp.
        pub fn drill_of_type(&self, kind: &str) -> Result<Option<Value>, StoreError> {
            query_opt_scalar(DRILL_OF_TYPE, &kind)
        }
        /// Every distinct mission source, sorted.
        pub fn mission_sources(&self) -> Result<Value, StoreError> { query_json(SOURCES) }
    }

    /// Timestamp of the first `host.core_lines` sample carrying numeric `key`.
    pub fn first_core_lines_value(&self, key: &str) -> Result<Option<i64>, StoreError> {
        Ok(self.query_json(FIRST_CORE_LINES_VALUE, &[&key])?.as_i64())
    }
}

#[cfg(test)]
mod tests {
    use super::{HostLocality, LibpqDefaults, RemoteHost, database_identity_with_defaults};

    #[test]
    fn database_identity_uses_explicit_defaults_without_reading_env() {
        let def = LibpqDefaults::default();
        let bare = database_identity_with_defaults("postgres:///spawn_test", &def).expect("parse");
        assert!(bare.is_local() && bare.locality == HostLocality::Local);
        assert_eq!(bare.locality.remote_host(), None);
        assert_eq!((bare.port, bare.database.as_str()), (5432, "spawn_test"));

        let with_defaults = database_identity_with_defaults(
            "host=127.0.0.1",
            &LibpqDefaults {
                port: Some(65432),
                user: Some("alice".into()),
                database: None,
            },
        )
        .expect("parse with defaults");
        assert!(with_defaults.is_local() && with_defaults.locality == HostLocality::Local);
        assert_eq!(
            (with_defaults.port, with_defaults.database.as_str()),
            (65432, "alice")
        );

        let explicit_db = database_identity_with_defaults(
            "host=DB.EXAMPLE.COM",
            &LibpqDefaults {
                port: Some(5433),
                user: Some("alice".into()),
                database: Some("custom_db".into()),
            },
        )
        .expect("parse explicit db");
        assert!(!explicit_db.is_local());
        assert_eq!(
            explicit_db.locality,
            HostLocality::Remote(RemoteHost::parse("db.example.com").expect("remote"))
        );
        assert_eq!(explicit_db.locality.remote_host(), Some("db.example.com"));
        assert_eq!(
            (explicit_db.port, explicit_db.database.as_str()),
            (5433, "custom_db")
        );

        let uri_defaults = database_identity_with_defaults(
            "postgres://bob@127.0.0.1",
            &LibpqDefaults {
                port: Some(65432),
                user: Some("alice".into()),
                database: Some("custom_db".into()),
            },
        )
        .expect("parse uri");
        assert!(uri_defaults.is_local() && uri_defaults.locality == HostLocality::Local);
        assert_eq!(
            (uri_defaults.port, uri_defaults.database.as_str()),
            (5432, "custom_db")
        );

        for url in [
            "postgres://bob@[::1]/spawn_test",
            "postgres://bob@127.0.0.2/spawn_test",
            "host=/var/run/postgresql dbname=spawn_test",
        ] {
            let id = database_identity_with_defaults(url, &def).expect(url);
            assert!(id.is_local() && id.locality == HostLocality::Local, "{url}");
        }

        let empty_host =
            database_identity_with_defaults("postgres://user:secret_pw@[]/spawn_test", &def)
                .expect_err("empty bracket host must be refused");
        assert!(empty_host.contains("empty host") && !empty_host.contains("secret_pw"));
    }

    #[test]
    fn hostaddr_precedence_and_remote_host_validation_match_driver() {
        let def = LibpqDefaults::default();
        let remote_addr_with_local_host = database_identity_with_defaults(
            "postgres://u:secret_pw@127.0.0.1/spawn_test?hostaddr=203.0.113.10",
            &def,
        )
        .expect("parses hostaddr override");
        assert!(!remote_addr_with_local_host.is_local());
        assert_eq!(
            remote_addr_with_local_host.locality.remote_host(),
            Some("203.0.113.10")
        );
        for equiv in [
            "postgres://u@%2Fvar%2Frun%2Fpostgresql/spawn_test?hostaddr=203.0.113.10",
            "postgres://u@203.0.113.10/spawn_test",
        ] {
            assert_eq!(
                database_identity_with_defaults(equiv, &def).expect(equiv),
                remote_addr_with_local_host
            );
        }
        for local_url in [
            "host=db.example.com hostaddr=127.0.0.1 dbname=spawn_test",
            "postgres://u@[::ffff:127.0.0.1]/spawn_test",
        ] {
            assert!(
                database_identity_with_defaults(local_url, &def)
                    .expect(local_url)
                    .is_local()
            );
        }
        let v6_long =
            database_identity_with_defaults("postgres://u@[2001:0db8::1]/spawn_test", &def)
                .expect("v6");
        let v6_addr =
            database_identity_with_defaults("hostaddr=2001:db8::1 dbname=spawn_test", &def)
                .expect("v6 hostaddr");
        assert_eq!(v6_long, v6_addr);
        assert_eq!(v6_long.locality.remote_host(), Some("2001:db8::1"));

        let multi_addr = database_identity_with_defaults(
            "host=a,b hostaddr=127.0.0.1,127.0.0.2 dbname=spawn",
            &def,
        )
        .expect_err("multiple hostaddrs must fail");
        assert!(multi_addr.contains("more than one host"), "{multi_addr}");

        for bad_remote in [
            "",
            "   ",
            "localhost",
            "LOCALHOST",
            "127.0.0.1",
            "127.0.1.9",
            "::1",
            "[::1]",
            "::ffff:127.0.0.1",
            "/var/run/postgresql",
            "bad host",
        ] {
            assert!(RemoteHost::parse(bad_remote).is_err(), "{bad_remote:?}");
        }
        assert_eq!(
            RemoteHost::parse("2001:0DB8::1").expect("valid").as_str(),
            "2001:db8::1"
        );
    }
}

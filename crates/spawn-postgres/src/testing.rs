//! Per-test PostgreSQL schema and database guards with bounded cleanup.

use crate::{ConnectOptions, PostgresStore};

/// Test database URL from `SPAWN_TEST_DATABASE_URL` (panics if unset).
#[must_use]
#[allow(clippy::disallowed_methods)]
pub fn url() -> String {
    std::env::var(TEST_DATABASE_URL).unwrap_or_else(|_| {
        panic!("{TEST_DATABASE_URL} must point at a disposable database; tests do not skip")
    })
}

/// Shared database integration-test helpers (`url`, `store`, `admin`, roles, migrations).
pub mod common {
    use postgres::{Client, NoTls};

    use crate::PostgresStore;

    pub use super::TestSchema as Schema;
    pub use super::{coord, url};

    /// Unique schema name scoped to PID and subsecond nanos.
    #[must_use]
    pub fn schema_name(case: &str) -> String {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.subsec_nanos());
        format!("spawn_test_{}_{nanos:x}_{case}", std::process::id())
    }

    /// Migrated store in a dedicated schema and its cleanup guard.
    #[must_use]
    pub fn store(case: &str) -> (PostgresStore, Schema) {
        let schema = Schema::new(case);
        let store = schema.store();
        (store, schema)
    }

    /// Owner connection positioned inside `schema`.
    #[must_use]
    pub fn admin(schema: &str) -> Client {
        let mut client = Client::connect(&url(), NoTls).expect("admin connection");
        client
            .batch_execute(&format!("set search_path to {schema}"))
            .expect("select the schema");
        client
    }

    /// Test URL carrying `options=-csearch_path=<schema>`.
    #[must_use]
    pub fn schema_url(schema: &str) -> String {
        let url = url();
        let separator = if url.contains('?') { '&' } else { '?' };
        format!("{url}{separator}options=-csearch_path%3D{schema}")
    }

    /// Base names of a database's restricted logins (`spawn_login_role`).
    pub const LOGIN_BASES: [&str; 4] = [
        "spawn_supervisor",
        "spawn_reader",
        "spawn_human",
        "spawn_node_gateway",
    ];

    /// Database-scoped role name for restricted login `base`.
    #[must_use]
    pub fn login(schema: &str, base: &str) -> String {
        admin(schema)
            .query_one("select spawn_login_role($1)", &[&base])
            .expect("the database's login")
            .get(0)
    }

    /// Connection logged in as restricted login `base` inside `schema`.
    #[must_use]
    pub fn as_login(schema: &str, base: &str) -> Client {
        let url = crate::role_url_with_passfile(&schema_url(schema), base, None)
            .expect("the login's URL");
        Client::connect(&url, NoTls).expect("log in as the restricted login")
    }

    /// Store logged in as restricted login `base` inside `schema`.
    #[must_use]
    pub fn login_store(schema: &str, base: &str) -> PostgresStore {
        let url = crate::role_url_with_passfile(&schema_url(schema), base, None)
            .expect("the login's URL");
        PostgresStore::connect_with_options(&url, &crate::ConnectOptions::default())
            .expect("connect store as restricted login")
    }

    /// Unique hex password suitable for test role creation.
    #[must_use]
    pub fn password() -> String {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_nanos());
        format!("{:x}{nanos:x}", std::process::id())
    }

    /// Connection logged in as `role` with `password` inside `schema`.
    #[must_use]
    pub fn connect_as(schema: &str, role: &str, password: &str) -> Client {
        let mut config: postgres::Config = url().parse().expect("the test URL parses");
        config
            .user(role)
            .password(password)
            .options(&format!("-csearch_path={schema}"));
        config.connect(NoTls).expect("log in as the role")
    }

    /// Unmigrated schema populated with `tests/first-shapes.sql` and an owner connection.
    #[must_use]
    pub fn first_shapes(case: &str) -> (Schema, Client) {
        let schema = Schema::new(case);
        let mut client = Client::connect(&url(), NoTls).expect("admin connection");
        client
            .batch_execute(&format!(
                "{}; set search_path to {schema}; {}",
                crate::made_schema_sql(&schema),
                include_str!("../tests/first-shapes.sql")
            ))
            .expect("the first shapes");
        (schema, client)
    }

    /// Run `SCHEMA` over `schema` and return warnings excluding earlier-install role notices.
    pub fn migrate_warnings(schema: &str) -> Vec<String> {
        let mut warnings = all_migrate_warnings(schema);
        warnings.retain(|w| !w.contains("from an earlier install"));
        warnings
    }

    /// Run `SCHEMA` over `schema` and return all PostgreSQL warnings emitted.
    pub fn all_migrate_warnings(schema: &str) -> Vec<String> {
        let warnings = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = std::sync::Arc::clone(&warnings);
        let mut config: postgres::Config = url().parse().expect("the test URL parses");
        config.notice_callback(move |notice| {
            if notice.parsed_severity() == Some(postgres::error::Severity::Warning) {
                sink.lock()
                    .expect("warnings")
                    .push(notice.message().to_string());
            }
        });
        let mut client = config.connect(NoTls).expect("owner connection");
        client
            .batch_execute(&format!("set search_path to {schema}; {}", crate::SCHEMA))
            .expect("migrate");
        drop(client);
        std::mem::take(&mut *warnings.lock().expect("warnings"))
    }
}

/// Coordination-record builders for database integration tests.
pub mod coord {
    use postgres::Client;
    use spawn_core::coord::{
        Canonical, FileLockLease, HandoffPacket, LeaseMode, LeasePath, RepoPath, TaskContract, Text,
    };

    use crate::PostgresStore;

    const CONTRACT: &[u8] =
        include_bytes!("../../spawn-core/testdata/context-v1/task-contract.ctx");
    /// Golden handoff packet bytes (task 612).
    pub const PACKET: &[u8] =
        include_bytes!("../../spawn-core/testdata/context-v1/handoff-packet.ctx");

    /// Build a file or directory (`/`-suffixed) [`FileLockLease`].
    #[must_use]
    pub fn lease(path: &str, mode: LeaseMode) -> FileLockLease {
        let (root, dir) = path.strip_suffix('/').map_or((path, false), |r| (r, true));
        let root = RepoPath::new(root).expect("a lease path");
        FileLockLease {
            path: if dir {
                LeasePath::Dir(root)
            } else {
                LeasePath::File(root)
            },
            mode,
        }
    }

    /// Rebind the golden contract to `(task, mission, source, revision, leases)`.
    #[must_use]
    pub fn contract(
        task: i64,
        mission: i64,
        source: &str,
        revision: u32,
        leases: &[FileLockLease],
    ) -> TaskContract {
        let mut contract = TaskContract::decode(CONTRACT).expect("the golden contract");
        contract.task = task;
        contract.mission = mission;
        contract.revision = revision;
        contract.source = Text::new(source).expect("a source");
        contract.leases = leases.iter().cloned().collect();
        contract
    }

    /// Rebind the golden handoff packet to `task` and `under`'s digest.
    #[must_use]
    pub fn sealed(task: i64, under: &TaskContract) -> HandoffPacket {
        let mut packet = HandoffPacket::decode(PACKET).expect("the golden packet");
        packet.task = task;
        packet.contract = under.digest().expect("a digest");
        packet
    }

    /// Report delivered `task`, sealing a handoff when contracted.
    #[must_use]
    pub fn report(store: &PostgresStore, task: i64) -> bool {
        match store.task_contract_held(task).expect("its contract") {
            Some(held) => store
                .task_reported_handoff(&sealed(task, &held.contract))
                .expect("a sealed report"),
            None => store.task_reported(task, "done").expect("a report"),
        }
    }

    /// Canonical UTF-8 encoding of `record`.
    #[must_use]
    pub fn text<R: Canonical>(record: &R) -> String {
        String::from_utf8(record.encode().expect("encodes")).expect("UTF-8")
    }

    /// Invoke `spawn_task_contract` directly on `client`.
    pub fn contract_on(
        client: &mut Client,
        contract: &TaskContract,
    ) -> Result<i64, postgres::Error> {
        client
            .query_one("select spawn_task_contract($1)", &[&text(contract)])
            .map(|row| row.get(0))
    }

    /// Extract `(SQLSTATE, message)` from a PostgreSQL refusal error.
    #[must_use]
    pub fn refusal(error: &postgres::Error) -> (String, String) {
        let db = error.as_db_error().expect("a refusal of the database");
        (db.code().code().to_string(), db.message().to_string())
    }
}

pub(crate) const TEST_DATABASE_URL: &str = "SPAWN_TEST_DATABASE_URL";
const KEEP_FAILED: &str = "SPAWN_TEST_KEEP_FAILED";
const CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
const DROP_LOCK_TIMEOUT: &str = "5s";
const DROP_STATEMENT_TIMEOUT: &str = "60s";

fn fresh_ident(kind: &str, prefix: &str, case: &str) -> String {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    assert!(
        !case.is_empty()
            && case
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_'),
        "a test {kind}'s case is lowercase letters, digits and _: {case:?}"
    );
    let ordinal = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.subsec_nanos());
    format!(
        "{prefix}_{}_{nanos:x}_{ordinal:x}_{case}",
        std::process::id()
    )
}

/// Guard owning a unique schema in `SPAWN_TEST_DATABASE_URL`, dropped on drop unless `SPAWN_TEST_KEEP_FAILED=1`.
#[derive(Debug)]
pub struct TestSchema {
    name: String,
    url: crate::SecretString,
    keep_failed: bool,
}

impl TestSchema {
    /// Allocate a unique test schema name for `case`.
    #[allow(clippy::disallowed_methods)]
    pub fn new(case: &str) -> Self {
        let name = fresh_ident("schema", "spawn_test", case);
        let url = url();
        let keep_failed = std::env::var(KEEP_FAILED).is_ok_and(|value| value == "1");
        Self {
            name,
            url: crate::SecretString::new(url),
            keep_failed,
        }
    }

    /// Schema name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Test database URL.
    pub fn url(&self) -> &str {
        self.url.expose_secret()
    }

    /// Resolve libpq passfile path for test helpers.
    #[must_use]
    pub fn passfile() -> Option<std::path::PathBuf> {
        test_passfile()
    }

    /// Connect and migrate a [`PostgresStore`] inside this schema.
    pub fn store(&self) -> PostgresStore {
        PostgresStore::connect_in_schema_with_options(
            self.url.expose_secret(),
            &self.name,
            &test_connect_options(),
        )
        .unwrap_or_else(|error| panic!("connect and migrate in {}: {error}", self.name))
    }
}

/// Migrate `store` taking the server migration lock in `maintenance_db`.
pub fn migrate_with_maintenance_db(
    store: &PostgresStore,
    maintenance_db: &str,
) -> Result<(), spawn_core::port::StoreError> {
    store.migrate_in(maintenance_db)
}

/// Default test [`ConnectOptions`] resolving libpq passfiles from the test environment.
#[must_use]
pub fn test_connect_options() -> ConnectOptions {
    ConnectOptions {
        passfile: test_passfile(),
        statement_timeout: None,
    }
}

/// Resolve libpq passfile path at the test boundary (`PGPASSFILE` else `$HOME/.pgpass`).
#[must_use]
#[allow(clippy::disallowed_methods)]
pub fn test_passfile() -> Option<std::path::PathBuf> {
    crate::resolve_passfile_path(
        std::env::var_os("PGPASSFILE").as_deref(),
        std::env::var_os("HOME").as_deref(),
    )
}

impl std::ops::Deref for TestSchema {
    type Target = str;
    fn deref(&self) -> &str {
        &self.name
    }
}

impl std::fmt::Display for TestSchema {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.name)
    }
}

fn client(url: &str) -> Result<postgres::Client, String> {
    crate::passfile::config(url, test_passfile().as_deref())
        .map_err(|error| error.to_string())?
        .connect_timeout(CONNECT_TIMEOUT)
        .connect(postgres::NoTls)
        .map_err(|error| error.to_string())
}

impl Drop for TestSchema {
    fn drop(&mut self) {
        let failed = std::thread::panicking();
        if failed && self.keep_failed {
            eprintln!(
                "the failed test's schema is kept: {} (in the database {TEST_DATABASE_URL} names; {KEEP_FAILED}=1)",
                self.name
            );
            return;
        }
        let lit = self.name.replace('\'', "''");
        let dropped = client(self.url.expose_secret()).and_then(|mut client| {
            client
                .batch_execute(&format!(
                    "set lock_timeout = '5s'; \
                     do $$ declare v_oid oid; v_key integer; begin \
                       select oid into v_oid from pg_namespace where nspname = '{lit}'; \
                       if v_oid is not null then \
                         v_key := (v_oid::bigint - case when v_oid::bigint >= 2147483648 then 4294967296 else 0 end)::integer; \
                         perform pg_advisory_xact_lock(1399957400, v_key); \
                         execute format('drop schema if exists %I cascade', '{lit}'); \
                       end if; \
                     end $$"
                ))
                .map_err(|error| error.to_string())
        });
        match dropped {
            Err(error) => eprintln!("cannot drop the test schema {}: {error}", self.name),
            Ok(()) if failed => eprintln!(
                "the failed test's schema is dropped: {} ({KEEP_FAILED}=1 keeps it)",
                self.name
            ),
            Ok(()) => {}
        }
    }
}

/// Guard owning a dedicated per-test PostgreSQL database and its four per-database logins.
#[derive(Debug)]
pub struct TestDatabase {
    name: String,
    control_url: crate::SecretString,
    url: crate::SecretString,
    keep_failed: bool,
}

impl TestDatabase {
    /// Create a fresh database for `case` on `SPAWN_TEST_DATABASE_URL`.
    #[allow(clippy::disallowed_methods)]
    pub fn new(case: &str) -> Self {
        let keep_failed = std::env::var(KEEP_FAILED).is_ok_and(|value| value == "1");
        Self::create(case, keep_failed, &url(), test_passfile().as_deref())
    }

    fn create(
        case: &str,
        keep_failed: bool,
        control: &str,
        passfile: Option<&std::path::Path>,
    ) -> Self {
        let name = fresh_ident("database", "spawn_db", case);
        assert!(
            name.len() + 1 + "spawn_node_gateway".len() <= 63,
            "test database name too long for the per-database role names: {name}"
        );
        let urls = database_urls(control, &name, passfile)
            .expect("the new database's URL keeps the server and carries the credentials");
        client(&urls.control)
            .expect("connect to the test server to create a database")
            .batch_execute(&format!("create database {name}"))
            .expect("create the test database");
        Self {
            name,
            control_url: crate::SecretString::new(urls.control),
            url: crate::SecretString::new(urls.database),
            keep_failed,
        }
    }

    /// Database name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Database URL with resolved credentials carried inline.
    pub fn url(&self) -> &str {
        self.url.expose_secret()
    }

    /// Connect and migrate a [`PostgresStore`] in this database.
    pub fn store(&self) -> PostgresStore {
        let store = PostgresStore::connect_with_options(self.url(), &test_connect_options())
            .unwrap_or_else(|error| panic!("connect to test database {}: {error}", self.name));
        store
            .migrate()
            .unwrap_or_else(|error| panic!("migrate test database {}: {error}", self.name));
        store
    }
}

impl Drop for TestDatabase {
    fn drop(&mut self) {
        let failed = std::thread::panicking();
        if failed && self.keep_failed {
            eprintln!(
                "the failed test's database is kept: {} (in the server {TEST_DATABASE_URL} names; {KEEP_FAILED}=1)",
                self.name
            );
            return;
        }
        let cleaned = client(self.control_url.expose_secret()).and_then(|mut admin| {
            teardown_database(&mut admin, &self.name, DROP_STATEMENT_TIMEOUT)
        });
        match cleaned {
            Err(error) => eprintln!(
                "cannot drop the test database {} (bounded by {DROP_STATEMENT_TIMEOUT} statement_timeout; it is left for the `spawn_db_` sweep): {error}",
                self.name
            ),
            Ok(role_errors) => {
                for error in role_errors {
                    eprintln!(
                        "cannot drop a login of the test database {}: {error}",
                        self.name
                    );
                }
                if failed {
                    eprintln!(
                        "the failed test's database is dropped: {} ({KEEP_FAILED}=1 keeps it)",
                        self.name
                    );
                }
            }
        }
    }
}

fn error_text(error: &postgres::Error) -> String {
    match error.as_db_error() {
        Some(db) => format!("{} (SQLSTATE {})", db.message(), db.code().code()),
        None => error.to_string(),
    }
}

fn teardown_database(
    admin: &mut postgres::Client,
    name: &str,
    statement_timeout: &str,
) -> Result<Vec<String>, String> {
    admin
        .batch_execute(&format!("set lock_timeout = '{DROP_LOCK_TIMEOUT}'"))
        .map_err(|e| error_text(&e))?;
    admin
        .batch_execute(&format!("set statement_timeout = '{statement_timeout}'"))
        .map_err(|e| error_text(&e))?;
    admin
        .batch_execute(&format!("drop database if exists {name} with (force)"))
        .map_err(|e| format!("drop database {name}: {}", error_text(&e)))?;
    let mut role_errors = Vec::new();
    for base in crate::LOGINS {
        let role = format!("{base}_{name}");
        if let Err(error) = admin.batch_execute(&format!("drop role if exists {role}")) {
            role_errors.push(format!("{role}: {}", error_text(&error)));
        }
    }
    Ok(role_errors)
}

struct DatabaseUrls {
    control: String,
    database: String,
}

fn database_urls(
    control: &str,
    db: &str,
    passfile: Option<&std::path::Path>,
) -> Result<DatabaseUrls, String> {
    let resolved = crate::passfile::config(control, passfile).map_err(|e| e.to_string())?;
    Ok(DatabaseUrls {
        control: rewrite_url(control, None, &resolved)?,
        database: rewrite_url(control, Some(db), &resolved)?,
    })
}

fn rewrite_url(raw: &str, db: Option<&str>, resolved: &postgres::Config) -> Result<String, String> {
    let (scheme, rest) = raw
        .split_once("://")
        .ok_or_else(|| "the test URL must be scheme://...".to_string())?;
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, tail) = rest.split_at(authority_end);
    let hostport = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    let mut authority_out = String::new();
    if let Some(user) = resolved.get_user().filter(|u| !u.is_empty()) {
        authority_out.push_str(&percent_encode_userinfo(user));
        if let Some(pw) = resolved.get_password() {
            let pw = String::from_utf8_lossy(pw);
            if !pw.is_empty() {
                authority_out.push(':');
                authority_out.push_str(&percent_encode_userinfo(&pw));
            }
        }
        authority_out.push('@');
    }
    authority_out.push_str(hostport);
    let path = match db {
        Some(db) => format!("/{db}"),
        None => match resolved.get_dbname().filter(|n| !n.is_empty()) {
            Some(name) => format!("/{name}"),
            None => tail.split('?').next().unwrap_or("").to_string(),
        },
    };
    let mut rebuilt = format!("{scheme}://{authority_out}{path}");
    if let Some(query) = tail.find('?').map(|i| &tail[i + 1..]) {
        let kept: Vec<&str> = query
            .split('&')
            .filter(|p| {
                !p.is_empty()
                    && !p.starts_with("dbname=")
                    && !p.starts_with("user=")
                    && !p.starts_with("password=")
            })
            .collect();
        if !kept.is_empty() {
            rebuilt.push('?');
            rebuilt.push_str(&kept.join("&"));
        }
    }
    let parsed: postgres::Config = rebuilt
        .parse()
        .map_err(|e: postgres::Error| e.to_string())?;
    let expected_db = db
        .map(str::to_owned)
        .or_else(|| resolved.get_dbname().map(str::to_owned));
    if parsed.get_dbname() != expected_db.as_deref() {
        return Err("the rewritten URL does not name the expected database".to_string());
    }
    if parsed.get_user() != resolved.get_user()
        || parsed.get_hosts() != resolved.get_hosts()
        || parsed.get_ports() != resolved.get_ports()
    {
        return Err("the rewritten URL changed the server or user".to_string());
    }
    if parsed.get_password() != resolved.get_password() {
        return Err("the rewritten URL did not carry the resolved password".to_string());
    }
    Ok(rebuilt)
}

fn percent_encode_userinfo(value: &str) -> String {
    use std::fmt::Write as _;
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                encoded.push(byte as char);
            }
            _ => {
                let _ = write!(encoded, "%{byte:02X}");
            }
        }
    }
    encoded
}

/// `fleet_health` SQL statement exposed for query-plan tests.
pub const FLEET_HEALTH: &str = crate::fleet::FLEET_HEALTH;
/// `alert_messages_since` SQL statement exposed for query-plan tests.
pub const ALERT_MESSAGES_SINCE: &str = crate::alerts::MESSAGES_SINCE;
/// `nodes` SQL statement exposed for query-plan tests.
pub const NODES: &str = crate::nodes::NODES;
/// `node_members` SQL statement exposed for query-plan tests.
pub const NODE_MEMBERS: &str = crate::nodes::MEMBERS;

#[cfg(test)]
mod tests {
    #![allow(clippy::disallowed_methods)]
    use std::os::unix::fs::PermissionsExt as _;

    use super::{TestDatabase, TestSchema};

    struct HolderGuard {
        stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
        holder: Option<std::thread::JoinHandle<()>>,
    }
    impl HolderGuard {
        fn release(mut self) {
            self.stop_and_join();
        }
        fn stop_and_join(&mut self) {
            self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
            if let Some(h) = self.holder.take() {
                let _ = h.join();
            }
        }
    }
    impl Drop for HolderGuard {
        fn drop(&mut self) {
            self.stop_and_join();
        }
    }

    fn exists(name: &str) -> bool {
        let mut c = super::client(&super::url()).expect("connect");
        c.query_one(
            "select count(*) from pg_namespace where nspname = $1",
            &[&name],
        )
        .expect("count")
        .get::<_, i64>(0)
            == 1
    }

    fn failed_case(keep: bool, url: Option<&'static str>) -> String {
        let failed = std::thread::spawn(move || {
            let mut schema = TestSchema::new("guard_failed");
            schema.keep_failed = keep;
            let name = schema.name().to_string();
            match url {
                Some(url) => schema.url = crate::SecretString::new(url),
                None => drop(schema.store()),
            }
            std::panic::panic_any(name);
        })
        .join()
        .expect_err("the case fails");
        *failed.downcast::<String>().expect("its schema's name")
    }

    fn failed_db_case(case: &'static str, keep: bool, control: String) -> String {
        let passfile = super::test_passfile();
        *std::thread::spawn(move || {
            let database = TestDatabase::create(case, keep, &control, passfile.as_deref());
            let name = database.name().to_string();
            drop(database.store());
            std::panic::panic_any(name);
        })
        .join()
        .expect_err("the case fails")
        .downcast::<String>()
        .expect("its database's name")
    }

    fn database_exists(admin: &mut postgres::Client, name: &str) -> i64 {
        admin
            .query_one(
                "select count(*) from pg_database where datname = $1",
                &[&name],
            )
            .expect("count")
            .get(0)
    }

    fn role_exists(admin: &mut postgres::Client, role: &str) -> i64 {
        admin
            .query_one("select count(*) from pg_roles where rolname = $1", &[&role])
            .expect("count")
            .get(0)
    }

    fn assert_db_and_logins(admin: &mut postgres::Client, name: &str, expected: i64) {
        assert_eq!(database_exists(admin, name), expected, "db {name}");
        for base in crate::LOGINS {
            let role = format!("{base}_{name}");
            assert_eq!(role_exists(admin, &role), expected, "role {role}");
        }
    }

    #[test]
    fn test_schema_lifecycle_comment_uniqueness_and_timeout_contract() {
        assert!(!exists(&failed_case(false, None)));
        let started = std::time::Instant::now();
        failed_case(false, Some("postgres://spawn@192.0.2.1:5432/spawn_test"));
        assert!(started.elapsed() < std::time::Duration::from_secs(15));

        let passed = TestSchema::new("guard_passed");
        let name = passed.name().to_string();
        drop(passed.store());
        assert!(exists(&name));
        drop(passed);
        assert!(!exists(&name));

        let kept_name = failed_case(true, None);
        assert!(exists(&kept_name));
        super::client(&super::url())
            .expect("connect")
            .batch_execute(&format!(
                "drop schema \"{}\" cascade",
                kept_name.replace('"', "\"\"")
            ))
            .expect("drop kept schema");

        let schema = TestSchema::new("guard_comment");
        let mut client = super::client(&super::url()).expect("connect");
        let before: i64 = client
            .query_one(
                "select floor(extract(epoch from clock_timestamp()) * 1000)::bigint",
                &[],
            )
            .expect("clock")
            .get(0);
        let store = schema.store();
        let row = client
            .query_one(
                "select obj_description(n.oid, 'pg_namespace'), \
                 (select count(*) from pg_stat_activity a where a.application_name = n.nspname::text) \
                 from pg_namespace n where n.nspname = $1",
                &[&schema.name()],
            )
            .expect("schema");
        let comment: String = row.get(0);
        let made: serde_json::Value = serde_json::from_str(&comment).expect("JSON");
        assert!(made["made_at_ms"].as_i64().unwrap() >= before);
        assert_eq!(
            (
                made.as_object().map(serde_json::Map::len),
                row.get::<_, i64>(1)
            ),
            (Some(1), 1)
        );
        let again = schema.store();
        let kept: String = client
            .query_one("select obj_description(n.oid, 'pg_namespace') from pg_namespace n where n.nspname = $1", &[&schema.name()])
            .expect("schema")
            .get(0);
        assert_eq!(kept, comment);
        drop((again, store, client));

        assert_ne!(
            TestSchema::new("same").name(),
            TestSchema::new("same").name()
        );
    }

    #[test]
    #[should_panic(expected = "a test schema's case is lowercase letters, digits and _")]
    fn a_case_that_is_no_bare_identifier_is_refused() {
        let _ = TestSchema::new("x; drop schema public");
    }

    #[test]
    fn test_database_lifecycle_failure_keep_and_uniqueness_contract() {
        let control = super::url();
        let mut admin = super::client(&control).expect("admin");
        let database = TestDatabase::new("guard_db");
        let (name, db_url) = (database.name().to_string(), database.url().to_string());
        drop(database.store());
        assert_db_and_logins(&mut admin, &name, 1);
        let mut own = postgres::Client::connect(&db_url, postgres::NoTls).expect("own");
        assert_eq!(
            own.query_one("select current_database()", &[])
                .unwrap()
                .get::<_, String>(0),
            name
        );
        drop((own, database));
        assert_db_and_logins(&mut admin, &name, 0);

        let fail_name = failed_db_case("guard_db_fail", false, control.clone());
        assert_db_and_logins(&mut admin, &fail_name, 0);

        let keep_name = failed_db_case("guard_db_keep", true, control);
        assert_eq!(database_exists(&mut admin, &keep_name), 1);
        assert!(
            super::teardown_database(&mut admin, &keep_name, "30s")
                .unwrap()
                .is_empty()
        );
        assert_eq!(database_exists(&mut admin, &keep_name), 0);

        assert_ne!(
            TestDatabase::new("same").name(),
            TestDatabase::new("same").name()
        );
        let msg = std::panic::catch_unwind(|| {
            let _ = TestDatabase::create("guard_bad_url", false, "", None);
        })
        .expect_err("panics")
        .downcast::<String>()
        .map_or_else(|_| String::new(), |v| *v);
        assert!(
            msg.contains("the new database's URL keeps the server and carries the credentials")
        );
    }

    #[test]
    #[should_panic(expected = "a test database's case is lowercase letters, digits and _")]
    fn a_database_case_that_is_no_bare_identifier_is_refused() {
        let _ = TestDatabase::new("x; drop database postgres");
    }

    #[must_use]
    struct TempPassDir(std::path::PathBuf);
    impl TempPassDir {
        fn new(label: &str) -> Self {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos());
            let path = std::env::temp_dir()
                .join(format!("spawn-{label}-{}-{nanos:x}.d", std::process::id()));
            std::fs::create_dir_all(&path).expect("mkdir");
            Self(path)
        }
        fn write_pgpass(&self, content: &str) -> std::path::PathBuf {
            let pf = self.0.join("pgpass");
            std::fs::write(&pf, content).expect("write pgpass");
            std::fs::set_permissions(&pf, std::fs::Permissions::from_mode(0o600))
                .expect("chmod 600");
            pf
        }
    }
    impl Drop for TempPassDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn strip_userinfo_password(url: &str) -> String {
        let (scheme, rest) = url.split_once("://").expect("scheme://");
        let (authority, tail) = rest.split_at(rest.find(['/', '?', '#']).unwrap_or(rest.len()));
        let authority_out = match authority.rsplit_once('@') {
            Some((u, h)) => match u.find(':') {
                Some(c) => format!("{}@{h}", &u[..c]),
                None => authority.to_string(),
            },
            None => authority.to_string(),
        };
        let (path_part, query) = tail
            .find('?')
            .map_or((tail, None), |i| (&tail[..i], Some(&tail[i + 1..])));
        let mut stripped = format!("{scheme}://{authority_out}{path_part}");
        if let Some(q) = query {
            let kept: Vec<&str> = q
                .split('&')
                .filter(|p| !p.is_empty() && !p.starts_with("password="))
                .collect();
            if !kept.is_empty() {
                stripped.push('?');
                stripped.push_str(&kept.join("&"));
            }
        }
        stripped
    }

    #[test]
    fn database_urls_strip_passfile_and_query_dbname_contract() {
        for (raw, expected, user, db) in [
            (
                "postgres://u:secret@host:5432/spawn_test?sslmode=disable",
                "postgres://u@host:5432/spawn_test?sslmode=disable",
                "u",
                "spawn_test",
            ),
            (
                "postgres://u@host/spawn_test?password=qsecret&sslmode=disable",
                "postgres://u@host/spawn_test?sslmode=disable",
                "u",
                "spawn_test",
            ),
            (
                "postgres://u@host/spawn_test?password=qsecret",
                "postgres://u@host/spawn_test",
                "u",
                "spawn_test",
            ),
            (
                "postgres://u:p@host/db?password=pw&sslmode=disable",
                "postgres://u@host/db?sslmode=disable",
                "u",
                "db",
            ),
        ] {
            let got = strip_userinfo_password(raw);
            assert_eq!(got, expected);
            let cfg: postgres::Config = got.parse().expect("parse");
            assert_eq!(
                (cfg.get_password(), cfg.get_user(), cfg.get_dbname()),
                (None, Some(user), Some(db))
            );
        }

        let dir = TempPassDir::new("db-url-pf");
        let pf = dir.write_pgpass("/tmp/sodsock:55471:spawn_sod_test:tiger:p@ss\\:word/1\n");
        let control = "postgres://tiger@%2Ftmp%2Fsodsock:55471/spawn_sod_test?sslmode=disable";
        let urls = super::database_urls(control, "spawn_db_pf_pure_case", Some(&pf)).expect("urls");
        assert!(urls.database.contains(
            "tiger:p%40ss%3Aword%2F1@%2Ftmp%2Fsodsock:55471/spawn_db_pf_pure_case?sslmode=disable"
        ));
        let cfg: postgres::Config = urls.database.parse().expect("parse");
        assert_eq!(
            (
                cfg.get_user(),
                cfg.get_dbname(),
                cfg.get_ports(),
                cfg.get_password()
            ),
            (
                Some("tiger"),
                Some("spawn_db_pf_pure_case"),
                &[55471][..],
                Some(&b"p@ss:word/1"[..])
            )
        );
        assert_eq!(
            cfg.get_hosts(),
            &[postgres::config::Host::Unix(std::path::PathBuf::from(
                "/tmp/sodsock"
            ))]
        );
        let ctrl_cfg: postgres::Config = urls.control.parse().expect("parse");
        assert_eq!(
            (ctrl_cfg.get_dbname(), ctrl_cfg.get_password()),
            (Some("spawn_sod_test"), Some(&b"p@ss:word/1"[..]))
        );
        assert_eq!(
            crate::passfile::config(&urls.database, Some(&pf))
                .unwrap()
                .get_password(),
            Some(&b"p@ss:word/1"[..])
        );

        for raw in [
            "postgres://u:p@host?dbname=spawn_test",
            "postgres://u:p@host/other?dbname=spawn_test",
        ] {
            let urls = super::database_urls(raw, "spawn_db_qdb_case", None).expect("urls");
            for (u, expected_db) in [
                (&urls.control, "spawn_test"),
                (&urls.database, "spawn_db_qdb_case"),
            ] {
                let c: postgres::Config = u.parse().expect("parse");
                assert_eq!(
                    (
                        c.get_dbname(),
                        c.get_user(),
                        c.get_ports(),
                        c.get_password()
                    ),
                    (Some(expected_db), Some("u"), &[5432][..], Some(&b"p"[..]))
                );
                assert_eq!(c.get_hosts(), &[postgres::config::Host::Tcp("host".into())]);
            }
        }
    }

    #[test]
    fn a_timed_out_database_drop_is_bounded_and_leaves_it_for_the_sweep() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::{Arc, mpsc};
        use std::time::{Duration, Instant};
        let control = super::url();
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.subsec_nanos());
        let name = format!("spawn_db_t1_{}_{nanos:x}", std::process::id());
        let mut admin = super::client(&control).expect("admin");
        admin
            .batch_execute(&format!("create database {name}"))
            .expect("create probe db");
        let (locked_tx, locked_rx) = mpsc::channel::<Result<(), String>>();
        let stop = Arc::new(AtomicBool::new(false));
        let (holder_stop, holder_control, holder_name) =
            (Arc::clone(&stop), control.clone(), name.clone());
        let holder = std::thread::spawn(move || {
            let mut h = match super::client(&holder_control) {
                Ok(c) => c,
                Err(e) => {
                    let _ = locked_tx.send(Err(e));
                    return;
                }
            };
            // Tag the synthetic pg_database hold with sentinel ns_oid=0 so concurrent
            // schemas' commit_watermark_cte queries do not mistake it for an in-schema writer.
            let locked = h
                .batch_execute("begin; select pg_advisory_xact_lock(1399957400, 0)")
                .and_then(|()| {
                    h.query_one(
                        "select oid from pg_database where datname = $1 for update",
                        &[&holder_name],
                    )
                    .map(|_| ())
                });
            let _ = locked_tx.send(locked.map_err(|e| e.to_string()));
            while !holder_stop.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(20));
            }
        });
        locked_rx
            .recv_timeout(Duration::from_secs(15))
            .expect("recv")
            .expect("locked");
        let holder_guard = HolderGuard {
            stop,
            holder: Some(holder),
        };
        let started = Instant::now();
        let err = super::teardown_database(&mut admin, &name, "1s").expect_err("1s bound cancels");
        assert!(err.contains("statement timeout"), "{err}");
        assert!(started.elapsed() < Duration::from_secs(15));
        assert_eq!(database_exists(&mut admin, &name), 1);
        holder_guard.release();
        assert!(
            super::teardown_database(&mut admin, &name, "30s")
                .expect("retry drop")
                .is_empty()
        );
        assert_eq!(database_exists(&mut admin, &name), 0);
    }

    #[test]
    fn a_passfile_only_control_url_carries_credentials_into_the_own_database() {
        let ambient = super::url();
        let resolved =
            crate::passfile::config(&ambient, super::test_passfile().as_deref()).expect("resolve");
        let Some(password) = resolved.get_password().filter(|b| !b.is_empty()) else {
            return;
        };
        let user = resolved
            .get_user()
            .filter(|v| !v.is_empty())
            .map_or_else(|| whoami::username().expect("user"), str::to_string);
        let port = resolved.get_ports().first().copied().unwrap_or(5432);
        let db_name = resolved
            .get_dbname()
            .filter(|v| !v.is_empty())
            .map_or_else(|| user.clone(), str::to_string);
        let host_field = match resolved.get_hosts().first() {
            Some(postgres::config::Host::Tcp(h)) => h.clone(),
            Some(postgres::config::Host::Unix(p)) => p.display().to_string(),
            None => "localhost".to_string(),
        };
        let esc = |v: &str| v.replace('\\', "\\\\").replace(':', "\\:");
        let dir = TempPassDir::new("db-pf-e2e");
        let pf = dir.write_pgpass(&format!(
            "{}:{port}:{}:{}:{}\n",
            esc(&host_field),
            esc(&db_name),
            esc(&user),
            esc(&String::from_utf8_lossy(password))
        ));
        let control_no_pw = strip_userinfo_password(&ambient);
        assert!(
            control_no_pw
                .parse::<postgres::Config>()
                .expect("parse")
                .get_password()
                .is_none()
        );
        let database = TestDatabase::create("guard_pf", false, &control_no_pw, Some(&pf));
        let name = database.name().to_string();
        let own_cfg: postgres::Config = database.url().parse().expect("parse");
        assert_eq!(
            (own_cfg.get_user(), own_cfg.get_dbname()),
            (Some(user.as_str()), Some(name.as_str()))
        );
        assert!(
            own_cfg.get_password() == Some(password),
            "resolved password mismatch (redacted)"
        );
        drop(database.store());
        let gw_base = crate::remote_jobs::GATEWAY_LOGIN;
        let role_url =
            crate::role_url_with_passfile(database.url(), gw_base, None).expect("role url");
        let mut rc = postgres::Client::connect(&role_url, postgres::NoTls).expect("role connect");
        assert_eq!(
            rc.query_one("select current_user", &[])
                .expect("user")
                .get::<_, String>(0),
            format!("{gw_base}_{name}")
        );
        drop((rc, database));
        let mut admin = super::client(&ambient).expect("admin");
        assert_db_and_logins(&mut admin, &name, 0);
    }

    #[test]
    fn role_drop_errors_are_collected_for_reporting() {
        let database = TestDatabase::new("role_err");
        let name = database.name().to_string();
        drop(database.store());
        let control = super::url();
        let gw_base = crate::remote_jobs::GATEWAY_LOGIN;
        let ng_role = format!("{gw_base}_{name}");
        let dep_db = format!(
            "sod_roledep_{}_{:x}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.subsec_nanos())
        );
        let mut admin = super::client(&control).expect("admin");
        admin
            .batch_execute(&format!("create database {dep_db} owner {ng_role}"))
            .expect("dep db");
        let mut td = super::client(&control).expect("td");
        let errs = super::teardown_database(&mut td, &name, "60s").expect("teardown");
        assert!(
            errs.len() == 1 && errs[0].contains(&ng_role) && errs[0].contains("cannot be dropped")
        );
        assert_eq!(role_exists(&mut td, &ng_role), 1);
        for base in crate::LOGINS.iter().filter(|&&b| b != gw_base) {
            assert_eq!(role_exists(&mut td, &format!("{base}_{name}")), 0);
        }
        td.batch_execute(&format!("drop database if exists {dep_db} with (force)"))
            .expect("drop dep");
        td.batch_execute(&format!("drop role if exists {ng_role}"))
            .expect("drop role");
        assert_eq!(role_exists(&mut td, &ng_role), 0);
        drop(database);
        let mut verify = super::client(&control).expect("verify");
        assert_db_and_logins(&mut verify, &name, 0);
    }
}

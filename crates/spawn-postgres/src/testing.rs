//! A test's schema in the test database, dropped when the test ends
//! (backlog P19): as the test passes, and as a failing test unwinds; kept
//! only under `SPAWN_TEST_KEEP_FAILED=1` (objective 139).
//!
//! A test that needs the database makes a [`TestSchema`] and holds it for as
//! long as it uses the schema. Dropping the guard drops the schema and
//! everything in it, whether the test passed or failed (the guard dropped
//! while the thread panics). With `KEEP_FAILED` set to `1` when the guard
//! was made, a failed test's schema is kept for debugging and its name is
//! printed. Only the schema the guard named is ever dropped, by that
//! name: never one found by a pattern, since the tests of other processes
//! (another suite, another gate) keep theirs in the same database.
//!
//! Before it, crate tests left their schemas behind, in the fleet's test
//! database 2533 of them, 2.7 GB, by 2026-11-11; and while failed tests
//! kept theirs, every mutant a mutation run caught left one (about 100 to
//! 270 a day on the ccd server, 2026-11-14). A process that is killed or
//! aborts never unwinds, and its schemas are still left.

use crate::{ConnectOptions, PostgresStore};

/// The variable that names the test database.
pub(crate) const TEST_DATABASE_URL: &str = "SPAWN_TEST_DATABASE_URL";

/// The variable that keeps a failed test's schema for debugging: only the
/// value `1` keeps it; unset, or any other value, drops it.
const KEEP_FAILED: &str = "SPAWN_TEST_KEEP_FAILED";

/// How long the drop's connection waits for the server: a failing test's
/// guard connects as it unwinds, and a server that never answers would
/// otherwise hold it for the OS's TCP timeout (about 2 min).
const CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// A schema of the test's own, by name (it derefs to `str`), dropped on drop,
/// a failing test's too unless `KEEP_FAILED` is `1` (then it is kept, and
/// its name said).
///
/// Hold it before the connections that use the schema, so that they close
/// first (a guard declared first is dropped last): the drop waits at most
/// 5 s for a lock and then gives up, saying so.
#[derive(Debug)]
pub struct TestSchema {
    name: String,
    url: crate::SecretString,
    /// Whether a failed test keeps the schema: [`KEEP_FAILED`] was `1`
    /// when the guard was made.
    keep_failed: bool,
}

impl TestSchema {
    /// A fresh schema name for `case` in the test database:
    /// `spawn_test_<pid>_<nanos>_<n>_<case>`, not the pid alone (in a gate's
    /// PID namespace the pid is the same on every run), and `n` counts the
    /// schemas this process named, so two cases started in the same
    /// nanosecond differ. The schema itself is made by whatever connects
    /// in it first ([`TestSchema::store`], `PostgresStore::connect_in_schema_with_options`),
    /// which dates it with the comment `{"made_at_ms": <ms>}` and names the
    /// connection after it (`application_name`, objective 094), so a reader
    /// tells a live test's schema from a leftover.
    ///
    /// It reads `KEEP_FAILED` now: a failed test keeps its schema only
    /// when the variable was `1` here.
    ///
    /// # Panics
    ///
    /// When `SPAWN_TEST_DATABASE_URL` is not set (tests do not skip), or
    /// `case` is not lowercase ASCII letters, digits and `_` (the schema
    /// name goes into SQL unquoted, as `connect_in_schema_with_options` requires).
    #[allow(clippy::disallowed_methods)]
    pub fn new(case: &str) -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        assert!(
            !case.is_empty()
                && case
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_'),
            "a test schema's case is lowercase letters, digits and _: {case:?}"
        );
        let ordinal = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let url = std::env::var(TEST_DATABASE_URL).unwrap_or_else(|_| {
            panic!("{TEST_DATABASE_URL} must point at a disposable database; tests do not skip")
        });
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.subsec_nanos());
        let name = format!(
            "spawn_test_{}_{nanos:x}_{ordinal:x}_{case}",
            std::process::id()
        );
        let keep_failed = std::env::var(KEEP_FAILED).is_ok_and(|value| value == "1");
        Self {
            name,
            url: crate::SecretString::new(url),
            keep_failed,
        }
    }

    /// The schema's name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The test database's URL (never printed: it may hold a password).
    pub fn url(&self) -> &str {
        self.url.expose_secret()
    }

    /// Resolve libpq passfile path for test helpers (`PGPASSFILE` else `$HOME/.pgpass`).
    #[must_use]
    pub fn passfile() -> Option<std::path::PathBuf> {
        test_passfile()
    }

    /// A store in the schema, which it makes and migrates when absent.
    ///
    /// # Panics
    ///
    /// When the store cannot connect or migrate.
    pub fn store(&self) -> PostgresStore {
        PostgresStore::connect_in_schema_with_options(
            self.url.expose_secret(),
            &self.name,
            &test_connect_options(),
        )
        .unwrap_or_else(|error| panic!("connect and migrate in {}: {error}", self.name))
    }
}

/// Default connection options for tests, resolving libpq passfiles from the test boundary.
#[must_use]
pub fn test_connect_options() -> ConnectOptions {
    ConnectOptions {
        passfile: test_passfile(),
        statement_timeout: None,
    }
}

/// Resolve libpq passfile location at the test boundary (`PGPASSFILE` else `$HOME/.pgpass`).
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

/// A connection to `url`, its password the passfile's when the URL holds
/// none (objective 109), so a schema made under a password-less URL is
/// dropped as it was made; it gives up connecting after
/// [`CONNECT_TIMEOUT`].
fn client(url: &str) -> Result<postgres::Client, String> {
    crate::passfile::config(url, test_passfile().as_deref())
        .map_err(|error| error.to_string())?
        .connect_timeout(CONNECT_TIMEOUT)
        .connect(postgres::NoTls)
        .map_err(|error| error.to_string())
}

/// Drops the schema: as the test passes, and as a failing test unwinds (the
/// thread panicking), by the same statement, unless `KEEP_FAILED` was `1`
/// when the guard was made (then it is kept, and its name said). A drop
/// that fails is said, never a panic: a panic while a failing test unwinds
/// would abort the whole test process.
///
/// Never drop the guard inside a tokio runtime: `postgres::Client` panics
/// there, and a panic while a failing test unwinds aborts the test binary.
/// A passing `#[should_panic]` test unwinds too, so its schema now goes as
/// well (it was kept before, although the test passed).
impl Drop for TestSchema {
    fn drop(&mut self) {
        let failed = std::thread::panicking();
        if failed && self.keep_failed {
            eprintln!(
                "the failed test's schema is kept: {} (in the database {TEST_DATABASE_URL} names; \
                 {KEEP_FAILED}=1)",
                self.name
            );
            return;
        }
        let dropped = client(self.url.expose_secret()).and_then(|mut client| {
            client
                .batch_execute(&format!(
                    "set lock_timeout = '5s'; drop schema if exists \"{}\" cascade",
                    self.name.replace('"', "\"\"")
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

/// A database of the test's own on the server `SPAWN_TEST_DATABASE_URL`
/// names, named in the same `spawn_test_<pid>_<nanos>_<n>_<case>` style as
/// [`TestSchema`] (with a `spawn_db_` prefix so the two kinds are told
/// apart), created immediately and dropped, with the four per-database
/// logins the migration makes for it, when the guard goes — whether the
/// test passed or failed (unless `SPAWN_TEST_KEEP_FAILED=1`, which keeps it
/// and names it, as for [`TestSchema`]).
///
/// A stress test whose sampler counts
/// `pg_stat_activity where datname = current_database()` needs a database
/// exclusive to it: the tests of one `cargo test` run share the database
/// `SPAWN_TEST_DATABASE_URL` names and each uses a schema of its own, so the
/// count in that shared database includes every other test's connections
/// (a full package run read 83 against a 22-connection bound). In this
/// database `current_database()` holds only the system under test's
/// connections — every pool and helper the test started connects here — so
/// the bound's whole-footprint meaning (all pools, under 1C1G) is unchanged.
///
/// The name is kept short enough that the per-database role names
/// `spawn_<base>_<name>` stay within PostgreSQL's 63-byte identifier limit,
/// which is exactly the condition `spawn_login_role` uses to name them
/// `<base>_<database>` instead of its hashed fallback; the drop therefore
/// removes precisely the roles the migration made.
///
/// Hold the guard before the connections that use the database, so those
/// are dropped first (a guard declared first is dropped last). The drop
/// runs `DROP DATABASE ... WITH (FORCE)` to terminate connections a
/// detached worker still holds, then drops the four roles; a cleanup
/// failure is reported, never panicked on (a panic while a failing test
/// unwinds would abort the test binary).
#[derive(Debug)]
pub struct TestDatabase {
    name: String,
    /// The URL the guard was made from (the shared test database, or the
    /// gate's per-run database): used to create and to drop. Never printed.
    control_url: crate::SecretString,
    /// The same server and credentials, naming this guard's database.
    url: crate::SecretString,
    keep_failed: bool,
}

impl TestDatabase {
    /// A fresh database named for `case` and create it on the test server.
    ///
    /// The name is `spawn_db_<pid>_<nanos>_<ordinal>_<case>`, all lowercase
    /// ASCII letters, digits and `_`. `case` should be a short token (the
    /// stress cases use `serve1k` and `gw1k`): the longest per-database
    /// role is `spawn_node_gateway_<name>` and must fit 63 bytes.
    ///
    /// # Panics
    ///
    /// When `SPAWN_TEST_DATABASE_URL` is unset, `case` is not bare
    /// `[a-z0-9_]+`, the generated name is too long for the per-database
    /// role names, or the database cannot be created (the test login needs
    /// `CREATEDB`, as the per-test databases in `tests/roles.rs` already
    /// require).
    #[allow(clippy::disallowed_methods)]
    pub fn new(case: &str) -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        assert!(
            !case.is_empty()
                && case
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_'),
            "a test database's case is lowercase letters, digits and _: {case:?}"
        );
        let ordinal = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let control = std::env::var(TEST_DATABASE_URL).unwrap_or_else(|_| {
            panic!("{TEST_DATABASE_URL} must point at a disposable database; tests do not skip")
        });
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.subsec_nanos());
        let name = format!(
            "spawn_db_{}_{nanos:x}_{ordinal:x}_{case}",
            std::process::id()
        );
        // `spawn_login_role` takes the short branch only when
        // length(p_base) + 1 + length(database) <= 63; the longest base is
        // `spawn_node_gateway` (18). Assert the same invariant so the drop
        // can name exactly the roles the migration created.
        assert!(
            name.len() + 1 + "spawn_node_gateway".len() <= 63,
            "test database name too long for the per-database role names: {name}"
        );
        let keep_failed = std::env::var(KEEP_FAILED).is_ok_and(|value| value == "1");
        let mut admin = client(&control).expect("connect to the test server to create a database");
        admin
            .batch_execute(&format!("create database {name}"))
            .expect("create the test database");
        let url = url_with_database(&control, &name)
            .expect("the new database's URL keeps the server and credentials");
        Self {
            name,
            control_url: crate::SecretString::new(control),
            url: crate::SecretString::new(url),
            keep_failed,
        }
    }

    /// The database's name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// A URL to this database: the control URL's scheme, credentials, host,
    /// port and parameters, with the database replaced (never printed: it
    /// may hold a password).
    pub fn url(&self) -> &str {
        self.url.expose_secret()
    }

    /// A migrated owner store in this database: connected with the test
    /// connect options and migrated (the migration creates the schema
    /// objects in the default search path and provisions the four
    /// per-database logins and their passwords).
    ///
    /// # Panics
    ///
    /// When the store cannot connect or migrate.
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
                "the failed test's database is kept: {} (in the server {TEST_DATABASE_URL} names; \
                 {KEEP_FAILED}=1)",
                self.name
            );
            return;
        }
        let cleaned = client(self.control_url.expose_secret()).and_then(|mut admin| {
            // Separate simple-query calls: DROP DATABASE cannot run inside a
            // multi-statement implicit transaction. The SET is session-local
            // to this cleanup connection and bounds the drop's lock wait.
            let _ = admin.batch_execute("set lock_timeout = '5s'");
            admin
                .batch_execute(&format!(
                    "drop database if exists {} with (force)",
                    self.name
                ))
                .map_err(|error| error.to_string())?;
            // The migration made one cluster-wide login per base name, named
            // after this database by `spawn_login_role`; drop them so repeated
            // runs do not accumulate roles on the shared test server. The
            // force drop above terminated any backend still using them and
            // removed the privileges recorded inside this database.
            for base in crate::LOGINS {
                let role = format!("{base}_{}", self.name);
                let _ = admin.batch_execute(&format!("drop role if exists {role}"));
            }
            Ok(())
        });
        match cleaned {
            Err(error) => eprintln!("cannot drop the test database {}: {error}", self.name),
            Ok(()) if failed => eprintln!(
                "the failed test's database is dropped: {} ({KEEP_FAILED}=1 keeps it)",
                self.name
            ),
            Ok(()) => {}
        }
    }
}

/// Replace the database path of a postgres URL with `db`, keeping scheme,
/// user info, host, port and query parameters. `db` is a bare
/// `[a-z0-9_]+` identifier (the generated names are), so it needs no
/// percent-encoding. The rebuilt URL is parsed back with the driver and
/// checked to name `db` and the same server and credentials as the input.
fn url_with_database(url: &str, db: &str) -> Result<String, String> {
    let (scheme, rest) = url
        .split_once("://")
        .ok_or_else(|| "the test URL must be scheme://...".to_string())?;
    // The authority ends at the first literal '/', '?' or '#'. Percent-encoded
    // socket directories (%2F) are not literal slashes and stay in the host.
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    let tail = &rest[authority_end..];
    let query = tail.find('?').map(|index| &tail[index..]);
    let mut rebuilt = format!("{scheme}://{authority}/{db}");
    if let Some(query) = query {
        // A `dbname=` query parameter overrides the path in libpq; drop any
        // such pair so the path replacement is authoritative.
        let kept: Vec<&str> = query[1..]
            .split('&')
            .filter(|pair| !pair.starts_with("dbname=") && !pair.is_empty())
            .collect();
        if !kept.is_empty() {
            rebuilt.push('?');
            rebuilt.push_str(&kept.join("&"));
        }
    }
    let original: postgres::Config = url
        .parse()
        .map_err(|error: postgres::Error| error.to_string())?;
    let parsed: postgres::Config = rebuilt
        .parse()
        .map_err(|error: postgres::Error| error.to_string())?;
    if parsed.get_dbname() != Some(db) {
        return Err("the rebuilt URL does not name the new database".to_string());
    }
    if parsed.get_user() != original.get_user()
        || parsed.get_hosts() != original.get_hosts()
        || parsed.get_ports() != original.get_ports()
    {
        return Err("the rebuilt URL changed the server or credentials".to_string());
    }
    Ok(rebuilt)
}

/// `fleet_health`'s statement, for a test to read its plan (its
/// interventions count must read the day, not the log: tests/experience.rs).
pub const FLEET_HEALTH: &str = crate::fleet::FLEET_HEALTH;

/// The message alert's incremental read, for a test to read its plan (the
/// transcript lookup uses its session/time/event-id index: tests/message_due.rs).
pub const ALERT_MESSAGES_SINCE: &str = crate::alerts::MESSAGES_SINCE;

/// The `nodes` query statement, for a test to inspect its query plan
/// (single seek per node, never a full heartbeat scan: `tests/nodes.rs`).
pub const NODES: &str = crate::nodes::NODES;
/// The `node_members` query statement, for a test to inspect its query plan
/// (single seek per node, never a full heartbeat scan: `tests/nodes.rs`).
pub const NODE_MEMBERS: &str = crate::nodes::MEMBERS;

#[cfg(test)]
mod tests {
    #![allow(clippy::disallowed_methods)]
    use super::{TestDatabase, TestSchema};

    fn exists(name: &str) -> bool {
        let url = std::env::var(super::TEST_DATABASE_URL).expect("the test database");
        let mut client = super::client(&url).expect("connect");
        client
            .query_one(
                "select count(*) from pg_namespace where nspname = $1",
                &[&name],
            )
            .expect("count")
            .get::<_, i64>(0)
            == 1
    }

    /// A case that makes its schema and fails, its guard's `keep_failed` set
    /// to `keep` (not the variable, which parallel tests share) and its url
    /// to `url` when given, run on a thread of its own: the schema's name,
    /// which the case panics with.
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

    /// A failed test's schema goes with its guard as the test unwinds.
    #[test]
    fn a_failed_tests_schema_goes_unless_kept() {
        let name = failed_case(false, None);
        assert!(!exists(&name), "a failed test's schema is dropped");
    }

    /// A failed test's guard whose server never answers (192.0.2.1,
    /// TEST-NET-1, which drops the SYN) gives up connecting: the test
    /// finishes unwinding within seconds, not the OS's TCP timeout. Where a
    /// network refuses the address at once, it passes without showing it.
    #[test]
    fn a_failed_tests_drop_gives_up_on_a_silent_server_within_seconds() {
        let started = std::time::Instant::now();
        failed_case(false, Some("postgres://spawn@192.0.2.1:5432/spawn_test"));
        assert!(
            started.elapsed() < std::time::Duration::from_secs(15),
            "the drop waited {:?}",
            started.elapsed()
        );
    }

    /// A passed test's schema goes with its guard; a failed test's, kept,
    /// stays, and is dropped here by its name.
    #[test]
    fn a_schema_goes_with_a_passed_test_and_stays_after_a_failed_one() {
        let passed = TestSchema::new("guard_passed");
        let name = passed.name().to_string();
        drop(passed.store());
        assert!(exists(&name), "the store made the schema");
        drop(passed);
        assert!(!exists(&name), "a passed test's schema is dropped");

        let name = failed_case(true, None);
        assert!(exists(&name), "a failed test's schema is kept");
        let url = std::env::var(super::TEST_DATABASE_URL).expect("the test database");
        super::client(&url)
            .expect("connect")
            .batch_execute(&format!(
                "drop schema \"{}\" cascade",
                name.replace('"', "\"\"")
            ))
            .expect("drop the kept schema");
    }

    #[test]
    #[should_panic(expected = "a test schema's case is lowercase letters, digits and _")]
    fn a_case_that_is_no_bare_identifier_is_refused() {
        let _ = TestSchema::new("x; drop schema public");
    }

    /// Objective 094: a schema made through the guard carries its comment,
    /// `{"made_at_ms": <ms>}` at the server's clock, and the store's
    /// connection carries its name as `application_name`.
    #[test]
    fn a_schema_made_by_the_guard_carries_its_comment_and_its_session_name() {
        let schema = TestSchema::new("guard_comment");
        let url = std::env::var(super::TEST_DATABASE_URL).expect("the test database");
        let mut client = super::client(&url).expect("connect");
        let before: i64 = client
            .query_one(
                "select floor(extract(epoch from clock_timestamp()) * 1000)::bigint",
                &[],
            )
            .expect("the clock")
            .get(0);
        let store = schema.store();
        let row = client
            .query_one(
                "select obj_description(n.oid, 'pg_namespace'),
                        (select count(*) from pg_stat_activity a
                          where a.application_name = n.nspname::text)
                   from pg_namespace n where n.nspname = $1",
                &[&schema.name()],
            )
            .expect("the schema");
        let comment: String = row.get(0);
        let made: serde_json::Value = serde_json::from_str(&comment).expect("JSON");
        let made_at = made["made_at_ms"].as_i64().expect("made_at_ms");
        assert!(made_at >= before, "{made_at} is at or after {before}");
        assert_eq!(
            made.as_object().map(serde_json::Map::len),
            Some(1),
            "{made}"
        );
        assert_eq!(
            row.get::<_, i64>(1),
            1,
            "the store's session is named after it"
        );
        // A second connection into it keeps the first comment.
        let again = schema.store();
        let kept: String = client
            .query_one(
                "select obj_description(n.oid, 'pg_namespace') from pg_namespace n
                  where n.nspname = $1",
                &[&schema.name()],
            )
            .expect("the schema")
            .get(0);
        assert_eq!(kept, comment);
        drop(again);
        drop(store);
        drop(client);
    }

    #[test]
    fn two_schemas_named_at_once_differ() {
        let first = TestSchema::new("same");
        let second = TestSchema::new("same");
        assert_ne!(first.name(), second.name());
    }

    fn database_exists(admin: &mut postgres::Client, name: &str) -> i64 {
        admin
            .query_one(
                "select count(*) from pg_database where datname = $1",
                &[&name],
            )
            .expect("count databases")
            .get(0)
    }

    fn role_exists(admin: &mut postgres::Client, role: &str) -> i64 {
        admin
            .query_one("select count(*) from pg_roles where rolname = $1", &[&role])
            .expect("count roles")
            .get(0)
    }

    /// A passed test's own database, with the four per-database logins the
    /// migration makes, goes with its guard; the database URL names it and
    /// connects.
    #[test]
    fn a_database_goes_with_a_passed_test_and_its_logins() {
        let database = TestDatabase::new("guard_db");
        let name = database.name().to_string();
        let url = database.url().to_string();
        let store = database.store();
        drop(store);

        let control = std::env::var(super::TEST_DATABASE_URL).expect("the test database");
        let mut admin = super::client(&control).expect("connect to the control server");
        assert_eq!(
            database_exists(&mut admin, &name),
            1,
            "the database was created"
        );
        for base in crate::LOGINS {
            let role = format!("{base}_{name}");
            assert_eq!(
                role_exists(&mut admin, &role),
                1,
                "the migration made {role}"
            );
        }

        let mut own =
            postgres::Client::connect(&url, postgres::NoTls).expect("connect to the own database");
        let current: String = own
            .query_one("select current_database()", &[])
            .expect("current database")
            .get(0);
        assert_eq!(current, name);
        drop(own);

        drop(database);
        assert_eq!(
            database_exists(&mut admin, &name),
            0,
            "the database is dropped"
        );
        for base in crate::LOGINS {
            let role = format!("{base}_{name}");
            assert_eq!(
                role_exists(&mut admin, &role),
                0,
                "the role {role} is dropped"
            );
        }
    }

    /// A failed test's own database goes with its guard as the test unwinds,
    /// exactly as [`TestSchema`]'s does.
    #[test]
    fn a_failed_tests_database_is_dropped_as_it_unwinds() {
        let name = std::thread::spawn(|| {
            let database = TestDatabase::new("guard_db_fail");
            let name = database.name().to_string();
            drop(database.store());
            std::panic::panic_any(name);
        })
        .join()
        .expect_err("the case fails")
        .downcast::<String>()
        .expect("its database's name");
        let control = std::env::var(super::TEST_DATABASE_URL).expect("the test database");
        let mut admin = super::client(&control).expect("connect to the control server");
        assert_eq!(
            database_exists(&mut admin, &name),
            0,
            "a failed test's database is dropped"
        );
    }

    #[test]
    #[should_panic(expected = "a test database's case is lowercase letters, digits and _")]
    fn a_database_case_that_is_no_bare_identifier_is_refused() {
        let _ = TestDatabase::new("x; drop database postgres");
    }

    #[test]
    fn two_databases_named_at_once_differ() {
        let first = TestDatabase::new("same");
        let second = TestDatabase::new("same");
        assert_ne!(first.name(), second.name());
    }
}

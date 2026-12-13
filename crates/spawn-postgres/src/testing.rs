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

/// The test database URL from `SPAWN_TEST_DATABASE_URL`.
///
/// # Panics
///
/// When `SPAWN_TEST_DATABASE_URL` is not set (tests do not skip).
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

    /// A schema name of its own. Not named by the pid alone: in the gate's PID
    /// namespace the pid is the same on every run, and a schema an earlier run
    /// left would be reused.
    #[must_use]
    pub fn schema_name(case: &str) -> String {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.subsec_nanos());
        format!("spawn_test_{}_{nanos:x}_{case}", std::process::id())
    }

    /// Store in a schema of its own, and the schema's guard ([`Schema`]):
    /// dropped when the test passes, kept (and named) when it fails.
    #[must_use]
    pub fn store(case: &str) -> (PostgresStore, Schema) {
        let schema = Schema::new(case);
        let store = schema.store();
        (store, schema)
    }

    /// An owner connection inside the case's schema.
    ///
    /// # Panics
    ///
    /// When the test database cannot be reached or `search_path` cannot be set.
    #[must_use]
    pub fn admin(schema: &str) -> Client {
        let mut client = Client::connect(&url(), NoTls).expect("admin connection");
        client
            .batch_execute(&format!("set search_path to {schema}"))
            .expect("select the schema");
        client
    }

    /// The test URL with `schema` as its search path, as an install's URL
    /// names its schema.
    #[must_use]
    pub fn schema_url(schema: &str) -> String {
        let url = url();
        let separator = if url.contains('?') { '&' } else { '?' };
        format!("{url}{separator}options=-csearch_path%3D{schema}")
    }

    /// The base names of a database's restricted logins, as `migrate` makes
    /// them (`spawn_login_role(<base>)`): every test that lists, drops or
    /// counts a database's logins names all of them, so none is left behind on
    /// the shared server.
    pub const LOGIN_BASES: [&str; 4] = [
        "spawn_supervisor",
        "spawn_reader",
        "spawn_human",
        "spawn_node_gateway",
    ];

    /// This database's role for a restricted login (`spawn_supervisor`,
    /// `spawn_reader`), as the migrated `schema` names it.
    ///
    /// # Panics
    ///
    /// When the test database query fails.
    #[must_use]
    pub fn login(schema: &str, base: &str) -> String {
        admin(schema)
            .query_one("select spawn_login_role($1)", &[&base])
            .expect("the database's login")
            .get(0)
    }

    /// A connection logged in as the database's restricted login `base`
    /// (`spawn_supervisor`, `spawn_reader`, `spawn_human`) in `schema`, by its
    /// own password ([`crate::role_url_with_passfile`]), as an install's login
    /// connects: `session_user` is the login.
    ///
    /// # Panics
    ///
    /// When the role URL cannot be derived or the connection fails.
    #[must_use]
    pub fn as_login(schema: &str, base: &str) -> Client {
        let url = crate::role_url_with_passfile(&schema_url(schema), base, None)
            .expect("the login's URL");
        Client::connect(&url, NoTls).expect("log in as the restricted login")
    }

    /// A random password for a role a test makes: hex, nothing to quote.
    #[must_use]
    pub fn password() -> String {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_nanos());
        format!("{:x}{nanos:x}", std::process::id())
    }

    /// A connection logged in as `role` with `password` (a role the test
    /// made with `login password`), in `schema`.
    ///
    /// # Panics
    ///
    /// When the test URL cannot be parsed or the connection fails.
    #[must_use]
    pub fn connect_as(schema: &str, role: &str, password: &str) -> Client {
        let mut config: postgres::Config = url().parse().expect("the test URL parses");
        config
            .user(role)
            .password(password)
            .options(&format!("-csearch_path={schema}"));
        config.connect(NoTls).expect("log in as the role")
    }

    /// A schema holding the first shape of every table (`tests/first-shapes.sql`),
    /// not migrated yet, and an owner connection in it; the schema is dropped
    /// with its guard, as [`store`]'s is.
    ///
    /// # Panics
    ///
    /// When the test database cannot be reached or the first-shapes SQL fails.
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

    /// Run the schema over `schema` as the owner and return its warnings, but
    /// those about the cluster-wide logins of earlier installs.
    pub fn migrate_warnings(schema: &str) -> Vec<String> {
        let mut warnings = all_migrate_warnings(schema);
        warnings.retain(|warning| !warning.contains("from an earlier install"));
        warnings
    }

    /// Run the schema over `schema` as the owner and return all its warnings.
    ///
    /// # Panics
    ///
    /// When the test database cannot be reached or migration fails.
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

/// Coordination-record builders for database integration tests, built from the
/// golden `spawn-context-v1` vectors and rebound to a case's own tasks/missions.
pub mod coord {
    use postgres::Client;
    use spawn_core::coord::{
        Canonical, FileLockLease, HandoffPacket, LeaseMode, LeasePath, RepoPath, TaskContract, Text,
    };

    use crate::PostgresStore;

    const CONTRACT: &[u8] =
        include_bytes!("../../spawn-core/testdata/context-v1/task-contract.ctx");

    /// The golden handoff packet (task 612).
    pub const PACKET: &[u8] =
        include_bytes!("../../spawn-core/testdata/context-v1/handoff-packet.ctx");

    /// A lease of `path` held `mode`: a directory when `path` ends in `/`,
    /// else a file.
    ///
    /// # Panics
    ///
    /// When `path` is not a valid repository path.
    #[must_use]
    pub fn lease(path: &str, mode: LeaseMode) -> FileLockLease {
        let (root, dir) = path
            .strip_suffix('/')
            .map_or((path, false), |root| (root, true));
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

    /// The golden contract, rebound: revision `revision` of `task`'s contract
    /// in `mission`, on `source`, holding `leases`.
    ///
    /// # Panics
    ///
    /// When `source` is not valid bounded text.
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

    /// The golden packet, rebound: task `task`'s handoff sealed under `under`.
    ///
    /// # Panics
    ///
    /// When `under` cannot be canonicalized.
    #[must_use]
    pub fn sealed(task: i64, under: &TaskContract) -> HandoffPacket {
        let mut packet = HandoffPacket::decode(PACKET).expect("the golden packet");
        packet.task = task;
        packet.contract = under.digest().expect("a digest");
        packet
    }

    /// Report the delivered `task` as its worker's turn would.
    ///
    /// # Panics
    ///
    /// When the store queries fail.
    #[must_use]
    pub fn report(store: &PostgresStore, task: i64) -> bool {
        match store.task_contract_held(task).expect("its contract") {
            Some(held) => store
                .task_reported_handoff(&sealed(task, &held.contract))
                .expect("a sealed report"),
            None => store.task_reported(task, "done").expect("a report"),
        }
    }

    /// `record`'s canonical text, as the SQL writers take it.
    ///
    /// # Panics
    ///
    /// When `record` cannot be canonically encoded as UTF-8.
    #[must_use]
    pub fn text<R: Canonical>(record: &R) -> String {
        String::from_utf8(record.encode().expect("encodes")).expect("UTF-8")
    }

    /// `spawn_task_contract` on `client`, past the store's checks.
    ///
    /// # Errors
    ///
    /// Returns the PostgreSQL error when `spawn_task_contract` refuses the record.
    pub fn contract_on(
        client: &mut Client,
        contract: &TaskContract,
    ) -> Result<i64, postgres::Error> {
        client
            .query_one("select spawn_task_contract($1)", &[&text(contract)])
            .map(|row| row.get(0))
    }

    /// A refusal's SQLSTATE and message.
    ///
    /// # Panics
    ///
    /// When `error` is not a database error.
    #[must_use]
    pub fn refusal(error: &postgres::Error) -> (String, String) {
        let db = error.as_db_error().expect("a refusal of the database");
        (db.code().code().to_string(), db.message().to_string())
    }
}

/// The variable that names the test database.
pub(crate) const TEST_DATABASE_URL: &str = "SPAWN_TEST_DATABASE_URL";

/// The variable that keeps a failed test's schema for debugging: only the
/// value `1` keeps it; unset, or any other value, drops it.
const KEEP_FAILED: &str = "SPAWN_TEST_KEEP_FAILED";

/// How long the drop's connection waits for the server: a failing test's
/// guard connects as it unwinds, and a server that never answers would
/// otherwise hold it for the OS's TCP timeout (about 2 min).
const CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// The cleanup drop's lock wait, as for [`TestSchema`].
const DROP_LOCK_TIMEOUT: &str = "5s";

/// The cleanup drop's whole-statement bound. `lock_timeout` bounds lock waits
/// only; `DROP DATABASE ... WITH (FORCE)` also waits on PostgreSQL's
/// ProcSignalBarrier, which a backend blocked sending to a client that reads
/// nothing (a LISTEN left undrained, a result whose client stopped reading)
/// never absorbs. Unbounded, that wait ran 19 minutes on the shared test
/// server on 2026-11-19 and held every gate. `scripts/blackbox/scenario-db.sh`
/// bounds the same statement with `statement_timeout` (default 60 s); the
/// guard does the same on its cleanup connection. Past the bound the drop
/// fails, the database is named on stderr and left for the `spawn_db_` sweep
/// (`rsi/scenarios/check-tests.sh`), so cleanup never hangs a test binary or
/// a gate.
const DROP_STATEMENT_TIMEOUT: &str = "60s";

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

/// Migrate `store` with `maintenance_db` as the server's maintenance
/// database, where the migration lock is taken: a test names the target
/// database itself, as an install whose database is `postgres` migrates.
///
/// # Errors
///
/// As [`PostgresStore::migrate`].
pub fn migrate_with_maintenance_db(
    store: &PostgresStore,
    maintenance_db: &str,
) -> Result<(), spawn_core::port::StoreError> {
    store.migrate_in(maintenance_db)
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
/// are dropped first (a guard declared first is dropped last). The per-database
/// URL is built and validated before the database is created, and carries the
/// control login's resolved credentials explicitly (a passfile line is keyed
/// by the control database name, so it would not match the fresh `spawn_db_*`
/// name). The drop runs `SET lock_timeout` and `SET statement_timeout` (the
/// latter bounds the ProcSignalBarrier wait `lock_timeout` does not), then
/// `DROP DATABASE ... WITH (FORCE)` to terminate connections a detached
/// worker still holds, then drops the four roles; every cleanup failure is
/// reported on stderr, never panicked on (a panic while a failing test
/// unwinds would abort the test binary). A database the bounded drop could
/// not remove is named and left for the `spawn_db_` sweep.
#[derive(Debug)]
pub struct TestDatabase {
    name: String,
    /// The control URL the guard was made from, with the resolved credentials
    /// embedded: used to create and to drop. Never printed.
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
    /// role names, the per-database URL cannot be built/validated, or the
    /// database cannot be created (the test login needs `CREATEDB`, as the
    /// per-test databases in `tests/roles.rs` already require).
    #[allow(clippy::disallowed_methods)]
    pub fn new(case: &str) -> Self {
        let keep_failed = std::env::var(KEEP_FAILED).is_ok_and(|value| value == "1");
        let control = std::env::var(TEST_DATABASE_URL).unwrap_or_else(|_| {
            panic!("{TEST_DATABASE_URL} must point at a disposable database; tests do not skip")
        });
        Self::create(case, keep_failed, &control, test_passfile().as_deref())
    }

    /// Build the guard with an explicit `keep_failed`, control URL and
    /// passfile. The tests use this to pin the keep flag (the ambient
    /// `SPAWN_TEST_KEEP_FAILED` is shared by parallel tests) and to exercise
    /// passfile credential carry-forward with a private passfile.
    ///
    /// Order is deliberate: the per-database URL is computed and validated
    /// first, so a URL or credential failure panics before `CREATE DATABASE`
    /// and leaks nothing; the database is created next; the guard value is
    /// constructed immediately after, so its [`Drop`] owns the new database
    /// even if a later statement failed.
    fn create(
        case: &str,
        keep_failed: bool,
        control: &str,
        passfile: Option<&std::path::Path>,
    ) -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        assert!(
            !case.is_empty()
                && case
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_'),
            "a test database's case is lowercase letters, digits and _: {case:?}"
        );
        let ordinal = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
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
        // Validate the rewritten URL (and resolve the credentials) BEFORE the
        // database exists: a failure here must not leave a `spawn_db_*`
        // database with no guard to drop it.
        let urls = database_urls(control, &name, passfile)
            .expect("the new database's URL keeps the server and carries the credentials");
        let mut admin =
            client(&urls.control).expect("connect to the test server to create a database");
        admin
            .batch_execute(&format!("create database {name}"))
            .expect("create the test database");
        Self {
            name,
            control_url: crate::SecretString::new(urls.control),
            url: crate::SecretString::new(urls.database),
            keep_failed,
        }
    }

    /// The database's name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// A URL to this database: the control URL's scheme, resolved credentials,
    /// host, port and parameters, with the database replaced and the password
    /// carried inline (never printed: it may hold a password).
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
            teardown_database(&mut admin, &self.name, DROP_STATEMENT_TIMEOUT)
        });
        match cleaned {
            // The database drop failed (a statement timeout included): name it
            // and leave it to the automatic `spawn_db_` sweep. Never panic.
            Err(error) => eprintln!(
                "cannot drop the test database {} (bounded by {DROP_STATEMENT_TIMEOUT} \
                 statement_timeout; it is left for the `spawn_db_` sweep): {error}",
                self.name
            ),
            Ok(role_errors) => {
                // The database is gone; a role drop can still fail (the admin
                // connection died, or the role holds a cluster-wide grant).
                // Report every one instead of discarding it: the four logins
                // are cluster-wide and must not leak silently.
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

/// Render a `postgres::Error` with the server's own message and SQLSTATE:
/// the sync crate's `Display` is only `"db error"`, which would hide the
/// `canceling statement due to statement timeout` reason the review asks to
/// report on stderr and would make the timeout test unable to see the path.
fn error_text(error: &postgres::Error) -> String {
    match error.as_db_error() {
        Some(db_error) => format!(
            "{} (SQLSTATE {})",
            db_error.message(),
            db_error.code().code()
        ),
        None => error.to_string(),
    }
}

/// Drop a guard's database and its four per-database logins on `admin`.
///
/// The cleanup connection runs under both [`DROP_LOCK_TIMEOUT`] (bounds lock
/// waits) and `statement_timeout` given by `statement_timeout` (the guard
/// passes [`DROP_STATEMENT_TIMEOUT`]; tests pass a short value to exercise
/// the bound). `DROP DATABASE ... WITH (FORCE)` terminates backends still
/// using the database and then waits on the ProcSignalBarrier; the statement
/// timeout is what bounds that wait. A database-drop error is returned early
/// (the database and roles are left for the sweep); role-drop errors are
/// collected and returned so the caller can report them.
fn teardown_database(
    admin: &mut postgres::Client,
    name: &str,
    statement_timeout: &str,
) -> Result<Vec<String>, String> {
    // Separate simple-query calls: DROP DATABASE cannot run inside a
    // multi-statement implicit transaction. The SETs are session-local to
    // this cleanup connection.
    admin
        .batch_execute(&format!("set lock_timeout = '{DROP_LOCK_TIMEOUT}'"))
        .map_err(|error| error_text(&error))?;
    admin
        .batch_execute(&format!("set statement_timeout = '{statement_timeout}'"))
        .map_err(|error| error_text(&error))?;
    admin
        .batch_execute(&format!("drop database if exists {name} with (force)"))
        .map_err(|error| format!("drop database {name}: {}", error_text(&error)))?;
    // The migration made one cluster-wide login per base name, named after
    // this database by `spawn_login_role`; drop them so repeated runs do not
    // accumulate roles on the shared test server. The force drop above
    // terminated any backend still using them and removed the privileges
    // recorded inside this database.
    let mut role_errors = Vec::new();
    for base in crate::LOGINS {
        let role = format!("{base}_{name}");
        if let Err(error) = admin.batch_execute(&format!("drop role if exists {role}")) {
            role_errors.push(format!("{role}: {}", error_text(&error)));
        }
    }
    Ok(role_errors)
}

/// The control and guard-database URLs for a [`TestDatabase`], both carrying
/// the resolved login credentials explicitly.
struct DatabaseUrls {
    control: String,
    database: String,
}

/// Resolve the control URL's effective credentials (URL userinfo, or the
/// passfile's password matched against the control database) and rewrite the
/// URL to name `db`, preserving scheme, the raw host:port authority (percent-
/// encoded Unix-socket directories and IPv6 brackets included) and the other
/// query parameters. The new URL is read back with the driver and checked
/// against the resolved config.
fn database_urls(
    control: &str,
    db: &str,
    passfile: Option<&std::path::Path>,
) -> Result<DatabaseUrls, String> {
    let resolved = crate::passfile::config(control, passfile).map_err(|error| error.to_string())?;
    let control_url = rewrite_url(control, None, &resolved)?;
    let database_url = rewrite_url(control, Some(db), &resolved)?;
    Ok(DatabaseUrls {
        control: control_url,
        database: database_url,
    })
}

/// Rewrite a `scheme://...` URL's database path to `db` (`None` materializes
/// the resolved control database into the path) and normalize its userinfo to
/// the resolved config's user and password (percent-encoded). The raw
/// authority's host:port part is
/// preserved verbatim, so a percent-encoded socket directory such as
/// `%2Ftmp%2Fsodsock` stays in the host. Query pairs for `dbname`, `user`
/// and `password` are dropped because those parts are normalized into the
/// path and userinfo; every other parameter is kept.
fn rewrite_url(raw: &str, db: Option<&str>, resolved: &postgres::Config) -> Result<String, String> {
    let (scheme, rest) = raw
        .split_once("://")
        .ok_or_else(|| "the test URL must be scheme://...".to_string())?;
    // The authority ends at the first literal '/', '?' or '#'. Percent-encoded
    // socket directories (%2F) are not literal slashes and stay in the host.
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    let tail = &rest[authority_end..];
    // Userinfo ends at the last literal '@'; a literal '@' in userinfo is
    // percent-encoded (%40), so the last '@' is the separator.
    let hostport = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);

    let mut authority_out = String::new();
    if let Some(user) = resolved.get_user().filter(|user| !user.is_empty()) {
        authority_out.push_str(&percent_encode_userinfo(user));
        if let Some(password) = resolved.get_password() {
            let password = String::from_utf8_lossy(password);
            if !password.is_empty() {
                authority_out.push(':');
                authority_out.push_str(&percent_encode_userinfo(&password));
            }
        }
        authority_out.push('@');
    }
    authority_out.push_str(hostport);

    let path = match db {
        Some(db) => format!("/{db}"),
        // The control rewrite must name the resolved control database in the
        // path: the driver gives a `?dbname=` query pair precedence over the
        // path, and that pair is stripped from the rebuilt query below.
        // Keeping the raw path would therefore lose the control database for
        // URLs whose database comes only from `?dbname=` (no path) or whose
        // path is overridden by the query.
        None => match resolved.get_dbname().filter(|name| !name.is_empty()) {
            Some(name) => format!("/{name}"),
            None => tail.split('?').next().unwrap_or("").to_string(),
        },
    };
    let mut rebuilt = format!("{scheme}://{authority_out}{path}");
    if let Some(query) = tail.find('?').map(|index| &tail[index + 1..]) {
        let kept: Vec<&str> = query
            .split('&')
            .filter(|pair| {
                !pair.is_empty()
                    && !pair.starts_with("dbname=")
                    && !pair.starts_with("user=")
                    && !pair.starts_with("password=")
            })
            .collect();
        if !kept.is_empty() {
            rebuilt.push('?');
            rebuilt.push_str(&kept.join("&"));
        }
    }

    let parsed: postgres::Config = rebuilt
        .parse()
        .map_err(|error: postgres::Error| error.to_string())?;
    // Owned so the `db` argument's lifetime and the resolved config's
    // borrow never have to unify.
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

/// Percent-encode a userinfo component per RFC 3986: unreserved bytes
/// (`A-Za-z0-9-._~`) stay literal; every other byte becomes `%XX` uppercase.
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

    /// Panic-safe release for the item-1 test's row-lock holder thread:
    /// setting the stop flag and joining closes the holder's transaction. A
    /// leaked `idle in transaction` holder holds a snapshot that blocks
    /// parallel tests' `CREATE INDEX CONCURRENTLY`; that migration holds the
    /// cluster-wide migration advisory lock, convoying every other database
    /// test in the parallel binary (observed as a ten-minute hang).
    struct HolderGuard {
        stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
        holder: Option<std::thread::JoinHandle<()>>,
    }

    impl HolderGuard {
        fn release(mut self) {
            self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
            if let Some(holder) = self.holder.take() {
                let _ = holder.join();
            }
        }
    }

    impl Drop for HolderGuard {
        fn drop(&mut self) {
            self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
            if let Some(holder) = self.holder.take() {
                let _ = holder.join();
            }
        }
    }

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
    /// exactly as [`TestSchema`]'s does. The keep flag is pinned to `false`
    /// via [`TestDatabase::create`] rather than read from the ambient
    /// `SPAWN_TEST_KEEP_FAILED`, which parallel tests and a proof run may set
    /// to `1` (review item 5).
    #[test]
    fn a_failed_tests_database_is_dropped_as_it_unwinds() {
        let control = std::env::var(super::TEST_DATABASE_URL).expect("the test database");
        let passfile = super::test_passfile();
        let thread_control = control.clone();
        let name = std::thread::spawn(move || {
            let database =
                TestDatabase::create("guard_db_fail", false, &thread_control, passfile.as_deref());
            let name = database.name().to_string();
            drop(database.store());
            std::panic::panic_any(name);
        })
        .join()
        .expect_err("the case fails")
        .downcast::<String>()
        .expect("its database's name");
        let mut admin = super::client(&control).expect("connect to the control server");
        assert_eq!(
            database_exists(&mut admin, &name),
            0,
            "a failed test's database is dropped even with the ambient keep flag"
        );
        for base in crate::LOGINS {
            let role = format!("{base}_{name}");
            assert_eq!(
                role_exists(&mut admin, &role),
                0,
                "the failed test's roles are dropped: {role}"
            );
        }
    }

    /// The explicit keep flag passed to [`TestDatabase::create`] is honored:
    /// a panicking case with `keep_failed = true` leaves the database and
    /// roles for inspection; the test then runs the bounded teardown itself.
    #[test]
    fn an_explicit_keep_failed_true_keeps_a_failed_database() {
        let control = std::env::var(super::TEST_DATABASE_URL).expect("the test database");
        let passfile = super::test_passfile();
        let thread_control = control.clone();
        let name = std::thread::spawn(move || {
            let database =
                TestDatabase::create("guard_db_keep", true, &thread_control, passfile.as_deref());
            let name = database.name().to_string();
            drop(database.store());
            std::panic::panic_any(name);
        })
        .join()
        .expect_err("the case fails")
        .downcast::<String>()
        .expect("its database's name");
        let mut admin = super::client(&control).expect("connect to the control server");
        assert_eq!(
            database_exists(&mut admin, &name),
            1,
            "keep_failed=true leaves the failed test's database"
        );
        let role_errors =
            super::teardown_database(&mut admin, &name, "30s").expect("the kept db is removable");
        assert!(
            role_errors.is_empty(),
            "the kept database's roles drop cleanly: {role_errors:?}"
        );
        assert_eq!(database_exists(&mut admin, &name), 0);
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

    /// A unique path under the system temp dir for a test's private file.
    fn unique_temp_path(label: &str, suffix: &str) -> std::path::PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_nanos());
        std::env::temp_dir().join(format!(
            "spawn-{label}-{}-{nanos:x}{suffix}",
            std::process::id()
        ))
    }

    /// RAII owner of a test's private passfile directory: the directory and
    /// its 0600 passfile are removed when the guard leaves scope, including
    /// when an assertion panics and the test unwinds. Construct it (which
    /// creates the directory) BEFORE writing the password file.
    #[must_use = "bind the guard to a variable; the directory is removed on drop"]
    struct TempPassDir {
        path: std::path::PathBuf,
    }

    impl TempPassDir {
        fn new(label: &str) -> Self {
            let path = unique_temp_path(label, ".d");
            std::fs::create_dir_all(&path).expect("create the passfile directory");
            Self { path }
        }

        fn join(&self, name: &str) -> std::path::PathBuf {
            self.path.join(name)
        }
    }

    impl Drop for TempPassDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    /// Remove every password from a test control URL so the passfile is the
    /// sole credential source: the userinfo password
    /// (`scheme://user:password@host/...`) and a query `password=...` pair,
    /// matching the normalization the production `rewrite_url` performs. A
    /// literal `:` separating user from password is the first unescaped colon
    /// in the userinfo; encoded colons are `%3A` and stay untouched. All
    /// other query pairs are preserved.
    fn strip_userinfo_password(url: &str) -> String {
        let (scheme, rest) = url.split_once("://").expect("a scheme:// URL");
        let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        let authority = &rest[..end];
        let tail = &rest[end..];
        let authority_out = match authority.rsplit_once('@') {
            Some((userinfo, hostport)) => match userinfo.find(':') {
                Some(colon) => format!("{}@{hostport}", &userinfo[..colon]),
                None => authority.to_string(),
            },
            None => authority.to_string(),
        };
        // Keep the path part (everything before the first '?') and drop
        // `password=` query pairs, exactly as rewrite_url filters its query.
        let (path_part, query) = match tail.find('?') {
            Some(index) => (&tail[..index], Some(&tail[index + 1..])),
            None => (tail, None),
        };
        let mut stripped = format!("{scheme}://{authority_out}{path_part}");
        if let Some(query) = query {
            let kept: Vec<&str> = query
                .split('&')
                .filter(|pair| !pair.is_empty() && !pair.starts_with("password="))
                .collect();
            if !kept.is_empty() {
                stripped.push('?');
                stripped.push_str(&kept.join("&"));
            }
        }
        stripped
    }

    /// Round-3 finding 3: the passfile-only control URL must strip BOTH the
    /// userinfo password and a query `password=` pair, while keeping the user,
    /// database and unrelated query parameters; each stripped form reads back
    /// through `postgres::Config` with no password.
    #[test]
    fn strip_userinfo_password_removes_userinfo_and_query_passwords() {
        let via_userinfo =
            strip_userinfo_password("postgres://u:secret@host:5432/spawn_test?sslmode=disable");
        assert_eq!(
            via_userinfo,
            "postgres://u@host:5432/spawn_test?sslmode=disable"
        );
        let cfg: postgres::Config = via_userinfo
            .parse()
            .expect("the userinfo-stripped URL parses");
        assert!(cfg.get_password().is_none());
        assert_eq!(cfg.get_user(), Some("u"));
        assert_eq!(cfg.get_dbname(), Some("spawn_test"));
        assert_eq!(cfg.get_ports(), &[5432]);

        let via_query = strip_userinfo_password(
            "postgres://u@host/spawn_test?password=qsecret&sslmode=disable",
        );
        assert_eq!(via_query, "postgres://u@host/spawn_test?sslmode=disable");
        let cfg: postgres::Config = via_query.parse().expect("the query-stripped URL parses");
        assert!(cfg.get_password().is_none());
        assert_eq!(cfg.get_user(), Some("u"));
        assert_eq!(cfg.get_dbname(), Some("spawn_test"));

        let query_only = strip_userinfo_password("postgres://u@host/spawn_test?password=qsecret");
        assert_eq!(query_only, "postgres://u@host/spawn_test");
        let cfg: postgres::Config = query_only
            .parse()
            .expect("the query-only-stripped URL parses");
        assert!(cfg.get_password().is_none());

        let both = strip_userinfo_password("postgres://u:p@host/db?password=pw&sslmode=disable");
        assert_eq!(both, "postgres://u@host/db?sslmode=disable");
        let cfg: postgres::Config = both.parse().expect("the both-stripped URL parses");
        assert!(cfg.get_password().is_none());
        assert_eq!(cfg.get_user(), Some("u"));
        assert_eq!(cfg.get_dbname(), Some("db"));
    }

    /// Review item 1: a `DROP DATABASE ... WITH (FORCE)` blocked on a held
    /// `pg_database` row lock is cancelled by the cleanup connection's
    /// `statement_timeout` (the test passes `1s`, ahead of the helper's 5s
    /// `lock_timeout`). `teardown_database` returns the error promptly, the
    /// error names the statement-timeout path and the database, and the
    /// database is left in place for the `spawn_db_` sweep instead of hanging
    /// the test binary. Once the holder releases the lock, the same bounded
    /// teardown removes the database.
    ///
    /// The rarer real-world blocker — a backend stuck sending a huge result
    /// to a client that stopped reading (`ClientWrite`, never absorbing the
    /// ProcSignalBarrier) — was also reproduced against the scratch cluster
    /// with a raw wire client; in this environment `FORCE` killed that
    /// backend in ~0.14s, so the statement bound is the safety net for the
    /// recorded 19-minute barrier wait. The row-lock case deterministically
    /// exercises the same `statement_timeout` cancellation path.
    #[test]
    fn a_timed_out_database_drop_is_bounded_and_leaves_it_for_the_sweep() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::{Arc, mpsc};
        use std::time::{Duration, Instant};

        let control = std::env::var(super::TEST_DATABASE_URL).expect("the test database");
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.subsec_nanos());
        let name = format!("spawn_db_t1_{}_{nanos:x}", std::process::id());
        let mut admin = super::client(&control).expect("admin connect");
        admin
            .batch_execute(&format!("create database {name}"))
            .expect("create the probe database");

        // A holder keeps an open transaction with `SELECT ... FOR UPDATE` on
        // the database's pg_database row: DROP DATABASE deletes that row and
        // must wait for the row lock (the probe showed the cancellation
        // CONTEXT is `while updating tuple ... in relation "pg_database"`).
        let (locked_tx, locked_rx) = mpsc::channel::<Result<(), String>>();
        let stop = Arc::new(AtomicBool::new(false));
        let holder_stop = Arc::clone(&stop);
        let holder_control = control.clone();
        let holder_name = name.clone();
        let holder = std::thread::spawn(move || {
            let mut holder = match super::client(&holder_control) {
                Ok(client) => client,
                Err(error) => {
                    let _ = locked_tx.send(Err(error));
                    return;
                }
            };
            if let Err(error) = holder.batch_execute("begin") {
                let _ = locked_tx.send(Err(error.to_string()));
                return;
            }
            if let Err(error) = holder.query_one(
                "select oid from pg_database where datname = $1 for update",
                &[&holder_name],
            ) {
                let _ = locked_tx.send(Err(error.to_string()));
                return;
            }
            let _ = locked_tx.send(Ok(()));
            while !holder_stop.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(20));
            }
            // The client drops here, closing the connection and releasing
            // the row lock.
        });
        locked_rx
            .recv_timeout(Duration::from_secs(15))
            .expect("the holder reported its lock state")
            .expect("the holder locked the pg_database row");

        // The module-level `HolderGuard` releases the holder (stop flag plus
        // join, closing its transaction) on the explicit `release()` before
        // the retry drop and during unwinding if an assertion fails first.
        let holder_guard = HolderGuard {
            stop: Arc::clone(&stop),
            holder: Some(holder),
        };

        let started = Instant::now();
        let timed = super::teardown_database(&mut admin, &name, "1s");
        let elapsed = started.elapsed();
        let error = timed.expect_err("the 1s statement bound cancels the blocked drop");
        eprintln!("item1 evidence: blocked DROP DATABASE returned after {elapsed:?} with: {error}");
        assert!(
            error.contains("statement timeout"),
            "the statement_timeout path must be reached before the 5s lock_timeout: {error}"
        );
        assert!(
            elapsed < Duration::from_secs(15),
            "the bounded drop returned after {elapsed:?}, not at the 1s bound"
        );
        assert_eq!(
            database_exists(&mut admin, &name),
            1,
            "a timed-out drop leaves the database for the sweep"
        );

        // Release the row lock (and close the holder transaction) before the
        // retry drop. On a panic above, the guard's Drop performs the same
        // release during unwinding.
        holder_guard.release();
        let role_errors = super::teardown_database(&mut admin, &name, "30s")
            .expect("the drop succeeds once the blocker releases the lock");
        assert!(
            role_errors.is_empty(),
            "the raw probe database has no per-database roles: {role_errors:?}"
        );
        assert_eq!(
            database_exists(&mut admin, &name),
            0,
            "the retry with the blocker gone drops the database"
        );
    }

    /// Review item 2: an unparseable control URL makes `create` fail while
    /// building the per-database URL, before `CREATE DATABASE` runs; the
    /// panic names the URL step and no guard (hence no orphan database) is
    /// produced.
    #[test]
    fn an_invalid_control_url_fails_before_the_database_is_created() {
        let panic = std::panic::catch_unwind(|| {
            let _ = TestDatabase::create("guard_bad_url", false, "", None);
        });
        let message = panic
            .expect_err("URL validation failure panics")
            .downcast::<String>()
            .map_or_else(|_| "a non-string panic payload".to_string(), |value| *value);
        assert!(
            message.contains("the new database's URL keeps the server and carries the credentials"),
            "the panic must come from the pre-create URL validation: {message}"
        );
    }

    /// Review items 2 and 3 (mechanism, no live cluster needed): a password
    /// the control URL lacks is resolved from a mode-0600 passfile line keyed
    /// to the CONTROL database (`spawn_sod_test`); the rewritten
    /// per-database URL carries that password inline, percent-encoded, names
    /// the new `spawn_db_*` database and preserves the percent-encoded Unix
    /// socket host and port. Re-resolving passfile credentials through the new
    /// URL keeps the inline password (an exact-control-db pgpass line would
    /// not match the new database name).
    #[test]
    fn database_urls_carry_the_resolved_passfile_credentials() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir_guard = TempPassDir::new("db-url-pf");
        let pf = dir_guard.join("pgpass");
        // The password contains '@', ':' and '/': the ':' is passfile-escaped
        // (`\:` decodes to ':'), and userinfo encoding must percent-encode all
        // three special bytes.
        std::fs::write(
            &pf,
            "/tmp/sodsock:55471:spawn_sod_test:tiger:p@ss\\:word/1\n",
        )
        .expect("write the private passfile");
        std::fs::set_permissions(&pf, std::fs::Permissions::from_mode(0o600)).expect("chmod 600");

        let control = "postgres://tiger@%2Ftmp%2Fsodsock:55471/spawn_sod_test?sslmode=disable";
        let urls = super::database_urls(control, "spawn_db_pf_pure_case", Some(&pf))
            .expect("the URLs build from the passfile-resolved credentials");
        assert!(
            urls.database.contains(
                "tiger:p%40ss%3Aword%2F1@%2Ftmp%2Fsodsock:55471/spawn_db_pf_pure_case?sslmode=disable"
            ),
            "the password must be carried inline and percent-encoded: {}",
            urls.database
        );

        let cfg: postgres::Config = urls.database.parse().expect("the new URL parses");
        assert_eq!(cfg.get_user(), Some("tiger"));
        assert_eq!(cfg.get_dbname(), Some("spawn_db_pf_pure_case"));
        assert_eq!(
            cfg.get_hosts(),
            &[postgres::config::Host::Unix(std::path::PathBuf::from(
                "/tmp/sodsock"
            ))]
        );
        assert_eq!(cfg.get_ports(), &[55471]);
        assert_eq!(cfg.get_password(), Some(b"p@ss:word/1".as_slice()));

        let control_cfg: postgres::Config = urls.control.parse().expect("the control URL parses");
        assert_eq!(control_cfg.get_dbname(), Some("spawn_sod_test"));
        assert_eq!(control_cfg.get_password(), Some(b"p@ss:word/1".as_slice()));

        let again = crate::passfile::config(&urls.database, Some(&pf))
            .expect("passfile resolution through the new URL");
        assert_eq!(
            again.get_password(),
            Some(b"p@ss:word/1".as_slice()),
            "the inline password must survive passfile re-resolution"
        );
    }

    /// Round-3 finding 1: a control URL whose database is named by a
    /// `?dbname=` query pair — with no path at all, or with a path the query
    /// overrides — must rewrite to a control URL that materializes the
    /// resolved control database in its path and passes the read-back
    /// validation on dbname, user, host, port and password. The per-database
    /// URL still names the fresh `spawn_db_*` database.
    #[test]
    fn control_url_dbname_query_is_materialized_into_the_control_path() {
        for raw in [
            "postgres://u:p@host?dbname=spawn_test",
            "postgres://u:p@host/other?dbname=spawn_test",
        ] {
            let urls = super::database_urls(raw, "spawn_db_qdb_case", None)
                .expect("the URLs build from the ?dbname= control URL");
            let control: postgres::Config = urls
                .control
                .parse()
                .expect("the rewritten control URL parses");
            assert_eq!(
                control.get_dbname(),
                Some("spawn_test"),
                "control read-back dbname for raw URL {raw} (rewritten {})",
                urls.control
            );
            assert_eq!(
                control.get_user(),
                Some("u"),
                "control user for raw URL {raw}"
            );
            assert_eq!(
                control.get_hosts(),
                &[postgres::config::Host::Tcp(String::from("host"))],
                "control host for raw URL {raw}"
            );
            assert_eq!(
                control.get_ports(),
                &[5432],
                "control port for raw URL {raw}"
            );
            assert_eq!(
                control.get_password(),
                Some(b"p".as_slice()),
                "control password for raw URL {raw}"
            );

            let database: postgres::Config = urls
                .database
                .parse()
                .expect("the rewritten database URL parses");
            assert_eq!(database.get_dbname(), Some("spawn_db_qdb_case"));
            assert_eq!(database.get_user(), Some("u"));
            assert_eq!(
                database.get_hosts(),
                &[postgres::config::Host::Tcp(String::from("host"))]
            );
            assert_eq!(database.get_ports(), &[5432]);
            assert_eq!(database.get_password(), Some(b"p".as_slice()));
        }
    }

    /// Review item 3 end to end against the live test cluster: take the
    /// ambient control credentials, write them into a private 0600 passfile
    /// keyed to the control target, strip the password from the control URL
    /// (the documented pgpass-only setup), and make the guard through that
    /// passfile. The guard's URL must carry the credentials inline;
    /// `store()` migrates; the derived `spawn_node_gateway_<db>` role URL
    /// (whose password derives from the carried owner password) connects as
    /// exactly that role; and the guard drops the database and all four
    /// cluster-wide roles. When the ambient URL already has no password and
    /// no passfile supplies one, the pure mechanism test above covers the
    /// code path and this test returns without asserting.
    #[test]
    fn a_passfile_only_control_url_carries_credentials_into_the_own_database() {
        use std::os::unix::fs::PermissionsExt as _;

        let ambient = std::env::var(super::TEST_DATABASE_URL).expect("the test database");
        let ambient_passfile = super::test_passfile();
        let resolved = crate::passfile::config(&ambient, ambient_passfile.as_deref())
            .expect("resolve the ambient control URL");
        let Some(password) = resolved.get_password().filter(|bytes| !bytes.is_empty()) else {
            eprintln!(
                "{} has no password even via its passfile; the pure passfile-carry test covers \
                 the credential carry-forward",
                super::TEST_DATABASE_URL
            );
            return;
        };
        let user = resolved
            .get_user()
            .filter(|value| !value.is_empty())
            .map_or_else(|| whoami::username().expect("the OS user"), str::to_string);
        let port = resolved.get_ports().first().copied().unwrap_or(5432);
        let database_name = resolved
            .get_dbname()
            .filter(|value| !value.is_empty())
            .map_or_else(|| user.clone(), str::to_string);
        let host_field = match resolved.get_hosts().first() {
            Some(postgres::config::Host::Tcp(host)) => host.clone(),
            Some(postgres::config::Host::Unix(path)) => path.display().to_string(),
            None => "localhost".to_string(),
        };

        // The RAII guard exists before the password file is written and removes
        // the directory (passfile included) on scope exit or panic unwind.
        let dir_guard = TempPassDir::new("db-pf-e2e");
        let pf = dir_guard.join("pgpass");
        let escape = |value: &str| value.replace('\\', "\\\\").replace(':', "\\:");
        let password_text = String::from_utf8_lossy(password).into_owned();
        let line = format!(
            "{}:{port}:{}:{}:{}\n",
            escape(&host_field),
            escape(&database_name),
            escape(&user),
            escape(&password_text)
        );
        std::fs::write(&pf, line).expect("write the private passfile");
        std::fs::set_permissions(&pf, std::fs::Permissions::from_mode(0o600)).expect("chmod 600");

        let control_no_password = strip_userinfo_password(&ambient);
        let stripped: postgres::Config = control_no_password
            .parse()
            .expect("the stripped control URL parses");
        assert!(
            stripped.get_password().is_none(),
            "the simulated passfile-only control URL starts without a password"
        );

        let database = TestDatabase::create("guard_pf", false, &control_no_password, Some(&pf));
        let name = database.name().to_string();
        let own_config: postgres::Config = database.url().parse().expect("the guard URL parses");
        assert_eq!(own_config.get_user(), Some(user.as_str()));
        assert_eq!(own_config.get_dbname(), Some(name.as_str()));
        // Compare without `assert_eq!`: its failure output would print the
        // resolved ambient password bytes into captured test logs.
        assert!(
            own_config.get_password() == Some(password),
            "resolved password mismatch (redacted)"
        );

        let store = database.store();
        drop(store);

        let gateway_base = crate::remote_jobs::GATEWAY_LOGIN;
        let role_url = crate::role_url_with_passfile(database.url(), gateway_base, None)
            .expect("the derived gateway login URL is built from the carried owner password");
        let mut role_client = postgres::Client::connect(&role_url, postgres::NoTls)
            .expect("the per-database gateway role connects with its derived password");
        let current_user: String = role_client
            .query_one("select current_user", &[])
            .expect("read current_user")
            .get(0);
        assert_eq!(current_user, format!("{gateway_base}_{name}"));
        drop(role_client);

        drop(database);
        let mut admin = super::client(&ambient).expect("the ambient admin connects");
        assert_eq!(
            database_exists(&mut admin, &name),
            0,
            "the guard dropped the passfile-made database"
        );
        for base in crate::LOGINS {
            let role = format!("{base}_{name}");
            assert_eq!(
                role_exists(&mut admin, &role),
                0,
                "the guard dropped the passfile-made role {role}"
            );
        }
        // `dir_guard` removes the private passfile directory here (and on
        // panic unwind) via its Drop impl.
    }

    /// Review item 6: a `DROP ROLE` failure is collected by
    /// [`super::teardown_database`] and returned for the guard's `Drop` to
    /// report on stderr, never discarded. The induced failure is a
    /// cluster-wide dependency that survives the guard database's drop: the
    /// `spawn_node_gateway_<db>` login owns a separate database. Exactly that
    /// one role error is returned and the role remains; after the test
    /// removes the dependency and the leftover role, the guard's own
    /// idempotent Drop cleans up with no errors.
    #[test]
    fn role_drop_errors_are_collected_for_reporting() {
        let database = TestDatabase::new("role_err");
        let name = database.name().to_string();
        let store = database.store();
        drop(store);

        let control = std::env::var(super::TEST_DATABASE_URL).expect("the test database");
        let gateway_base = crate::remote_jobs::GATEWAY_LOGIN;
        let ng_role = format!("{gateway_base}_{name}");
        let dep_db = format!(
            "sod_roledep_{}_{:x}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |elapsed| elapsed.subsec_nanos())
        );
        let mut admin = super::client(&control).expect("admin connect");
        admin
            .batch_execute(&format!("create database {dep_db} owner {ng_role}"))
            .expect("create the cluster-wide dependency database owned by the gateway role");

        let mut teardown_admin = super::client(&control).expect("teardown admin connect");
        let role_errors = super::teardown_database(&mut teardown_admin, &name, "60s")
            .expect("the guard database drop itself succeeds");
        assert_eq!(
            role_errors.len(),
            1,
            "exactly the owning gateway role fails to drop: {role_errors:?}"
        );
        assert!(
            role_errors[0].contains(&ng_role) && role_errors[0].contains("cannot be dropped"),
            "the collected error names the role and the dependency: {}",
            role_errors[0]
        );
        assert_eq!(
            role_exists(&mut teardown_admin, &ng_role),
            1,
            "the role whose drop failed is left in place"
        );
        for base in crate::LOGINS {
            if base == gateway_base {
                continue;
            }
            let role = format!("{base}_{name}");
            assert_eq!(
                role_exists(&mut teardown_admin, &role),
                0,
                "the other three per-database logins are dropped: {role}"
            );
        }

        // Remove the induced dependency and the leftover role.
        teardown_admin
            .batch_execute(&format!("drop database if exists {dep_db} with (force)"))
            .expect("drop the dependency database");
        teardown_admin
            .batch_execute(&format!("drop role if exists {ng_role}"))
            .expect("drop the leftover gateway role");
        assert_eq!(role_exists(&mut teardown_admin, &ng_role), 0);

        // The guard's Drop runs the idempotent teardown again; everything is
        // already gone, so it reports no role errors and removes nothing new.
        drop(database);
        let mut verify = super::client(&control).expect("verify admin connect");
        assert_eq!(database_exists(&mut verify, &name), 0);
        for base in crate::LOGINS {
            assert_eq!(
                role_exists(&mut verify, &format!("{base}_{name}")),
                0,
                "no per-database role survives: {base}_{name}"
            );
        }
    }
}

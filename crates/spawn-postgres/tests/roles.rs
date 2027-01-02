//! The restricted logins: one set per database, passwords derived slowly
//! from the owner's with a per-login salt, off without an owner password,
//! and the cluster-wide logins of earlier installs cut off.
//!
//! A real database is required (`SPAWN_TEST_DATABASE_URL`). Cases that
//! change a database's logins make a database of their own, so the shared
//! test database's logins, which every other case uses, stay as they are.

use postgres::{Client, NoTls};
use serde_json::json;
use spawn_core::coord::LeaseMode::{Exclusive, Shared};
use spawn_core::coord::{Canonical, Sha256};
use spawn_postgres::{PostgresStore, role_url_with_passfile};

mod common;
use common::coord::{contract, lease};
use common::{LOGIN_BASES, admin, schema_name, store, url};

const READER_VIEW_SOURCE: &str = "/tmp/spawn-roles-reader-coord-view";

/// The test URL taken apart: `scheme://user:password@host/database`.
struct Parts {
    scheme: String,
    user: String,
    password: String,
    host: String,
}

fn parts() -> Parts {
    let url = url();
    let (scheme, rest) = url.split_once("://").expect("a URL");
    let (userinfo, tail) = rest.rsplit_once('@').expect("credentials");
    let (user, password) = userinfo.split_once(':').expect("a password");
    let (host, _) = tail.split_once('/').expect("a database");
    Parts {
        scheme: scheme.to_string(),
        user: user.to_string(),
        password: password.to_string(),
        host: host.to_string(),
    }
}

fn database_url(user: &str, password: &str, database: &str) -> String {
    let Parts { scheme, host, .. } = parts();
    format!("{scheme}://{user}:{password}@{host}/{database}")
}

/// A database of its own, made and owned by `owner` (the test owner when
/// `None`), dropped with the logins it made when the guard goes.
struct Database {
    name: String,
    owner: Option<String>,
}

impl Database {
    fn new(case: &str, owner: Option<(&str, &str)>) -> Self {
        let name = schema_name(case);
        let mut client = admin("public");
        if let Some((role, password)) = owner {
            client
                .batch_execute(&format!(
                    "create role {role} login createrole password '{password}';
                     grant {role} to current_user"
                ))
                .expect("a second owner");
            // Granted to the test's login so it may make the database
            // theirs and drop it, and their logins, afterwards: a login
            // that is not a superuser needs the role's privileges for both
            // (a superuser has them anyway).
        }
        let owner_clause = owner.map_or(String::new(), |(role, _)| format!(" owner {role}"));
        client
            .batch_execute(&format!("create database {name}{owner_clause}"))
            .expect("a database of its own");
        Self {
            name,
            owner: owner.map(|(role, _)| role.to_string()),
        }
    }

    fn url(&self) -> String {
        let Parts { user, password, .. } = parts();
        database_url(&user, &password, &self.name)
    }
}

impl Drop for Database {
    fn drop(&mut self) {
        let mut client = admin("public");
        let logins: Vec<String> = client
            .query(
                "select r.rolname::text from pg_roles r, unnest($2::text[]) b
                  where r.rolname = b || '_' || $1",
                &[&self.name, &LOGIN_BASES.as_slice()],
            )
            .map(|rows| rows.iter().map(|row| row.get(0)).collect())
            .unwrap_or_default();
        let _ = client.batch_execute(&format!(
            "drop database if exists {} with (force)",
            self.name
        ));
        for role in logins.iter().chain(self.owner.iter()) {
            let _ = client.batch_execute(&format!("drop role if exists {role}"));
        }
    }
}

fn can_log_in(url: &str) -> bool {
    Client::connect(url, NoTls).is_ok()
}

#[test]
fn each_database_has_its_own_logins_and_another_install_sets_none_of_ours() {
    let (_store, schema) = store("roles_ours");
    let ours = role_url_with_passfile(&common::schema_url(&schema), "spawn_supervisor", None)
        .expect("our login");
    assert!(can_log_in(&ours));

    // Another install on the cluster, with another owner and password.
    let owner = schema_name("owner").replace("spawn_test_", "spawn_owner_");
    let password = format!("{}x", owner.len() * 7919);
    let other = Database::new("roles_other", Some((&owner, &password)));
    let other_url = database_url(&owner, &password, &other.name);
    PostgresStore::connect_with_options(&other_url, &spawn_postgres::ConnectOptions::default())
        .expect("the other owner connects")
        .migrate()
        .expect("the other install migrates");
    let theirs = role_url_with_passfile(&other_url, "spawn_supervisor", None).expect("their login");
    assert!(can_log_in(&theirs));
    assert!(
        theirs.contains(&format!("://spawn_supervisor_{}:", other.name)),
        "their login is named after their database"
    );
    assert!(
        can_log_in(&ours),
        "the other install's migration did not set our login's password"
    );
    assert_ne!(
        ours.split_once('@').map(|(credentials, _)| credentials),
        theirs.split_once('@').map(|(credentials, _)| credentials)
    );

    // Neither login reaches the other install's tables.
    let ours_database = url().rsplit_once('/').expect("a database").1.to_string();
    let theirs_here = theirs.replace(&format!("/{}", other.name), &format!("/{ours_database}"));
    if let Ok(mut client) = Client::connect(&theirs_here, NoTls) {
        let error = client
            .query(&format!("select * from {schema}.mission_missions"), &[])
            .expect_err("their login reads none of our tables");
        assert_eq!(
            error.code(),
            Some(&postgres::error::SqlState::INSUFFICIENT_PRIVILEGE)
        );
    }
}

/// The owner's password is the one the driver connects with, however the
/// URL spells it: as a `password=` parameter it derives the same logins as
/// in the user info, and the migration replaces a fixed password an earlier
/// install left. (A migration with no owner password at all turns the
/// logins off: `lib.rs`, `a_migration_without_the_owner_password_turns_the_logins_off`.)
#[test]
fn an_owner_password_given_as_a_parameter_is_the_same_password() {
    let database = Database::new("roles_param", None);
    PostgresStore::connect_with_options(
        &database.url(),
        &spawn_postgres::ConnectOptions::default(),
    )
    .expect("connect")
    .migrate()
    .expect("migrate with the owner's password");
    let supervisor =
        role_url_with_passfile(&database.url(), "spawn_supervisor", None).expect("the login's URL");
    assert!(can_log_in(&supervisor));
    let login = format!("spawn_supervisor_{}", database.name);
    // As an earlier install left it: a fixed password anyone can guess.
    admin("public")
        .batch_execute(&format!("alter role {login} login password '{login}'"))
        .expect("an earlier install's password");
    let fixed = database_url(&login, &login, &database.name);
    assert!(can_log_in(&fixed));

    let Parts {
        scheme,
        user,
        password,
        host,
    } = parts();
    let encoded = password
        .replace('&', "%26")
        .replace('=', "%3D")
        .replace('+', "%2B");
    let as_parameter = format!(
        "{scheme}://{user}@{host}/{}?password={encoded}",
        database.name
    );
    PostgresStore::connect_with_options(&as_parameter, &spawn_postgres::ConnectOptions::default())
        .expect("the owner connects")
        .migrate()
        .expect("migrate");
    assert!(!can_log_in(&fixed), "the earlier password is gone");
    assert!(
        can_log_in(&supervisor),
        "the same derived password as before"
    );
    assert_eq!(
        role_url_with_passfile(&as_parameter, "spawn_supervisor", None).expect("the login's URL"),
        supervisor,
        "one login URL, whichever way the owner's password is given"
    );
}

#[test]
fn the_logins_of_earlier_installs_lose_everything_here() {
    let (store, schema) = store("roles_earlier");
    let mut client = admin(&schema);
    // What an earlier install granted its cluster-wide supervisor login.
    client
        .batch_execute(&format!(
            "do $$ begin
                 if not exists (select 1 from pg_roles where rolname = 'spawn_supervisor') then
                     create role spawn_supervisor nologin;
                 end if;
             end $$;
             grant usage on schema {schema} to spawn_supervisor;
             grant select on mission_tasks to spawn_supervisor;
             grant execute on function spawn_mission_add(text, jsonb, text) to spawn_supervisor;"
        ))
        .expect("an earlier install's grants");
    store.migrate().expect("migrate");
    let row = client
        .query_one(
            "select has_schema_privilege('spawn_supervisor', $1, 'usage'),
                    has_table_privilege('spawn_supervisor', 'mission_tasks', 'select'),
                    has_function_privilege('spawn_supervisor',
                                           'spawn_mission_add(text, jsonb, text)', 'execute'),
                    (select rolcanlogin from pg_roles where rolname = 'spawn_supervisor')",
            &[&&*schema],
        )
        .expect("the privileges");
    let (usage, select, execute, can_login): (bool, bool, bool, bool) =
        (row.get(0), row.get(1), row.get(2), row.get(3));
    assert!(!usage && !select && !execute, "nothing granted is left");
    let warned = common::all_migrate_warnings(&schema)
        .iter()
        .any(|warning| warning.contains("role spawn_supervisor from an earlier install"));
    assert_eq!(warned, can_login, "a login that can still log in is named");
    let superuser: bool = client
        .query_one(
            "select rolsuper from pg_roles where rolname = current_user",
            &[],
        )
        .expect("the test login")
        .get(0);

    // And it acts as nobody: even let into the schema again, none of the
    // supervisor's grants reaches it.
    client
        .batch_execute(&format!(
            "select spawn_submit('human', 'k', 'agent_worker_x', 'session_worker_x',
                                 '{{\"type\":\"stop\"}}');
             grant usage on schema {schema} to spawn_supervisor"
        ))
        .expect("a worker's command, and the earlier login in the schema");
    check_earlier_login_acts_as_nobody(&schema, &mut client, superuser);
    client
        .batch_execute(&format!(
            "revoke usage on schema {schema} from spawn_supervisor"
        ))
        .expect("back to the owner");

    // Its grant on the database goes too (in a database of its own: other
    // installs on the shared test cluster grant it on theirs).
    let database = Database::new("roles_earlier_db", None);
    admin("public")
        .batch_execute(&format!(
            "grant connect, temporary on database {} to spawn_supervisor",
            database.name
        ))
        .expect("an earlier install's database grant");
    PostgresStore::connect_with_options(
        &database.url(),
        &spawn_postgres::ConnectOptions::default(),
    )
    .expect("connect")
    .migrate()
    .expect("migrate");
    let left: i64 = admin("public")
        .query_one(
            "select count(*) from pg_database d cross join lateral aclexplode(d.datacl) a
              where d.datname = $1
                and a.grantee = (select oid from pg_roles where rolname = 'spawn_supervisor')",
            &[&database.name],
        )
        .expect("the database's grants")
        .get(0);
    assert_eq!(left, 0, "nothing on the database is left");
}

/// [`acts_as_nobody`] for whichever way this login may act as the earlier
/// install's `spawn_supervisor`: logged in as it (when the test may give it
/// a password: it made it), or with SET SESSION AUTHORIZATION (a
/// superuser). A login that may neither skips that session check with its
/// reason (its grants were checked either way).
fn check_earlier_login_acts_as_nobody(schema: &str, client: &mut Client, superuser: bool) {
    let alterable: bool = client
        .query_one(
            "select not r.rolcanlogin and pg_has_role(current_user, r.oid, 'member with admin option')
               from pg_roles r where r.rolname = 'spawn_supervisor'",
            &[],
        )
        .expect("whether the earlier login may be given a password")
        .get(0);
    if alterable {
        let password = common::password();
        client
            .batch_execute(&format!(
                "alter role spawn_supervisor login password '{password}'"
            ))
            .expect("a password for the while");
        let mut login = common::connect_as(schema, "spawn_supervisor", &password);
        acts_as_nobody(&mut login);
        drop(login);
        client
            .batch_execute("alter role spawn_supervisor nologin password null")
            .expect("no login again");
    } else if superuser {
        client
            .batch_execute("set session authorization spawn_supervisor")
            .expect("become the earlier login");
        acts_as_nobody(client);
        client
            .batch_execute("reset session authorization")
            .expect("back to the owner");
    } else {
        eprintln!(
            "the_logins_of_earlier_installs_lose_everything_here: spawn_supervisor can log in \
             with another install's password and this login may not become it; that session \
             is not checked here (its grants are, above)"
        );
    }
}

/// The earlier install's login acts as nobody: no principal, no read, no
/// write, even with its grants back.
fn acts_as_nobody(login: &mut Client) {
    let principal: Option<String> = login
        .query_one("select spawn_principal()", &[])
        .expect("the principal")
        .get(0);
    assert_eq!(principal, None);
    let tasks: i64 = login
        .query_one("select count(*) from spawn_read_tasks()", &[])
        .expect("the reader answers")
        .get(0);
    assert_eq!(tasks, 0, "the supervisor's read grant does not reach it");
    let error = login
        .execute(
            "insert into agent_commands (agent_id, session_id, idempotency_key, action)
                 values ('agent_worker_x', 'session_worker_x', 'k2', '{\"type\":\"stop\"}')",
            &[],
        )
        .expect_err("nor its command grant");
    assert_eq!(
        error.code(),
        Some(&postgres::error::SqlState::INSUFFICIENT_PRIVILEGE)
    );
}

#[test]
fn many_migrations_at_once_on_one_cluster_all_succeed() {
    // Fresh databases (each makes its logins) and fresh schemas of the
    // shared test database (they share its logins), all started together.
    const DATABASES: usize = 8;
    const SCHEMAS: usize = 8;
    let databases: Vec<Database> = (0..DATABASES)
        .map(|number| Database::new(&format!("roles_burst_{number}"), None))
        .collect();
    // Guarded as the databases are: each migration makes its schema, and
    // the guards drop them once every migration has returned.
    let schemas: Vec<common::Schema> = (0..SCHEMAS)
        .map(|number| common::Schema::new(&format!("burst_{number}")))
        .collect();
    let mut urls: Vec<String> = databases.iter().map(Database::url).collect();
    urls.extend(schemas.iter().map(|schema| common::schema_url(schema)));
    let start = std::sync::Arc::new(std::sync::Barrier::new(urls.len()));
    let migrations: Vec<_> = urls
        .into_iter()
        .map(|url| {
            let start = std::sync::Arc::clone(&start);
            std::thread::spawn(move || {
                let store = PostgresStore::connect_with_options(
                    &url,
                    &spawn_postgres::ConnectOptions::default(),
                )
                .map_err(|error| error.to_string())?;
                start.wait();
                store.migrate().map_err(|error| error.to_string())?;
                role_url_with_passfile(&url, "spawn_supervisor", None)
                    .map(|login| can_log_in(&login))
            })
        })
        .collect();
    // Every thread joined (its store, and so its connections, gone with
    // it) before the schemas and databases are dropped, a failed case's
    // too.
    let outcomes: Vec<_> = migrations
        .into_iter()
        .map(std::thread::JoinHandle::join)
        .collect();
    drop(schemas);
    drop(databases);
    for outcome in outcomes {
        assert_eq!(
            outcome.expect("the migration returns"),
            Ok(true),
            "every migration succeeds and its supervisor logs in"
        );
    }
}

/// Audit L8: a migration's `alter role ... password` carries a SCRAM
/// verifier computed by the client, never the login's password. Held
/// behind another transaction's update of the role's row, the statement
/// sits in `pg_stat_activity` (readable by superusers and
/// `pg_read_all_stats`), and the "tuple concurrently updated" error it then
/// hits is logged with its statement under the default
/// `log_min_error_statement = error`: what both show is the verifier.
#[test]
fn a_login_password_never_appears_in_statement_text() {
    let database = Database::new("roles_l8", None);
    PostgresStore::connect_with_options(
        &database.url(),
        &spawn_postgres::ConnectOptions::default(),
    )
    .expect("connect")
    .migrate()
    .expect("the first migration");
    let real =
        role_url_with_passfile(&database.url(), "spawn_supervisor", None).expect("the login's URL");
    let login = format!("spawn_supervisor_{}", database.name);

    // Hold the role's catalog row in an open transaction, and invalidate the
    // schema fingerprint so the second migration runs the slow-path `alter role`.
    let mut holder = Client::connect(&database.url(), NoTls).expect("holder");
    holder
        .batch_execute("delete from spawn_schema_state")
        .expect("invalidate schema fingerprint");
    let mut transaction = holder.transaction().expect("begin");
    transaction
        .batch_execute(&format!("alter role {login} valid until 'infinity'"))
        .expect("touch the role's row");

    let url = database.url();
    let migration = std::thread::spawn(move || {
        PostgresStore::connect_with_options(&url, &spawn_postgres::ConnectOptions::default())
            .expect("connect")
            .migrate()
            .map_err(|error| error.to_string())
    });

    // The second migration waits on that row, at its `alter role ... password`.
    let mut watcher = admin("public");
    let prefix = format!("alter role \"{login}\" with login password '");
    let mut seen: Option<String> = None;
    // Other tests' migrations hold the server-wide migration lock first, so
    // the wait is long; it ends early once the statement shows or the
    // migration finished without blocking.
    let deadline = std::time::Instant::now() + std::time::Duration::from_mins(3);
    while std::time::Instant::now() < deadline && !migration.is_finished() {
        seen = watcher
            .query(
                "select query from pg_stat_activity where starts_with(query, $1)",
                &[&prefix],
            )
            .expect("pg_stat_activity")
            .first()
            .map(|row| row.get(0));
        if seen.is_some() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    transaction.commit().expect("release the row");
    migration
        .join()
        .expect("the migration returns")
        .expect("the retried migration succeeds");

    let seen = seen.expect("the blocked alter role is in pg_stat_activity");
    let leaked = seen
        .strip_prefix(&prefix)
        .and_then(|rest| rest.split_once('\''))
        .map(|(password, _)| password.to_string())
        .expect("a quoted password");
    let real_password = real
        .split_once("://")
        .and_then(|(_, rest)| rest.split_once('@'))
        .and_then(|(userinfo, _)| userinfo.split_once(':'))
        .map(|(_, password)| password.to_string())
        .expect("the login URL's password");
    // Compare without printing either.
    assert!(
        !leaked.contains(&real_password),
        "pg_stat_activity showed the supervisor login's real password ({} chars)",
        leaked.len()
    );
    assert!(
        leaked.starts_with("SCRAM-SHA-256$"),
        "the statement carries a SCRAM verifier"
    );
    // And the login still logs in with its password.
    let mut supervisor = Client::connect(&real, NoTls).expect("the supervisor logs in");
    supervisor.batch_execute("select 1").expect("a query");
}

/// Issue #98, the catalog-wide rules for the functions that run as the
/// owner, over one migrated schema (never the cluster): every SECURITY
/// DEFINER function pins its search path to the schema, temp schema last
/// (a caller's temporary table cannot stand in for one of ours), and
/// public may call only the gateway (`agent_commands`' trigger and
/// `spawn_gateway_submit`) and the grant-filtered `spawn_read_*` readers
/// (docs/view-architecture.md §6), which filter on `session_user`
/// themselves.
#[test]
fn every_definer_function_pins_its_path_and_public_calls_only_the_gateway() {
    let (_store, schema) = store("roles_definer");
    let mut client = admin(&schema);
    let mut definers: Vec<(String, bool, bool)> = client
        .query(
            "select p.oid::regprocedure::text,
                    coalesce(p.proconfig, '{}') = array['search_path='
                        || quote_ident(current_schema()) || ', pg_temp'],
                    has_function_privilege('public', p.oid, 'execute')
               from pg_proc p
              where p.pronamespace = current_schema()::regnamespace and p.prosecdef",
            &[],
        )
        .expect("the schema's definer functions")
        .iter()
        .map(|row| (row.get(0), row.get(1), row.get(2)))
        .collect();
    definers.sort();
    // Not vacuous: a filter that matched nothing would pass every rule.
    assert!(
        definers.len() >= 50,
        "{} definer functions in {schema}",
        definers.len()
    );
    let unpinned: Vec<&str> = definers
        .iter()
        .filter(|(_, pinned, _)| !pinned)
        .map(|(function, _, _)| function.as_str())
        .collect();
    assert!(unpinned.is_empty(), "search path not pinned: {unpinned:?}");

    let public: Vec<&str> = definers
        .iter()
        .filter(|(_, _, public)| *public)
        .map(|(function, _, _)| function.as_str())
        .collect();
    assert_eq!(
        public,
        [
            "spawn_gateway_insert()",
            "spawn_gateway_submit(text,text,text,jsonb)",
            "spawn_read_freshness()",
            "spawn_read_judgements(text)",
            "spawn_read_state()",
            "spawn_read_status()",
            "spawn_read_tasks()",
            "spawn_read_timeline(text)",
        ],
        "the definer functions public may call"
    );
    // The gateway's trigger runs the first of them.
    let trigger: String = client
        .query_one(
            "select t.tgfoid::regprocedure::text from pg_trigger t
              where t.tgrelid = 'agent_commands'::regclass
                and t.tgname = 'spawn_gateway_insert'",
            &[],
        )
        .expect("the gateway trigger")
        .get(0);
    assert_eq!(trigger, "spawn_gateway_insert()");
}

/// The first column of `sql`'s rows, in byte order (not the server's
/// collation, which may sort `_rows(` before `(`).
fn column(
    client: &mut Client,
    sql: &str,
    params: &[&(dyn postgres::types::ToSql + Sync)],
) -> Vec<String> {
    let mut values: Vec<String> = client
        .query(sql, params)
        .expect("the catalog")
        .iter()
        .map(|row| row.get(0))
        .collect();
    values.sort();
    values
}

/// What a role holds over the schema of the database `client` is in: the
/// functions granted to it, the relations it may select by a grant of its
/// own, every other privilege it has on a relation or sequence by any grant
/// (public's included), its column grants and its role memberships.
struct Held {
    functions: Vec<String>,
    selects: Vec<String>,
    writes: Vec<String>,
    columns: Vec<String>,
    memberships: Vec<String>,
}

fn held(client: &mut Client, role: &str) -> Held {
    Held {
        functions: column(
            client,
            "select p.oid::regprocedure::text || ' ' || a.privilege_type
               from pg_proc p cross join lateral aclexplode(p.proacl) a
              where p.pronamespace = current_schema()::regnamespace
                and a.grantee = $1::text::regrole
",
            &[&role],
        ),
        selects: column(
            client,
            "select c.relname::text
               from pg_class c cross join lateral aclexplode(c.relacl) a
              where c.relnamespace = current_schema()::regnamespace
                and a.grantee = $1::text::regrole and a.privilege_type = 'SELECT'
",
            &[&role],
        ),
        writes: column(
            client,
            "select c.relname || ' ' || p.privilege
               from pg_class c
              cross join unnest(array['INSERT', 'UPDATE', 'DELETE', 'TRUNCATE', 'REFERENCES',
                                      'TRIGGER']) p(privilege)
              where c.relnamespace = current_schema()::regnamespace
                and c.relkind in ('r', 'p', 'v', 'm', 'f')
                and has_table_privilege($1::text, c.oid, p.privilege)
             union all
             select c.relname || ' ' || p.privilege
               from pg_class c cross join unnest(array['USAGE', 'UPDATE']) p(privilege)
              where c.relnamespace = current_schema()::regnamespace and c.relkind = 'S'
                and has_sequence_privilege($1::text, c.oid, p.privilege)
",
            &[&role],
        ),
        columns: column(
            client,
            "select c.relname || '.' || t.attname || ' ' || a.privilege_type
               from pg_attribute t
               join pg_class c on c.oid = t.attrelid
              cross join lateral aclexplode(t.attacl) a
              where c.relnamespace = current_schema()::regnamespace
                and a.grantee = $1::text::regrole
",
            &[&role],
        ),
        memberships: column(
            client,
            "select m.roleid::regrole::text from pg_auth_members m
              where m.member = $1::text::regrole",
            &[&role],
        ),
    }
}

/// The functions granted to a database's human login (schema.sql).
const HUMAN_FUNCTIONS: [&str; 15] = [
    "spawn_alert_resolve(jsonb,text) EXECUTE",
    "spawn_human_agent_events_ingest(text,jsonb) EXECUTE",
    "spawn_human_agent_queue(text,text,jsonb) EXECUTE",
    "spawn_human_attention_triage(jsonb) EXECUTE",
    "spawn_human_automation(text,jsonb) EXECUTE",
    "spawn_human_device_tokens(text,jsonb) EXECUTE",
    "spawn_human_input(text,text,text) EXECUTE",
    "spawn_human_key(text,text,text) EXECUTE",
    "spawn_human_master_message(text,text,text) EXECUTE",
    "spawn_human_pause(bigint,text,text) EXECUTE",
    "spawn_human_push(text,jsonb) EXECUTE",
    "spawn_human_push_events(text,jsonb) EXECUTE",
    "spawn_human_resume(bigint,bigint,text) EXECUTE",
    "spawn_human_task(text,text,text,text) EXECUTE",
    "spawn_human_task_checkpoint_action(bigint,jsonb) EXECUTE",
];

/// The functions granted to a database's reader login (schema.sql).
const READER_FUNCTIONS: [&str; 21] = [
    "spawn_command_message(bigint,text,jsonb,text,boolean,bigint,bigint,bigint,bigint,bigint) \
    EXECUTE",
    "spawn_commit_now(text) EXECUTE",
    "spawn_commit_now_rows(text) EXECUTE",
    // The coordinator view reads the contract chain's held digests; the
    // SECURITY INVOKER walk-back helper and its shared-extension predicate
    // are needed over an empty legacy row.
    "spawn_coord_held_digests(bigint,integer) EXECUTE",
    "spawn_coord_shared_extension(jsonb,jsonb) EXECUTE",
    // `/api/home` and `/api/attention` run `dispatch::read_plan` ->
    // `pending_drifts()` as `spawn_reader`, which filters by open tasks.
    "spawn_coord_task_open(bigint) EXECUTE",
    "spawn_coord_valid_digests(bigint,integer,text,jsonb) EXECUTE",
    // Pure model-mismatch helper and task-conflict predicate (#733).
    "spawn_cost_model_mismatch(text,text,text) EXECUTE",
    "spawn_cost_task_conflict(bigint) EXECUTE",
    "spawn_messages_marked_from() EXECUTE",
    "spawn_node_latest(text,text,bigint) EXECUTE",
    "spawn_push_status(text) EXECUTE",
    // Pure decimal parser used by `pending_drifts()` (`dispatch::read_plan`).
    "spawn_record_id(text) EXECUTE",
    // The board tells a delivery to a node from a local one, which the
    // chain reader cannot answer: it is fail-closed, so a chain it
    // cannot trust reads as no job at all.
    "spawn_task_is_remote_delivery(bigint) EXECUTE",
    // The fleet board offers a reassign by the store's rule (PR #352).
    "spawn_task_may_reassign(bigint) EXECUTE",
    // The board shows what a task ran on (its served and launch models).
    "spawn_task_models(bigint) EXECUTE",
    "spawn_task_models_bulk(bigint[]) EXECUTE",
    // The board names the job a delivered task waits on now: the end of
    // that delivery's recovery chain.
    "spawn_task_remote_job(bigint) EXECUTE",
    "spawn_task_stages(bigint) EXECUTE",
    "spawn_verify_device_token(text) EXECUTE",
    // Whether a Bridge vouches for an execution now (PR #352).
    "spawn_watched(text,text) EXECUTE",
];

/// The relations the reader does not select: the device tokens' hashes
/// (schema.sql, `spawn_device_tokens`), which the reader verifies through
/// `spawn_verify_device_token` alone, and the publications of nodes'
/// returns under way (`spawn_remote_return_locks`, AR-5C), the owner's.
/// `spawn_session_fold_snapshots` (#379 Goal 3) is the Bridge owner's
/// per-session fold cache; the reader already reads the `spawn_events`
/// ledger the fold is compacted from.
const READER_HIDDEN: [&str; 7] = [
    "spawn_device_tokens",
    "spawn_remote_return_locks",
    "spawn_session_fold_snapshots",
    "spawn_push_subscriptions",
    "spawn_push_settings",
    "spawn_push_vapid",
    "spawn_push_deliveries",
];

/// Every relation of the schema but [`READER_HIDDEN`], each one of them.
fn relations_shown_to_the_reader(client: &mut Client) -> Vec<String> {
    let relations = column(
        client,
        "select c.relname::text from pg_class c
          where c.relnamespace = current_schema()::regnamespace
            and c.relkind in ('r', 'p', 'v', 'm', 'f')",
        &[],
    );
    assert!(relations.len() >= 40, "{} relations", relations.len());
    for hidden in READER_HIDDEN {
        assert!(
            relations.iter().any(|relation| relation == hidden),
            "{hidden} is a relation of the schema"
        );
    }
    relations
        .into_iter()
        .filter(|relation| !READER_HIDDEN.contains(&relation.as_str()))
        .collect()
}

/// The functions granted to a database's supervisor login (schema.sql).
const SUPERVISOR_FUNCTIONS: [&str; 25] = [
    "spawn_alert_resolve(jsonb,text) EXECUTE",
    "spawn_commit_now(text) EXECUTE",
    "spawn_commit_now_rows(text) EXECUTE",
    // The contract-write fold's BUNDLE_HEAD/HANDOFF_PAGE call the open-task
    // predicate inside latest_handoffs (RSI task-contract 42501 repair).
    "spawn_coord_task_open(bigint) EXECUTE",
    "spawn_cost_task_conflict(bigint) EXECUTE",
    "spawn_decision_record(text) EXECUTE",
    "spawn_follow_up_cancel(bigint) EXECUTE",
    "spawn_follow_up_set(text,text,bigint,text) EXECUTE",
    "spawn_grading_cool(text,bigint,text) EXECUTE",
    "spawn_mission_add(text,jsonb,text) EXECUTE",
    "spawn_mission_close(bigint,text,text) EXECUTE",
    "spawn_objective_retire(jsonb) EXECUTE",
    "spawn_resident_propose(text,text,text) EXECUTE",
    "spawn_resident_retire(text) EXECUTE",
    "spawn_task_assign(bigint,text,text,text,text,boolean,boolean,integer,text,jsonb,text,text,text) EXECUTE",
    "spawn_task_cancel(bigint) EXECUTE",
    "spawn_task_contract(text) EXECUTE",
    "spawn_task_degrade(bigint,text,text,bigint,text) EXECUTE",
    "spawn_task_models(bigint) EXECUTE",
    "spawn_task_models_bulk(bigint[]) EXECUTE",
    "spawn_task_reassign(bigint,text) EXECUTE",
    "spawn_task_reroute(bigint,text,integer,integer) EXECUTE",
    "spawn_task_restart(bigint,text) EXECUTE",
    "spawn_task_review(bigint,boolean,text,integer,text,text,text) EXECUTE",
    "spawn_task_stages(bigint) EXECUTE",
];

/// The functions granted to a database's spawn-node v1 gateway login
/// (schema.sql, "spawn-node v1 ledger"): its five verbs, the read-only
/// check of a result already acknowledged, and the two cross-host CAS
/// sync verbs, plus the authenticated structured runtime bridge.
const GATEWAY_FUNCTIONS: [&str; 11] = [
    "spawn_node_gw_agent_events(text,text,text,jsonb) EXECUTE",
    "spawn_node_gw_beat(text,text,bigint,jsonb) EXECUTE",
    "spawn_node_gw_cas_auth(text,text,text,bigint,boolean) EXECUTE",
    "spawn_node_gw_checkpoint(text,text,text,bigint,jsonb) EXECUTE",
    "spawn_node_gw_enroll(bytea,bytea,text,text,jsonb) EXECUTE",
    "spawn_node_gw_raw_session_segment(text,text,jsonb) EXECUTE",
    "spawn_node_gw_result(text,text,bigint,jsonb) EXECUTE",
    "spawn_node_gw_result_preflight(text,text,bigint,text) EXECUTE",
    "spawn_node_gw_runtime(text,text,jsonb) EXECUTE",
    "spawn_node_gw_spec(text,text,text,jsonb) EXECUTE",
    "spawn_node_gw_usage(text,text,jsonb,jsonb) EXECUTE",
];

/// The relations a database's supervisor login selects by a grant of its own.
const SUPERVISOR_SELECTS: [&str; 31] = [
    "coord_chain_bundles",
    "coord_contracts",
    "coord_decisions",
    "coord_leases",
    "coord_splits",
    "grading_presets",
    "mission_missions",
    "mission_residents",
    "mission_retired_objectives",
    "mission_source_holds",
    "mission_source_red_probes",
    "mission_source_reds",
    "mission_task_stage_facts",
    "mission_tasks",
    "spawn_alert_scores",
    "spawn_alerts",
    "spawn_automation_runs",
    "spawn_automations",
    "spawn_commit_map",
    "spawn_decisions",
    "spawn_escalations",
    "spawn_events",
    "spawn_follow_ups",
    "spawn_human_intents",
    "spawn_interventions",
    "spawn_node_state",
    "spawn_outcomes",
    "spawn_ref_log",
    "spawn_refs",
    "spawn_remote_jobs",
    "spawn_snapshots",
];

/// Issue #98's review (M1): no grant reaches the schema, its database or
/// the logins by another path. In the database `client` is in, which a
/// case made for itself:
///
/// - every function, relation, column and type of the schema is granted to
///   its owner, public and the four logins alone (no `pg_monitor`, no
///   other role), and no column carries a grant of its own;
/// - the schema is used by public and the logins, created in by none of
///   them; the database is created in by none of them, and they may
///   connect (public: connect and temporary, PostgreSQL's default);
/// - no default privileges are set in the database;
/// - each login is a plain login: no superuser, createrole, createdb,
///   bypassrls or replication.
fn nothing_else_is_granted(client: &mut Client, logins: [&str; 4]) {
    let logins: Vec<String> = logins.iter().map(ToString::to_string).collect();
    let strangers = column(
        client,
        "with acl(kind, name, owner, acl) as (
             select 'function', p.oid::regprocedure::text, p.proowner, p.proacl
               from pg_proc p where p.pronamespace = current_schema()::regnamespace
             union all
             select 'relation', c.relname::text, c.relowner, c.relacl
               from pg_class c where c.relnamespace = current_schema()::regnamespace
             union all
             select 'column', c.relname || '.' || t.attname, c.relowner, t.attacl
               from pg_attribute t join pg_class c on c.oid = t.attrelid
              where c.relnamespace = current_schema()::regnamespace
             union all
             select 'type', y.typname::text, y.typowner, y.typacl
               from pg_type y where y.typnamespace = current_schema()::regnamespace)
         select acl.kind || ' ' || acl.name || ' to ' || a.grantee::regrole::text
           from acl cross join lateral aclexplode(acl.acl) a
          where a.grantee <> 0 and a.grantee <> acl.owner
            and a.grantee::regrole::text <> all($1::text[])",
        &[&logins],
    );
    assert!(
        strangers.is_empty(),
        "granted to another role: {strangers:?}"
    );
    let columns = column(
        client,
        "select c.relname || '.' || t.attname
           from pg_attribute t join pg_class c on c.oid = t.attrelid
          where c.relnamespace = current_schema()::regnamespace and t.attacl is not null",
        &[],
    );
    assert!(columns.is_empty(), "column grants: {columns:?}");

    // The schema's and the database's own grants, but the owner's.
    let schema = column(
        client,
        "select case a.grantee when 0 then 'public' else a.grantee::regrole::text end
                || ' ' || a.privilege_type
           from pg_namespace n cross join lateral aclexplode(n.nspacl) a
          where n.oid = current_schema()::regnamespace and a.grantee <> n.nspowner",
        &[],
    );
    let mut expected: Vec<String> = std::iter::once("public".to_string())
        .chain(logins.iter().cloned())
        .map(|grantee| format!("{grantee} USAGE"))
        .collect();
    expected.sort();
    assert_eq!(schema, expected, "the schema's grants");
    let database = column(
        client,
        "select case a.grantee when 0 then 'public' else a.grantee::regrole::text end
                || ' ' || a.privilege_type
           from pg_database d cross join lateral aclexplode(d.datacl) a
          where d.datname = current_database() and a.grantee <> d.datdba",
        &[],
    );
    let mut expected: Vec<String> = ["public CONNECT", "public TEMPORARY"]
        .into_iter()
        .map(str::to_string)
        .chain(logins.iter().map(|login| format!("{login} CONNECT")))
        .collect();
    expected.sort();
    assert_eq!(database, expected, "the database's grants");
    for role in std::iter::once("public").chain(logins.iter().map(String::as_str)) {
        let creates: (bool, bool) = client
            .query_one(
                "select has_schema_privilege($1::text, current_schema(), 'CREATE'),
                        has_database_privilege($1::text, current_database(), 'CREATE')",
                &[&role],
            )
            .map(|row| (row.get(0), row.get(1)))
            .expect("the privileges");
        assert_eq!(
            creates,
            (false, false),
            "{role} creates in the schema or database"
        );
    }

    let defaults = column(
        client,
        "select d.defaclrole::regrole::text || ' ' || d.defaclobjtype::text
           from pg_default_acl d",
        &[],
    );
    assert!(defaults.is_empty(), "default privileges: {defaults:?}");

    let powers = column(
        client,
        "select r.rolname::text from pg_roles r
          where r.rolname = any($1::text[])
            and (r.rolsuper or r.rolcreaterole or r.rolcreatedb or r.rolbypassrls
                 or r.rolreplication)",
        &[&logins],
    );
    assert!(powers.is_empty(), "logins with powers: {powers:?}");
}

/// What an earlier shape of the device section left behind: it granted the
/// human login EXECUTE on the verify function, and `create or replace` keeps
/// a function's grants. Here that grant is made again, with every other
/// grant by name the section never makes (`others`, and public), so the next
/// apply is seen to take each of them back.
fn grant_as_an_earlier_device_section_did(client: &mut Client, human: &str, others: &[&String]) {
    let others = others
        .iter()
        .map(|login| login.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    client
        .batch_execute(&format!(
            "grant execute on function spawn_verify_device_token(text)
                to {human}, {others}, public;
             grant execute on function spawn_human_device_tokens(text, jsonb)
                to {others}, public;
             delete from spawn_schema_state"
        ))
        .expect("the grants of an earlier shape");
    assert!(
        held(client, human)
            .functions
            .contains(&"spawn_verify_device_token(text) EXECUTE".to_owned()),
        "the earlier grant is in place before the apply that revokes it"
    );
}

/// Public holds no grant on either device function.
fn assert_public_executes_no_device_function(client: &mut Client) {
    for function in [
        "spawn_verify_device_token(text)",
        "spawn_human_device_tokens(text,jsonb)",
    ] {
        let public_holds: bool = client
            .query_one(
                "select exists (select from pg_proc p cross join lateral aclexplode(p.proacl) a
                                 where p.oid = $1::text::regprocedure and a.grantee = 0)",
                &[&function],
            )
            .expect("public's grant on the function")
            .get(0);
        assert!(!public_holds, "public executes {function}");
    }
}

/// Issue #98: each restricted login of a database holds exactly its grants
/// over the schema, in a database of its own so its logins are this
/// case's alone. The human login calls its `spawn_human_*` functions
/// and selects nothing; the reader selects every relation but the device
/// tokens and the publications under way ([`READER_HIDDEN`]), calls its
/// read functions and writes nothing;
/// the supervisor calls the mission
/// functions it decides with and selects their tables. None is a member of
/// another role, and none writes a relation but by public's gateway insert
/// into `agent_commands`, whose trigger checks its grants. Only the owner
/// records an alert. The database and its logins go with the guard.
#[test]
fn each_login_holds_exactly_its_grants_and_no_more() {
    let database = Database::new("roles_matrix", None);
    let name = database.name.clone();
    let store = PostgresStore::connect_with_options(
        &database.url(),
        &spawn_postgres::ConnectOptions::default(),
    )
    .expect("connect");
    // Twice, as every later start applies the schema again: the reader's
    // `grant select on all tables` takes in, from the second apply on, any
    // table made after it in the file that is not revoked again each time.
    store.migrate().expect("migrate");
    let mut client = Client::connect(&database.url(), NoTls).expect("the owner in the database");
    let human = format!("spawn_human_{name}");
    let reader = format!("spawn_reader_{name}");
    let supervisor = format!("spawn_supervisor_{name}");
    let node_gateway = format!("spawn_node_gateway_{name}");
    grant_as_an_earlier_device_section_did(
        &mut client,
        &human,
        &[&reader, &supervisor, &node_gateway],
    );
    store.migrate().expect("migrate again");
    drop(store);
    assert_public_executes_no_device_function(&mut client);
    let gateway = ["agent_commands INSERT"];

    let held_human = held(&mut client, &human);
    assert_eq!(held_human.functions, HUMAN_FUNCTIONS);
    assert!(held_human.selects.is_empty(), "{:?}", held_human.selects);
    assert_eq!(held_human.writes, gateway);

    let held_reader = held(&mut client, &reader);
    assert_eq!(held_reader.functions, READER_FUNCTIONS);
    assert_eq!(
        held_reader.selects,
        relations_shown_to_the_reader(&mut client),
        "the reader selects every relation but {READER_HIDDEN:?}"
    );
    assert_eq!(held_reader.writes, gateway);

    let held_supervisor = held(&mut client, &supervisor);
    assert_eq!(held_supervisor.functions, SUPERVISOR_FUNCTIONS);
    assert_eq!(held_supervisor.selects, SUPERVISOR_SELECTS);
    assert_eq!(held_supervisor.writes, gateway);

    // The node gateway's login executes the listed verbs and selects nothing;
    // its CONNECT, USAGE and plain login are checked with the others below.
    let held_node_gateway = held(&mut client, &node_gateway);
    assert_eq!(held_node_gateway.functions, GATEWAY_FUNCTIONS);
    assert!(
        held_node_gateway.selects.is_empty(),
        "{:?}",
        held_node_gateway.selects
    );
    assert_eq!(held_node_gateway.writes, gateway);

    for (role, holding) in [
        (&human, &held_human),
        (&reader, &held_reader),
        (&supervisor, &held_supervisor),
        (&node_gateway, &held_node_gateway),
    ] {
        assert!(holding.columns.is_empty(), "{role}: {:?}", holding.columns);
        assert!(
            holding.memberships.is_empty(),
            "{role}: {:?}",
            holding.memberships
        );
    }
    // Public's own grants on relations are the gateway insert alone.
    let public = column(
        &mut client,
        "select c.relname || ' ' || a.privilege_type
           from pg_class c cross join lateral aclexplode(c.relacl) a
          where c.relnamespace = current_schema()::regnamespace
            and a.grantee = 0",
        &[],
    );
    assert_eq!(public, gateway);

    // The alert writer is the owner's alone.
    for role in [
        "public",
        human.as_str(),
        reader.as_str(),
        supervisor.as_str(),
        node_gateway.as_str(),
    ] {
        let alerts: bool = client
            .query_one(
                "select has_function_privilege($1::text, 'spawn_alert_record(jsonb)', 'execute')",
                &[&role],
            )
            .expect("the privilege")
            .get(0);
        assert!(!alerts, "{role} may record an alert");
    }

    nothing_else_is_granted(&mut client, [&human, &reader, &supervisor, &node_gateway]);

    drop(client);
    drop(database);
    let left: i64 = admin("public")
        .query_one(
            "select (select count(*) from pg_database where datname = $1)
                  + (select count(*) from pg_roles r, unnest($2::text[]) b
                      where r.rolname = b || '_' || $1)",
            &[&name, &LOGIN_BASES.as_slice()],
        )
        .expect("what is left")
        .get(0);
    assert_eq!(left, 0, "the database and its logins are dropped");
}

const HUMAN_ALLOWED_SIGNATURES: [&str; 8] = [
    "spawn_human_agent_events_ingest(text, jsonb)",
    "spawn_human_agent_queue(text, text, jsonb)",
    "spawn_human_input(text, text, text)",
    "spawn_human_key(text, text, text)",
    "spawn_human_master_message(text, text, text)",
    "spawn_human_pause(bigint, text, text)",
    "spawn_human_task(text, text, text, text)",
    "spawn_human_resume(bigint, bigint, text)",
];

const ALL_HUMAN_SIGNATURES: [&str; 9] = [
    "spawn_human_replay(bigint, text, text, jsonb)",
    "spawn_human_agent_events_ingest(text, jsonb)",
    "spawn_human_agent_queue(text, text, jsonb)",
    "spawn_human_input(text, text, text)",
    "spawn_human_key(text, text, text)",
    "spawn_human_master_message(text, text, text)",
    "spawn_human_pause(bigint, text, text)",
    "spawn_human_task(text, text, text, text)",
    "spawn_human_resume(bigint, bigint, text)",
];

const OWNER_ONLY_SIGNATURES: [&str; 6] = [
    "spawn_human_replay(bigint, text, text, jsonb)",
    "spawn_control_record(jsonb)",
    "spawn_control_apply(jsonb, bigint, bigint)",
    "spawn_control_refold()",
    "spawn_finish(bigint, integer, boolean, text)",
    "spawn_alert_record(jsonb)",
];

const OWNER_ONLY_CALLS: [&str; 6] = [
    "select spawn_human_replay(1, 'k', 's', '{}'::jsonb)",
    "select spawn_control_record('{\"type\":\"noop\"}'::jsonb)",
    "select spawn_control_apply('{\"type\":\"noop\"}'::jsonb, 0, 1)",
    "select spawn_control_refold()",
    "select spawn_finish(1, 1, true, null)",
    "select spawn_alert_record('{\"type\":\"alert.fired\"}'::jsonb)",
];

const READER_WRITE_LOCKED_TABLES: [&str; 4] = [
    "spawn_events",
    "mission_tasks",
    "grading_presets",
    "spawn_agent_queue",
];

fn assert_catalog_function_matrix(
    owner: &mut Client,
    role: &str,
    allowed: &[&str],
    denied: &[&str],
) {
    for sig in allowed {
        let can_exec: bool = owner
            .query_one(
                "select has_function_privilege($1::text, $2::text, 'execute')",
                &[&role, sig],
            )
            .expect("has_function_privilege")
            .get(0);
        assert!(can_exec, "{role} must hold EXECUTE on {sig}");
    }
    for sig in denied {
        let can_exec: bool = owner
            .query_one(
                "select has_function_privilege($1::text, $2::text, 'execute')",
                &[&role, sig],
            )
            .expect("has_function_privilege")
            .get(0);
        assert!(!can_exec, "{role} must NOT hold EXECUTE on {sig}");
    }
}

fn assert_live_calls_insufficient_privilege(client: &mut Client, calls: &[&str], label: &str) {
    for sql in calls {
        let err = client
            .batch_execute(sql)
            .expect_err(&format!("{label} must fail with 42501 on: {sql}"));
        assert_eq!(
            err.code(),
            Some(&postgres::error::SqlState::INSUFFICIENT_PRIVILEGE),
            "{label} unexpected error on {sql}: {err}"
        );
    }
}

fn assert_human_live_entrypoints(human: &mut Client) {
    let input_res: Option<i64> = human
        .query_one(
            "select spawn_human_input('session_missing_contract', 'contract-input-1', 'hello')",
            &[],
        )
        .expect("spawn_human executes spawn_human_input")
        .get(0);
    assert_eq!(input_res, None);

    let key_res: Option<i64> = human
        .query_one(
            "select spawn_human_key('session_missing_contract', 'contract-key-1', 'enter')",
            &[],
        )
        .expect("spawn_human executes spawn_human_key")
        .get(0);
    assert_eq!(key_res, None);

    for (sql, expected_state) in [
        (
            "select spawn_human_master_message('contract-master-1', '   ', 'auto')",
            postgres::error::SqlState::INVALID_PARAMETER_VALUE,
        ),
        (
            "select spawn_human_task('session_missing_contract', 'restart', 'contract check', 'contract-task-1')",
            postgres::error::SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
        ),
        (
            "select spawn_human_resume(999999, 999999, 'contract-resume-1')",
            postgres::error::SqlState::NO_DATA_FOUND,
        ),
        (
            "select spawn_human_pause(999999, null)",
            postgres::error::SqlState::NO_DATA_FOUND,
        ),
        (
            "select spawn_human_agent_queue('bad_op', 't1', '{}'::jsonb)",
            postgres::error::SqlState::INVALID_PARAMETER_VALUE,
        ),
        (
            "select spawn_human_agent_events_ingest('', '{}'::jsonb)",
            postgres::error::SqlState::INVALID_PARAMETER_VALUE,
        ),
    ] {
        let err = human
            .query_one(sql, &[])
            .expect_err(&format!("expected domain validation inside {sql}"));
        assert_ne!(
            err.code(),
            Some(&postgres::error::SqlState::INSUFFICIENT_PRIVILEGE),
            "spawn_human was blocked by privilege check on {sql}: {err}"
        );
        assert_eq!(
            err.code(),
            Some(&expected_state),
            "unexpected SQLSTATE inside {sql}: {err}"
        );
    }
}

fn assert_reader_table_writes_denied(owner: &mut Client, reader: &mut Client, reader_role: &str) {
    for table in READER_WRITE_LOCKED_TABLES {
        for privilege in ["INSERT", "UPDATE", "DELETE"] {
            let allowed: bool = owner
                .query_one(
                    "select has_table_privilege($1::text, $2::text, $3::text)",
                    &[&reader_role, &table, &privilege],
                )
                .expect("has_table_privilege")
                .get(0);
            assert!(
                !allowed,
                "{reader_role} must NOT have {privilege} privilege on {table}"
            );
        }
    }

    let dml_probes = [
        "insert into spawn_events (agent_id, session_id, source, kind, session_seq, recorded_at_ms) \
         values ('a', 's', 'test', '{}'::jsonb, 1, 0)",
        "update spawn_events set session_seq = session_seq where false",
        "delete from spawn_events where false",
        "insert into mission_tasks (mission_id, kind, agent_id, session_id, brief, state, created_by, created_at_ms, updated_at_ms) \
         values (1, 'ephemeral', 'a', 's', 'b', 'assigned', 'test', 0, 0)",
        "update mission_tasks set state = state where false",
        "delete from mission_tasks where false",
        "insert into grading_presets (preset_id, engine_label, model_label, model_profile, cost_rank, state, window_start_ms, created_at_ms, updated_at_ms, last_event) \
         values ('p', 'e', 'm', 'default', 0, 'active', 0, 0, 0, 1)",
        "update grading_presets set state = state where false",
        "delete from grading_presets where false",
        "insert into spawn_agent_queue (terminal_address, agent_id, session_id, principal, idempotency_key, mode, body, position, created_at_ms, updated_at_ms) \
         values ('t1', 'agent_a', 'session_a', 'human', 'k1', 'queue', 'hi', 1024, 0, 0)",
        "update spawn_agent_queue set body = body where false",
        "delete from spawn_agent_queue where false",
    ];
    assert_live_calls_insufficient_privilege(reader, &dml_probes, "spawn_reader DML");
}

/// Issue #98 Item 2: explicit least-privilege matrix for `spawn_human` and
/// `spawn_reader` verified both via catalog privileges and live sessions.
#[test]
fn human_and_reader_least_privilege_contract_matrix() {
    let (store_guard, schema) = store("roles_least_privilege");
    let mut owner = admin(&schema);
    let human_role = common::login(&schema, "spawn_human");
    let reader_role = common::login(&schema, "spawn_reader");

    assert_catalog_function_matrix(
        &mut owner,
        &human_role,
        &HUMAN_ALLOWED_SIGNATURES,
        &OWNER_ONLY_SIGNATURES,
    );

    let mut reader_denied: Vec<&str> = Vec::with_capacity(ALL_HUMAN_SIGNATURES.len() + 4);
    reader_denied.extend_from_slice(&ALL_HUMAN_SIGNATURES);
    reader_denied.extend_from_slice(&[
        "spawn_control_record(jsonb)",
        "spawn_control_apply(jsonb, bigint, bigint)",
        "spawn_control_refold()",
        "spawn_finish(bigint, integer, boolean, text)",
        "spawn_alert_record(jsonb)",
    ]);
    assert_catalog_function_matrix(&mut owner, &reader_role, &[], &reader_denied);

    let mut human = common::as_login(&schema, "spawn_human");
    assert_human_live_entrypoints(&mut human);
    assert_live_calls_insufficient_privilege(&mut human, &OWNER_ONLY_CALLS, "spawn_human");
    drop(human);

    let mut reader = common::as_login(&schema, "spawn_reader");
    let reader_human_calls = [
        "select spawn_human_input('s', 'k', 'hi')",
        "select spawn_human_key('s', 'k', 'enter')",
        "select spawn_human_master_message('k', 'hi', 'auto')",
        "select spawn_human_task('s', 'restart', 'r', 'k')",
        "select spawn_human_resume(1, 1, 'k')",
        "select spawn_human_pause(1, null)",
        "select spawn_human_agent_queue('enqueue', 't1', '{}'::jsonb)",
        "select spawn_human_agent_events_ingest('t1', '{}'::jsonb)",
    ];
    assert_live_calls_insufficient_privilege(&mut reader, &reader_human_calls, "spawn_reader");
    assert_live_calls_insufficient_privilege(&mut reader, &OWNER_ONLY_CALLS, "spawn_reader");
    assert_reader_table_writes_denied(&mut owner, &mut reader, &reader_role);

    drop(reader);
    drop(owner);
    drop(store_guard);
    drop(schema);
}

/// Fix R2 TODO #1: the read-only `spawn_reader` login serves the
/// coordinator view over the contract chain. The three chain functions
/// (`spawn_coord_held_digests`, the walk-back `spawn_coord_valid_digests`
/// and the shared-extension predicate `spawn_coord_shared_extension`) are
/// granted to it; a latest row left with an empty `valid_digests` exercises
/// the walk-back fallback and still yields the whole chain. The reader's
/// `PostgresStore` reads `coordinator_view_inputs` (the `spawn serve`
/// path) as that login. The owner-only contract write, drift write,
/// refold/control entrypoints and a direct table update stay denied with
/// SQLSTATE 42501.
#[test]
fn spawn_reader_reads_the_coordinator_view_chain_but_not_mutators() {
    let (store, schema) = store("roles_reader_coord_view");
    let mut owner = admin(&schema);
    let reader_role = common::login(&schema, "spawn_reader");

    // A three-revision shared-extension chain, as coord_drift's chain
    // tests build it: rev1 holds the exclusive source lease; rev2 and
    // rev3 each only add a shared lease.
    let mission = store
        .mission_add("reader_coord", &json!([READER_VIEW_SOURCE]), "human")
        .expect("a mission");
    let task = store
        .task_assign(
            mission,
            "ephemeral",
            "reader_view",
            "reader_view",
            "default",
        )
        .expect("a task");
    let mut leases = vec![lease("src/a/", Exclusive)];
    let first = contract(task, mission, READER_VIEW_SOURCE, 1, &leases);
    store.task_contract(&first).expect("revision 1");
    let d1 = first.digest().expect("d1 digest");
    leases.push(lease("docs/feature-map/registry.json", Shared));
    let second = contract(task, mission, READER_VIEW_SOURCE, 2, &leases);
    store.task_contract(&second).expect("revision 2");
    let d2 = second.digest().expect("d2 digest");
    leases.push(lease("docs/ops.md", Shared));
    let third = contract(task, mission, READER_VIEW_SOURCE, 3, &leases);
    store.task_contract(&third).expect("revision 3");
    let d3 = third.digest().expect("d3 digest");
    let chain = |digests: &[Sha256]| digests.iter().map(ToString::to_string).collect::<Vec<_>>();
    let full = chain(&[d1, d2, d3]);

    // Catalog-level grant matrix: the three chain entrypoints are executable
    // by the reader; the owner-only contract/drift/refold functions are not.
    assert_catalog_function_matrix(
        &mut owner,
        &reader_role,
        &[
            "spawn_coord_held_digests(bigint,integer)",
            "spawn_coord_shared_extension(jsonb,jsonb)",
            "spawn_coord_valid_digests(bigint,integer,text,jsonb)",
        ],
        &[
            "spawn_task_contract(text)",
            "spawn_task_drifted(jsonb)",
            "spawn_control_refold()",
        ],
    );

    // Leave the latest revision's stored chain empty, as an older binary's
    // fold left it: held_digests must walk back through rev2 and rebuild
    // [d1, d2, d3] via spawn_coord_valid_digests + the extension predicate.
    let emptied = owner
        .execute(
            "update coord_contracts set valid_digests = '{}'::text[] \
              where task = $1 and revision = 3",
            &[&task],
        )
        .expect("empty the latest row");
    assert_eq!(emptied, 1);

    let mut reader = common::as_login(&schema, "spawn_reader");
    let held_latest: Vec<String> = reader
        .query_one("select spawn_coord_held_digests($1, $2)", &[&task, &3_i32])
        .expect("the reader calls spawn_coord_held_digests with the empty-row fallback")
        .get(0);
    assert_eq!(held_latest, full, "the walk-back rebuilds the whole chain");
    let held_first: Vec<String> = reader
        .query_one("select spawn_coord_held_digests($1, $2)", &[&task, &1_i32])
        .expect("the reader reads a filled row directly")
        .get(0);
    assert_eq!(held_first, chain(&[d1]));

    // The coordinator view itself, through a PostgresStore connected as the
    // reader login (the `spawn serve` read path): one open task, latest
    // revision 3 and d3, and the chain-backed drift join still works.
    let reader_url = role_url_with_passfile(&common::schema_url(&schema), "spawn_reader", None)
        .expect("the reader's URL");
    let reader_store = PostgresStore::connect_with_options(
        &reader_url,
        &spawn_postgres::ConnectOptions::default(),
    )
    .expect("the reader store connects");
    let view = reader_store
        .coordinator_view_inputs()
        .expect("the reader reads the coordinator view");
    let tasks = view["tasks"].as_array().expect("the tasks array");
    assert_eq!(
        tasks.len(),
        1,
        "only this case's task is open in its schema"
    );
    assert_eq!(tasks[0]["id"], json!(task));
    assert_eq!(tasks[0]["contract"]["revision"], json!(3));
    assert_eq!(tasks[0]["contract"]["digest"], json!(d3.to_string()));

    // Every owner-only coord mutator stays a 42501 for the reader, live over
    // its own session (not just the catalog ACL).
    assert_live_calls_insufficient_privilege(
        &mut reader,
        &[
            "select spawn_task_contract('{}'::text)",
            "select spawn_task_drifted('{\"type\":\"noop\"}'::jsonb)",
            "select spawn_control_refold()",
            "select spawn_control_record('{\"type\":\"noop\"}'::jsonb)",
            "update coord_contracts set valid_digests = valid_digests where false",
        ],
        "spawn_reader coord chain",
    );

    drop(reader_store);
    drop(reader);
    drop(owner);
    drop(store);
    drop(schema);
}

/// RSI task-contract repair: the contract-write fold
/// (`revision::write_revision` → `stage()` → `coord_store::bundle::fold` →
/// `PostgresStore::fold_bundle`) runs `BUNDLE_HEAD`, whose `latest_handoffs`
/// CTE calls `spawn_coord_task_open(bigint)`. That function is revoked from
/// PUBLIC and was missing from the supervisor EXECUTE allowlist, so the fold
/// failed with `42501 permission denied for function spawn_coord_task_open`
/// for the supervisor login — blocking `spawn task contract --contract-file`,
/// and the same fold behind `task assign --contract-file` and `task split`.
/// The fold must succeed over a store connected as the supervisor login;
/// PUBLIC stays revoked.
#[test]
fn the_supervisor_fold_bundle_can_call_coord_task_open() {
    let (store, schema) = store("roles_sup_fold");
    let mission = store
        .mission_add("roles_sup_fold", &json!([READER_VIEW_SOURCE]), "human")
        .expect("a mission");
    let task = store
        .task_assign(
            mission,
            "ephemeral",
            "roles_sup_fold",
            "roles_sup_fold",
            "default",
        )
        .expect("a task");
    let leases = vec![lease("src/a/", Exclusive)];
    let first = contract(task, mission, READER_VIEW_SOURCE, 1, &leases);
    store.task_contract(&first).expect("revision 1");

    // The CLI write path's store: this database's supervisor login.
    let supervisor_store = common::login_store(&schema, "spawn_supervisor");
    let () = supervisor_store
        .fold_bundle(mission, task, |source| {
            // HANDOFF_PAGE embeds the same `latest_handoffs` CTE.
            source.handoffs(0, 10).map(|_| ())
        })
        .expect("the supervisor folds BUNDLE_HEAD and HANDOFF_PAGE");

    // PUBLIC remains revoked while both supervisor (`BUNDLE_HEAD`) and reader
    // (`dispatch::read_plan` -> `pending_drifts` on `/api/home` and `/api/attention`)
    // can evaluate the pure read-only open-task predicate.
    let mut owner = admin(&schema);
    let supervisor_role = common::login(&schema, "spawn_supervisor");
    assert_catalog_function_matrix(
        &mut owner,
        &supervisor_role,
        &["spawn_coord_task_open(bigint)"],
        &[],
    );
    let public_execute: bool = owner
        .query_one(
            "select has_function_privilege('public', 'spawn_coord_task_open(bigint)', 'execute')",
            &[],
        )
        .expect("PUBLIC's privilege")
        .get(0);
    assert!(
        !public_execute,
        "PUBLIC must not execute spawn_coord_task_open"
    );
    let reader_role = common::login(&schema, "spawn_reader");
    let reader_execute: bool = owner
        .query_one(
            "select has_function_privilege($1::text, 'spawn_coord_task_open(bigint)', 'execute')",
            &[&reader_role],
        )
        .expect("the reader's privilege")
        .get(0);
    assert!(
        reader_execute,
        "the reader runs dispatch::read_plan -> pending_drifts and requires EXECUTE"
    );
    let reader_store = common::login_store(&schema, "spawn_reader");
    assert!(
        reader_store
            .pending_drifts()
            .expect("spawn_reader reads pending_drifts without 42501")
            .is_empty()
    );
    assert_eq!(
        reader_store
            .drift_targets(None, None)
            .expect("spawn_reader reads drift_targets without 42501")
            .len(),
        1
    );

    drop(reader_store);
    drop(supervisor_store);
    drop(owner);
    drop(store);
    drop(schema);
}

/// The supervisor's login reads what `spawn verify list` and Home's remote
/// agents decide on: the control log's records (with the tasks and missions
/// their landings name) and the agent jobs leased to nodes (with the node's
/// name). Before the grants this failed with `42501` for the supervisor,
/// the harness whose terminal runs `spawn verify list`.
#[test]
fn the_supervisor_reads_the_verification_facts_and_the_remote_jobs() {
    let (store, schema) = store("roles_supervisor_reads");
    let mut supervisor = common::as_login(&schema, "spawn_supervisor");
    supervisor
        .query(
            "select e.id, t.id, m.id
               from spawn_events e
               join mission_tasks t
                 on t.id = (e.kind -> 'detail' -> 'record' ->> 'id')::bigint
               join mission_missions m on m.id = t.mission_id
              where e.session_id = 'session_control'
                and e.event_name = 'control.recorded'
                and e.kind -> 'detail' -> 'record' ->> 'type' = 'task.landed'",
            &[],
        )
        .expect("spawn verify list's read");
    supervisor
        .query(
            "select j.job_id, n.name
               from spawn_remote_jobs j
               left join spawn_node_state n on n.node_id = j.node_id
              where j.kind = 'agent' and j.state = 'leased'",
            &[],
        )
        .expect("Home's remote agents' read");
    // Still read-only: no write reaches either table.
    assert_live_calls_insufficient_privilege(
        &mut supervisor,
        &[
            "insert into spawn_events (agent_id, session_id, source, kind, session_seq, \
             recorded_at_ms) values ('a', 's', 'x', '{}'::jsonb, 1, 0)",
            "update spawn_remote_jobs set attempts = attempts where false",
            "delete from spawn_node_state where false",
        ],
        "spawn_supervisor reads",
    );
    drop(supervisor);
    drop(store);
    drop(schema);
}

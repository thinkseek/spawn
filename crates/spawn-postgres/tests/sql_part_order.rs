//! Regression for `rsi/scenarios/check-schema-upgrade.sh`: the scenario applies
//! `sql/schema.sql` first and then every other `sql/*.sql` part in alphabetical
//! glob order. After the tail subsystems were split out of `schema.sql` the
//! per-database logins were provisioned late in `roles_and_grants.sql`, which
//! sorts after `admission.sql`; its grant blocks then failed with
//! `role "spawn_reader_<db>" does not exist`. The parts must apply in that
//! order to an empty database and re-apply over themselves.

use postgres::{Client, NoTls};
use spawn_postgres::testing::TestDatabase;

const LOGIN_BASES: [&str; 4] = [
    "spawn_supervisor",
    "spawn_reader",
    "spawn_human",
    "spawn_node_gateway",
];

fn sql_directory() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("sql")
}

/// The exact script the scenario builds: `schema.sql`, then every remaining
/// `*.sql` part in sorted glob order, separated by a blank line.
fn alphabetical_schema() -> String {
    let dir = sql_directory();
    let mut names: Vec<String> = std::fs::read_dir(&dir)
        .unwrap_or_else(|error| panic!("read directory {}: {error}", dir.display()))
        .filter_map(Result::ok)
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| {
            std::path::Path::new(name)
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("sql"))
                && name != "schema.sql"
        })
        .collect();
    names.sort();
    let read = |name: &str| {
        std::fs::read_to_string(dir.join(name))
            .unwrap_or_else(|error| panic!("read sql/{name}: {error}"))
    };

    let mut script = read("schema.sql");
    for name in names {
        script.push('\n');
        script.push_str(&read(&name));
    }
    script
}

fn apply_script(client: &mut Client, script: &str, label: &str) {
    let mut transaction = client
        .transaction()
        .unwrap_or_else(|error| panic!("begin {label}: {error}"));
    transaction
        .batch_execute(script)
        .unwrap_or_else(|error| panic!("{label} in alphabetical order must apply: {error}"));
    transaction
        .commit()
        .unwrap_or_else(|error| panic!("commit {label}: {error}"));
}

#[test]
fn sql_parts_apply_in_alphabetical_order_and_are_idempotent() {
    let database = TestDatabase::new("sql_alpha_order");
    let mut client = Client::connect(database.url(), NoTls)
        .unwrap_or_else(|error| panic!("connect to fresh database {}: {error}", database.name()));

    let script = alphabetical_schema();
    apply_script(&mut client, &script, "first apply");
    // The scenario applies the candidate schema over itself a second time.
    apply_script(&mut client, &script, "second apply");

    for base in LOGIN_BASES {
        let role: String = client
            .query_one("select spawn_login_role($1)", &[&base])
            .expect("spawn_login_role is installed by schema.sql")
            .get(0);
        let row = client
            .query_one(
                "select exists (select 1 from pg_roles where rolname = $1),
                        coalesce((select rolcanlogin from pg_roles where rolname = $1), false),
                        coalesce(shobj_description(
                            (select oid from pg_roles where rolname = $1), 'pg_authid'), ''
                        ) ~ '^spawn login salt [0-9a-f]{64}$'",
                &[&role],
            )
            .expect("query the provisioned role");
        let exists: bool = row.get(0);
        let can_login: bool = row.get(1);
        let salted: bool = row.get(2);
        assert!(
            exists,
            "{role} must be provisioned before the grant parts run"
        );
        assert!(
            !can_login,
            "{role} is created nologin until passwords are set"
        );
        assert!(salted, "{role} must carry its salt comment");
    }

    // The attention-triage table lives in its consuming part so its
    // `%rowtype` anchor resolves regardless of glob order.
    let reader: String = client
        .query_one("select spawn_login_role('spawn_reader')", &[])
        .expect("reader role name")
        .get(0);
    let usage: bool = client
        .query_one(
            "select has_schema_privilege($1, current_schema(), 'USAGE')",
            &[&reader],
        )
        .expect("schema usage")
        .get(0);
    assert!(usage, "reader needs USAGE on the schema");
    let select_attention: bool = client
        .query_one(
            "select has_table_privilege($1, 'spawn_attention_triage', 'SELECT')",
            &[&reader],
        )
        .expect("attention table grant")
        .get(0);
    assert!(
        select_attention,
        "reader must get SELECT on spawn_attention_triage in every apply order"
    );

    // The push parts revoke reader access themselves; the bulk ALL-TABLES grant
    // in roles_and_grants.sql must not re-open it when that part sorts last.
    let push_reader: bool = client
        .query_one(
            "select has_table_privilege($1, 'spawn_push_vapid', 'SELECT')",
            &[&reader],
        )
        .expect("push table privilege")
        .get(0);
    assert!(
        !push_reader,
        "reader must not read spawn_push_vapid after an alphabetical apply"
    );
}

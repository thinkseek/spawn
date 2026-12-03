//! Permanent black-box follow-up CLI contracts distilled from qa458-r4.
//! Pure parsing already has in-crate tests; these cases exercise the real
//! binary, PostgreSQL validation/storage/list composition, exact replay,
//! and the 32-row cap.

use std::process::Command;

use postgres::{Client, NoTls};
use serde_json::Value;
use spawn_postgres::testing::TestSchema;

const BIN: &str = env!("CARGO_BIN_EXE_spawn");
const SESSION: &str = "session_follow_up_contract";
const KEY: &str = "aged-replay-key";
const NOTE: &str = "aged exact replay note";
const DUE: i64 = 1_700_000_000_000;

struct Run {
    code: i32,
    stdout: String,
    stderr: String,
}

impl Run {
    fn ok(&self) -> &Self {
        assert_eq!(
            self.code, 0,
            "stdout={}\nstderr={}",
            self.stdout, self.stderr
        );
        self
    }

    fn json(&self) -> Value {
        self.ok();
        serde_json::from_str(self.stdout.trim()).expect("JSON stdout")
    }
}

fn spawn(args: &[&str], url: Option<&str>) -> Run {
    let mut command = Command::new(BIN);
    command.args(args);
    if let Some(url) = url {
        command.env("SPAWN_DATABASE_URL", url);
    }
    command
        .env_remove("SPAWN_CONFIG")
        .env_remove("CONFIG_APPLIED_ENV")
        .env_remove("CREDENTIALS_DIRECTORY");
    let output = command.output().expect("run spawn CLI");
    Run {
        code: output.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

struct Ledger {
    admin: Client,
    _schema: TestSchema,
    url: String,
}

impl Ledger {
    fn new(case: &str) -> Self {
        let schema = TestSchema::new(case);
        drop(schema.store());
        let mut admin = Client::connect(schema.url(), NoTls).expect("owner connect");
        admin
            .batch_execute(&format!("set search_path to {schema}"))
            .expect("search path");
        let url = format!("{}?options=-csearch_path%3D{schema}", schema.url());
        Self {
            admin,
            _schema: schema,
            url,
        }
    }

    fn spawn(&self, args: &[&str]) -> Run {
        spawn(args, Some(&self.url))
    }

    fn execute(&mut self, sql: &str) {
        self.admin.batch_execute(sql).expect("seed SQL");
    }

    fn count(&mut self) -> i64 {
        self.admin
            .query_one("select count(*)::bigint from spawn_follow_ups", &[])
            .expect("count rows")
            .get(0)
    }

    fn note(&mut self, key: &str) -> String {
        self.admin
            .query_one("select note from spawn_follow_ups where key = $1", &[&key])
            .expect("stored note")
            .get(0)
    }
}

fn set_args<'a>(session: &'a str, key: &'a str, at: &'a str, note: &'a str) -> Vec<&'a str> {
    vec![
        "follow-up",
        "set",
        "--session",
        session,
        "--key",
        key,
        "--at",
        at,
        "--note",
        note,
        "--json",
    ]
}

fn seed_row(ledger: &mut Ledger, id: i64, key: &str, due: i64) {
    ledger.execute(&format!(
        "insert into spawn_follow_ups \
         (id, session_id, key, due_ms, note, set_by, set_at_ms, status) \
         values ({id}, '{SESSION}', '{key}', {due}, '{NOTE}', 'contract', {due}, 'open')"
    ));
}

#[test]
fn cli_time_flag_errors_keep_exact_wording() {
    let base = [
        "follow-up",
        "set",
        "--session",
        SESSION,
        "--key",
        "k",
        "--note",
        "n",
    ];
    for (flag, value, expected) in [
        (
            "--in",
            "bad",
            "--in must be a whole number of delay milliseconds, not \"bad\"",
        ),
        (
            "--at",
            "bad",
            "--at must be a whole number of epoch milliseconds, not \"bad\"",
        ),
    ] {
        let mut args = base.to_vec();
        args.extend_from_slice(&[flag, value]);
        let run = spawn(&args, None);
        assert_eq!(run.code, 1);
        assert!(run.stderr.contains(expected), "{}", run.stderr);
    }

    let mut both = base.to_vec();
    both.extend_from_slice(&["--in", "60000", "--at", "1700000000000"]);
    assert!(
        spawn(&both, None)
            .stderr
            .contains("--in and --at are mutually exclusive")
    );
    assert!(
        spawn(&base, None)
            .stderr
            .contains("one of --in <delay-ms> or --at <epoch-ms> is required")
    );
}

#[test]
fn cli_redaction_survives_validation_storage_and_list() {
    let mut ledger = Ledger::new("follow_up_contract_redact");
    for (key, note) in [
        ("header", "X-sk-service-account-token: opaquevalue"),
        ("filename", "model-sk-learn-feature-import.json"),
    ] {
        ledger
            .spawn(&[
                "follow-up",
                "set",
                "--session",
                SESSION,
                "--key",
                key,
                "--in",
                "120000",
                "--note",
                note,
                "--json",
            ])
            .ok();
    }
    assert_eq!(
        ledger.note("header"),
        "X-sk-service-account-token: [redacted]"
    );
    assert_eq!(
        ledger.note("filename"),
        "model-sk-learn-feature-import.json"
    );

    let listed = ledger
        .spawn(&["follow-up", "list", "--session", SESSION, "--json"])
        .json();
    let entries = listed.as_array().expect("array");
    assert_eq!(entries.len(), 2);
    assert!(!listed.to_string().contains("opaquevalue"));
    for entry in entries {
        let key = entry["key"].as_str().unwrap();
        let expected = if key == "header" {
            "X-sk-service-account-token: [redacted]"
        } else {
            "model-sk-learn-feature-import.json"
        };
        assert_eq!(entry["note"].as_str(), Some(expected));
    }
}

#[test]
fn cli_aged_and_cap_replays_require_exact_identity() {
    let mut ledger = Ledger::new("follow_up_contract_replay");
    seed_row(&mut ledger, 9711, KEY, DUE);
    let due = DUE.to_string();
    let exact = set_args(SESSION, KEY, &due, NOTE);
    for _ in 0..2 {
        assert_eq!(ledger.spawn(&exact).json()["id"].as_i64(), Some(9711));
    }
    assert_eq!(ledger.count(), 1);

    let changed_due = (DUE + 1).to_string();
    let due_mismatch = set_args(SESSION, KEY, &changed_due, NOTE);
    assert!(ledger.spawn(&due_mismatch).stderr.contains("too soon"));
    let note_mismatch = set_args(SESSION, KEY, &due, "a different note");
    assert!(ledger.spawn(&note_mismatch).stderr.contains("too soon"));
    let key_mismatch = set_args(SESSION, "other-key", &due, NOTE);
    assert!(ledger.spawn(&key_mismatch).stderr.contains("too soon"));
    assert_eq!(ledger.count(), 1);

    // A separate schema gives the cap its own 32-row snapshot.
    let mut cap = Ledger::new("follow_up_contract_cap");
    seed_row(&mut cap, 9701, KEY, DUE);
    for index in 0..31 {
        seed_row(
            &mut cap,
            9702 + index,
            &format!("neighbour-{index}"),
            DUE + 60_000 + index,
        );
    }
    assert_eq!(cap.count(), 32);
    for _ in 0..2 {
        assert_eq!(cap.spawn(&exact).json()["id"].as_i64(), Some(9701));
    }
    assert_eq!(cap.count(), 32);
    for args in [
        set_args(SESSION, KEY, &changed_due, NOTE),
        set_args(SESSION, KEY, &due, "a different note"),
    ] {
        let stderr = cap.spawn(&args).stderr;
        assert!(
            stderr.contains("session already has the maximum of 32 open follow-ups"),
            "{stderr}"
        );
    }
    assert_eq!(cap.count(), 32);
}

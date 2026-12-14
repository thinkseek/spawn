//! Black-box follow-up CLI + PG16 contracts: time-flag wording, secret redaction across
//! validation/storage/list, exact aged-row replay identity, and the 32-row open cap.

use std::process::Command;

use postgres::{Client, NoTls};
use serde_json::Value;
use spawn_postgres::testing::TestSchema;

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
    fn json(&self) -> Value {
        assert_eq!(
            self.code, 0,
            "stdout={} stderr={}",
            self.stdout, self.stderr
        );
        serde_json::from_str(self.stdout.trim()).expect("JSON")
    }
}

fn spawn(args: &[&str], url: Option<&str>) -> Run {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_spawn"));
    cmd.args(args)
        .env_remove("SPAWN_CONFIG")
        .env_remove("CONFIG_APPLIED_ENV")
        .env_remove("CREDENTIALS_DIRECTORY");
    if let Some(u) = url {
        cmd.env("SPAWN_DATABASE_URL", u);
    }
    let out = cmd.output().expect("run spawn");
    Run {
        code: out.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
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
        let mut admin = Client::connect(schema.url(), NoTls).unwrap();
        admin
            .batch_execute(&format!("set search_path to {schema}"))
            .unwrap();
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
    fn count(&mut self) -> i64 {
        self.admin
            .query_one("select count(*)::bigint from spawn_follow_ups", &[])
            .unwrap()
            .get(0)
    }
    fn seed(&mut self, id: i64, key: &str, due: i64) {
        self.admin.batch_execute(&format!("insert into spawn_follow_ups (id, session_id, key, due_ms, note, set_by, set_at_ms, status) values ({id}, '{SESSION}', '{key}', {due}, '{NOTE}', 'contract', {due}, 'open')")).unwrap();
    }
}

#[test]
fn follow_up_cli_flags_redaction_aged_replay_and_32_cap_contracts() {
    // 1. Offline time-flag error wording.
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
    for (extra, needle) in [
        (
            &["--in", "bad"][..],
            "--in must be a whole number of delay milliseconds, not \"bad\"",
        ),
        (
            &["--at", "bad"],
            "--at must be a whole number of epoch milliseconds, not \"bad\"",
        ),
        (
            &["--in", "60000", "--at", "1700000000000"],
            "--in and --at are mutually exclusive",
        ),
        (&[], "one of --in <delay-ms> or --at <epoch-ms> is required"),
    ] {
        let mut args = base.to_vec();
        args.extend_from_slice(extra);
        let r = spawn(&args, None);
        assert!(r.code == 1 && r.stderr.contains(needle), "{}", r.stderr);
    }

    // 2. Redaction persists in PG and list output while preserving benign filenames.
    let mut red = Ledger::new("follow_up_contract_redact");
    for (k, n) in [
        ("header", "X-sk-service-account-token: opaquevalue"),
        ("filename", "model-sk-learn-feature-import.json"),
    ] {
        assert_eq!(
            red.spawn(&[
                "follow-up",
                "set",
                "--session",
                SESSION,
                "--key",
                k,
                "--in",
                "120000",
                "--note",
                n,
                "--json"
            ])
            .code,
            0
        );
    }
    let note_of = |c: &mut Client, k: &str| {
        c.query_one("select note from spawn_follow_ups where key = $1", &[&k])
            .unwrap()
            .get::<_, String>(0)
    };
    assert_eq!(
        note_of(&mut red.admin, "header"),
        "X-sk-service-account-token: [redacted]"
    );
    assert_eq!(
        note_of(&mut red.admin, "filename"),
        "model-sk-learn-feature-import.json"
    );
    let listed = red
        .spawn(&["follow-up", "list", "--session", SESSION, "--json"])
        .json();
    assert_eq!(listed.as_array().unwrap().len(), 2);
    assert!(!listed.to_string().contains("opaquevalue"));
}

#[test]
fn follow_up_aged_replay_and_32_cap_contracts() {
    let mut rep = Ledger::new("follow_up_contract_replay");
    rep.seed(9711, KEY, DUE);
    let (due_s, due_p1) = (DUE.to_string(), (DUE + 1).to_string());
    let set = |l: &Ledger, k: &str, at: &str, n: &str| {
        l.spawn(&[
            "follow-up",
            "set",
            "--session",
            SESSION,
            "--key",
            k,
            "--at",
            at,
            "--note",
            n,
            "--json",
        ])
    };
    for _ in 0..2 {
        assert_eq!(set(&rep, KEY, &due_s, NOTE).json()["id"], 9711);
    }
    for (k, at, n) in [
        (KEY, due_p1.as_str(), NOTE),
        (KEY, due_s.as_str(), "other"),
        ("other-key", due_s.as_str(), NOTE),
    ] {
        assert!(set(&rep, k, at, n).stderr.contains("too soon"));
    }
    assert_eq!(rep.count(), 1);

    let mut cap = Ledger::new("follow_up_contract_cap");
    cap.seed(9701, KEY, DUE);
    for i in 0..31 {
        cap.seed(9702 + i, &format!("n-{i}"), DUE + 60_000 + i);
    }
    assert_eq!(cap.count(), 32);
    for _ in 0..2 {
        assert_eq!(set(&cap, KEY, &due_s, NOTE).json()["id"], 9701);
    }
    for (k, at, n) in [(KEY, due_p1.as_str(), NOTE), (KEY, due_s.as_str(), "other")] {
        assert!(
            set(&cap, k, at, n)
                .stderr
                .contains("session already has the maximum of 32 open follow-ups")
        );
    }
    assert_eq!(cap.count(), 32);
}

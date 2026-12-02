//! Independent Seed QA R4 for PR #458 (issues #435 / #440 / #442) —
//! black-box coverage of the real `spawn follow-up` CLI.
//!
//! This is a binary-only crate, so every assertion here drives the built
//! `spawn` executable through `CARGO_BIN_EXE_spawn`; the in-crate
//! `follow_up_files::collect` / `log_safe` unit matrix is exercised separately
//! by the mandated `cargo test -p spawn-cli --bin spawn follow_up` gate.
//!
//! Every database-backed test owns a disposable migrated schema via
//! [`spawn_postgres::testing::TestSchema`] (the test process uses
//! `SPAWN_TEST_DATABASE_URL`); each black-box child receives an explicit
//! `SPAWN_DATABASE_URL` whose `options=-csearch_path=` points at that schema,
//! so the suite stays parallel-safe with only `SPAWN_TEST_DATABASE_URL` set in
//! the parent and ambient `SPAWN_DATABASE_URL` unset.
//!
//! Coverage (one focused test per contract):
//!
//! * exact parse wording for non-numeric `--in` / `--at`, mutual exclusion and
//!   the missing-time usage; the `follow-up` usage/unknown-verb surfaces; the
//!   removed top-level `dispatch` word stays an unknown command (the collector
//!   step is internal to `spawn loop`, not a public CLI verb);
//! * `set --in --json` due projection and the open `list --json` shape;
//! * the exact R5 global redact pair end-to-end through CLI validation,
//!   persistence and list output (`X-sk-service-account-token: opaquevalue`
//!   → `X-sk-service-account-token: [redacted]`;
//!   `model-sk-learn-feature-import.json` unchanged), including direct
//!   column reads;
//! * the human-form set line and the U+0080 / whitespace key refusals;
//! * `cancel --json`, open/`--all` list visibility, repeat-cancel no-op and
//!   the missing-id SQL error;
//! * #440 exact-4-field replay parity through the CLI+SQL stack for an aged
//!   `{"at"}` row and a full cap-32 snapshot: a verbatim repeat returns the
//!   SEEDED id (twice) with no duplicate row, while one-ms due / note / key
//!   mismatches fail closed with the original refusal wording.

use std::fmt::Write as _;
use std::process::Command;

use postgres::{Client, NoTls};
use serde_json::Value;
use spawn_postgres::testing::TestSchema;

/// The built `spawn` binary under test (cargo provides this for integration
/// targets of the `spawn-cli` package).
const BIN: &str = env!("CARGO_BIN_EXE_spawn");

const BASIC_SESSION: &str = "session_qa458_r4_cli_basic";
const REDACT_SESSION: &str = "session_qa458_r4_cli_redact";
const KEYS_SESSION: &str = "session_qa458_r4_cli_keys";
const CANCEL_SESSION: &str = "session_qa458_r4_cli_cancel";

const REPLAY_SESSION: &str = "session_qa458_r4_cli_replay";
const REPLAY_KEY: &str = "qa458_r4_aged_replay_key";
const REPLAY_NOTE: &str = "qa458 r4 aged exact replay note";
/// 2023-11-14 epoch ms: decisively in the past relative to the 2026 clock.
const REPLAY_DUE_MS: i64 = 1_700_000_000_000;
const REPLAY_SEEDED_ID: i64 = 9_711;

const CAP_SESSION: &str = "session_qa458_r4_cli_cap";
const CAP_MATCH_KEY: &str = "qa458_r4_cap_match_key";
const CAP_MATCH_NOTE: &str = "qa458 r4 cap32 exact replay note";
const CAP_DUE_MS: i64 = 1_700_000_000_000;
const CAP_MATCH_ID: i64 = 9_701;
/// 31 neighbours plus the match row make the exact cap of 32 open rows.
const CAP_NEIGHBOUR_COUNT: i64 = 31;

/// A captured child invocation.
struct Run {
    code: i32,
    stdout: String,
    stderr: String,
}

impl Run {
    fn assert_success(&self) {
        assert_eq!(
            self.code, 0,
            "spawn exited nonzero\n--- stdout ---\n{}\n--- stderr ---\n{}",
            self.stdout, self.stderr
        );
    }

    fn json(&self) -> Value {
        self.assert_success();
        serde_json::from_str(self.stdout.trim()).expect("stdout is a JSON document")
    }

    fn json_array(&self) -> Vec<Value> {
        let value = self.json();
        value
            .as_array()
            .cloned()
            .expect("`spawn follow-up list --json` prints a JSON array")
    }
}

/// Run the binary with `args`; when `db_url` is given the child gets an
/// explicit `SPAWN_DATABASE_URL` (black-box children are allowed their own
/// database configuration). Config/credential injection from the ambient
/// shell is removed so the run is hermetic.
fn run_spawn(args: &[&str], db_url: Option<&str>) -> Run {
    let mut command = Command::new(BIN);
    command.args(args);
    if let Some(url) = db_url {
        command.env("SPAWN_DATABASE_URL", url);
    }
    command
        .env_remove("SPAWN_CONFIG")
        .env_remove("CONFIG_APPLIED_ENV")
        .env_remove("CREDENTIALS_DIRECTORY");
    let output = command
        .output()
        .unwrap_or_else(|error| panic!("execute {BIN}: {error}"));
    Run {
        code: output.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

/// Current wall-clock epoch milliseconds (same host as the ephemeral PG
/// cluster, so it is comparable with the database clock the CLI validates
/// `--in` against).
fn now_epoch_ms() -> i64 {
    let duration = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("system clock is after the epoch");
    i64::try_from(duration.as_millis()).expect("epoch millis fit i64")
}

/// One disposable migrated schema plus an owner connection and the child URL
/// carrying the schema as `search_path`. The schema guard is held by value for
/// its [`Drop`] cascade; fields are declared so the client drops first.
struct Ledger {
    admin: Client,
    /// RAII guard: dropping this cascades the disposable schema.
    _schema: TestSchema,
    child_url: String,
}

impl Ledger {
    fn new(case: &str) -> Self {
        let schema = TestSchema::new(case);
        // `store()` creates and migrates the schema when absent.
        let migrated = schema.store();
        drop(migrated);
        let mut admin = Client::connect(schema.url(), NoTls).expect("owner connect to test DB");
        admin
            .batch_execute(&format!("set search_path to {}", schema.name()))
            .expect("select the disposable schema");
        let child_url = format!("{}?options=-csearch_path%3D{}", schema.url(), schema.name());
        Self {
            admin,
            _schema: schema,
            child_url,
        }
    }

    fn seed(&mut self, sql: &str) {
        self.admin
            .batch_execute(sql)
            .unwrap_or_else(|error| panic!("seed SQL failed: {error}\nSQL: {sql}"));
    }

    fn count_session(&mut self, session: &str) -> i64 {
        self.admin
            .query_one(
                "select count(*)::bigint from spawn_follow_ups where session_id = $1",
                &[&session],
            )
            .expect("count session rows")
            .get(0)
    }

    fn note_for_key(&mut self, session: &str, key: &str) -> String {
        self.admin
            .query_one(
                "select note from spawn_follow_ups \
                 where session_id = $1 and key = $2",
                &[&session, &key],
            )
            .expect("read stored note")
            .get(0)
    }

    fn spawn(&self, args: &[&str]) -> Run {
        run_spawn(args, Some(&self.child_url))
    }
}

/// Seed the single aged replay row used by the #440 exact-identity tests.
fn seed_aged_replay_row(ledger: &mut Ledger) {
    ledger.seed(&format!(
        "insert into spawn_follow_ups \
         (id, session_id, key, due_ms, note, set_by, set_at_ms, status) \
         values ({REPLAY_SEEDED_ID}, '{REPLAY_SESSION}', '{REPLAY_KEY}', \
                 {REPLAY_DUE_MS}, '{REPLAY_NOTE}', 'qa458_r4_seed', \
                 {REPLAY_DUE_MS}, 'open')"
    ));
}

/// Seed the full cap-32 snapshot: the exact match row at id 9701 plus 31
/// distinct neighbour rows (ids 9702..=9732).
fn seed_cap32_snapshot(ledger: &mut Ledger) {
    let mut sql = String::from(
        "insert into spawn_follow_ups \
         (id, session_id, key, due_ms, note, set_by, set_at_ms, status) values ",
    );
    write!(
        sql,
        "({CAP_MATCH_ID}, '{CAP_SESSION}', '{CAP_MATCH_KEY}', {CAP_DUE_MS}, \
         '{CAP_MATCH_NOTE}', 'qa458_r4_seed', {CAP_DUE_MS}, 'open')"
    )
    .expect("write the cap match row");
    for index in 0..CAP_NEIGHBOUR_COUNT {
        let id = 9_702 + index;
        let key = format!("qa458_r4_cap_neighbour_{index}");
        let due = CAP_DUE_MS + 60_000 + index * 1_000;
        let note = format!("qa458 r4 cap neighbour note {index}");
        write!(
            sql,
            ", ({id}, '{CAP_SESSION}', '{key}', {due}, '{note}', \
             'qa458_r4_seed', {due}, 'open')"
        )
        .expect("write a cap neighbour row");
    }
    ledger.seed(&sql);
}

// ---------------------------------------------------------------------------
// Area (2): exact parse wording for the time flags
// ---------------------------------------------------------------------------

#[test]
fn qa458_r4_cli_parse_numeric_time_wording_exact() {
    // Non-numeric `--in`: the exact mandated wording reaches stderr with the
    // `spawn:` prefix and exit code 1, and no store is opened first.
    let run = run_spawn(
        &[
            "follow-up",
            "set",
            "--session",
            "session_qa458_r4_parse",
            "--key",
            "k",
            "--note",
            "n",
            "--in",
            "bad",
        ],
        None,
    );
    assert_eq!(run.code, 1, "{}", run.stdout);
    assert!(
        run.stderr
            .contains("spawn: --in must be a whole number of delay milliseconds, not \"bad\""),
        "unexpected stderr: {}",
        run.stderr
    );

    // Non-numeric `--at` names epoch milliseconds.
    let run = run_spawn(
        &[
            "follow-up",
            "set",
            "--session",
            "session_qa458_r4_parse",
            "--key",
            "k",
            "--note",
            "n",
            "--at",
            "bad",
        ],
        None,
    );
    assert_eq!(run.code, 1);
    assert!(
        run.stderr
            .contains("spawn: --at must be a whole number of epoch milliseconds, not \"bad\""),
        "unexpected stderr: {}",
        run.stderr
    );

    // `--in` and `--at` together are rejected before the store.
    let run = run_spawn(
        &[
            "follow-up",
            "set",
            "--session",
            "session_qa458_r4_parse",
            "--key",
            "k",
            "--note",
            "n",
            "--in",
            "60000",
            "--at",
            "1700000000000",
        ],
        None,
    );
    assert_eq!(run.code, 1);
    assert!(
        run.stderr.contains("--in and --at are mutually exclusive"),
        "{}",
        run.stderr
    );

    // Neither time flag.
    let run = run_spawn(
        &[
            "follow-up",
            "set",
            "--session",
            "session_qa458_r4_parse",
            "--key",
            "k",
            "--note",
            "n",
        ],
        None,
    );
    assert_eq!(run.code, 1);
    assert!(
        run.stderr
            .contains("one of --in <delay-ms> or --at <epoch-ms> is required"),
        "{}",
        run.stderr
    );
}

// ---------------------------------------------------------------------------
// Area (2): usage surfaces and the removed `dispatch` public verb
// ---------------------------------------------------------------------------

#[test]
fn qa458_r4_cli_usage_unknown_verb_removed_dispatch_and_version() {
    // `spawn follow-up` with no verb prints the canonical usage.
    let run = run_spawn(&["follow-up"], None);
    assert_eq!(run.code, 1);
    assert!(
        run.stderr
            .contains("usage: spawn follow-up set --session <session_id>"),
        "{}",
        run.stderr
    );

    // Unknown follow-up verb.
    let run = run_spawn(&["follow-up", "frobnicate"], None);
    assert_eq!(run.code, 1);
    assert!(
        run.stderr.contains("unknown follow-up verb \"frobnicate\""),
        "{}",
        run.stderr
    );

    // The `dispatch` word was removed from the public command table: the
    // collector/dispatch step runs only inside `spawn loop`. Both bare and
    // with a sub-word must be an unknown-command failure.
    let run = run_spawn(&["dispatch"], None);
    assert_eq!(run.code, 1);
    assert!(
        run.stderr.contains("spawn: unknown command dispatch"),
        "{}",
        run.stderr
    );
    let run = run_spawn(&["dispatch", "step"], None);
    assert_eq!(run.code, 1);
    assert!(
        run.stderr.contains("unknown command dispatch"),
        "{}",
        run.stderr
    );

    // A retained top-level command still executes through the same binary.
    let run = run_spawn(&["version"], None);
    run.assert_success();
    assert!(
        run.stdout.starts_with("spawn "),
        "version output: {}",
        run.stdout
    );
}

// ---------------------------------------------------------------------------
// Black-box set/list shape with `--in` projection
// ---------------------------------------------------------------------------

#[test]
fn qa458_r4_cli_set_json_due_window_and_open_list() {
    let ledger = Ledger::new("qa458_r4_cli_basic");

    // Basic JSON `--in` set; the due is projected from the local clock.
    let before = now_epoch_ms();
    let set_run = ledger.spawn(&[
        "follow-up",
        "set",
        "--session",
        BASIC_SESSION,
        "--key",
        "qa458_r4_basic_key",
        "--in",
        "120000",
        "--note",
        "qa458 r4 black box basic note",
        "--json",
    ]);
    let set_json = set_run.json();
    let basic_id = set_json["id"].as_i64().expect("set returns an id");
    assert!(basic_id > 0);
    assert_eq!(set_json["session_id"].as_str(), Some(BASIC_SESSION));
    assert_eq!(set_json["key"].as_str(), Some("qa458_r4_basic_key"));
    let due_ms = set_json["due_ms"].as_i64().expect("due_ms");
    assert!(
        due_ms - before >= 115_000 && due_ms - before <= 125_000,
        "In(120000) due {due_ms} is ~120 s after local clock {before}"
    );

    // Open JSON list shows the waiting row with the stable note.
    let entries = ledger
        .spawn(&["follow-up", "list", "--session", BASIC_SESSION, "--json"])
        .json_array();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["id"].as_i64(), Some(basic_id));
    assert_eq!(entries[0]["state"].as_str(), Some("waiting"));
    assert_eq!(
        entries[0]["note"].as_str(),
        Some("qa458 r4 black box basic note")
    );
    assert_eq!(entries[0]["resolution"]["status"].as_str(), Some("open"));
}

// ---------------------------------------------------------------------------
// The exact R5 global redact pair through CLI validation + PG + list face
// ---------------------------------------------------------------------------

#[test]
fn qa458_r4_cli_redact_pair_persisted_and_listed() {
    let mut ledger = Ledger::new("qa458_r4_cli_redact");

    let header_run = ledger.spawn(&[
        "follow-up",
        "set",
        "--session",
        REDACT_SESSION,
        "--key",
        "qa458_r4_header_redact",
        "--in",
        "120000",
        "--note",
        "X-sk-service-account-token: opaquevalue",
        "--json",
    ]);
    header_run.assert_success();
    let filename_run = ledger.spawn(&[
        "follow-up",
        "set",
        "--session",
        REDACT_SESSION,
        "--key",
        "qa458_r4_filename_unchanged",
        "--in",
        "120000",
        "--note",
        "model-sk-learn-feature-import.json",
        "--json",
    ]);
    filename_run.assert_success();

    let list_run = ledger.spawn(&["follow-up", "list", "--session", REDACT_SESSION, "--json"]);
    let entries = list_run.json_array();
    assert_eq!(entries.len(), 2);
    let find_entry = |key: &str| {
        entries
            .iter()
            .find(|entry| entry["key"].as_str() == Some(key))
            .unwrap_or_else(|| panic!("list entry for key {key}: {entries:?}"))
    };
    assert_eq!(
        find_entry("qa458_r4_header_redact")["note"].as_str(),
        Some("X-sk-service-account-token: [redacted]")
    );
    assert_eq!(
        find_entry("qa458_r4_filename_unchanged")["note"].as_str(),
        Some("model-sk-learn-feature-import.json")
    );
    assert!(
        !list_run.stdout.contains("opaquevalue"),
        "the raw header value must never reach list stdout: {}",
        list_run.stdout
    );

    // The persisted columns carry the same redacted / unchanged forms
    // (redaction happens in the validated Request before the SQL write).
    assert_eq!(
        ledger.note_for_key(REDACT_SESSION, "qa458_r4_header_redact"),
        "X-sk-service-account-token: [redacted]"
    );
    assert_eq!(
        ledger.note_for_key(REDACT_SESSION, "qa458_r4_filename_unchanged"),
        "model-sk-learn-feature-import.json"
    );
}

// ---------------------------------------------------------------------------
// Human-form set line and strict key refusals through the real CLI
// ---------------------------------------------------------------------------

#[test]
fn qa458_r4_cli_human_form_line_and_key_refusals() {
    let mut ledger = Ledger::new("qa458_r4_cli_keys");

    // Human-form (non-JSON) set prints the canonical line.
    let human_run = ledger.spawn(&[
        "follow-up",
        "set",
        "--session",
        KEYS_SESSION,
        "--key",
        "qa458_r4_human_form",
        "--in",
        "120000",
        "--note",
        "qa458 r4 human form line",
    ]);
    human_run.assert_success();
    assert!(
        human_run
            .stdout
            .contains("set: session=session_qa458_r4_cli_keys"),
        "human set line: {}",
        human_run.stdout
    );
    assert!(
        human_run.stdout.contains("key=qa458_r4_human_form due_ms="),
        "human set line: {}",
        human_run.stdout
    );
    assert!(
        human_run.stdout.starts_with("follow-up #"),
        "human set line prefix: {}",
        human_run.stdout
    );

    // A control-character key is refused by strict validation after the
    // store opens (the cap is far below 32 here), with the closed wording.
    let control_key_run = ledger.spawn(&[
        "follow-up",
        "set",
        "--session",
        KEYS_SESSION,
        "--key",
        "k\u{80}c1",
        "--in",
        "120000",
        "--note",
        "control key black-box probe",
    ]);
    assert_eq!(control_key_run.code, 1);
    assert!(
        control_key_run
            .stderr
            .contains("follow-up key must not contain control characters"),
        "{}",
        control_key_run.stderr
    );

    // A whitespace-only key is refused as Key(Empty).
    let blank_key_run = ledger.spawn(&[
        "follow-up",
        "set",
        "--session",
        KEYS_SESSION,
        "--key",
        "   ",
        "--in",
        "120000",
        "--note",
        "blank key black-box probe",
    ]);
    assert_eq!(blank_key_run.code, 1);
    assert!(
        blank_key_run
            .stderr
            .contains("follow-up key must not be empty or whitespace-only"),
        "{}",
        blank_key_run.stderr
    );

    // The two refused keys wrote nothing: only the human-form row exists.
    assert_eq!(ledger.count_session(KEYS_SESSION), 1);
}

// ---------------------------------------------------------------------------
// cancel JSON, open/--all visibility, repeat no-op and missing id
// ---------------------------------------------------------------------------

#[test]
fn qa458_r4_cli_cancel_json_list_all_repeat_and_missing() {
    let ledger = Ledger::new("qa458_r4_cli_cancel");

    let set_run = ledger.spawn(&[
        "follow-up",
        "set",
        "--session",
        CANCEL_SESSION,
        "--key",
        "qa458_r4_cancel_key",
        "--in",
        "120000",
        "--note",
        "qa458 r4 cancel lifecycle note",
        "--json",
    ]);
    let basic_id = set_run.json()["id"].as_i64().expect("set returns an id");

    // Cancel as JSON.
    let cancel_run = ledger.spawn(&[
        "follow-up",
        "cancel",
        "--id",
        &basic_id.to_string(),
        "--json",
    ]);
    let cancel_json = cancel_run.json();
    assert_eq!(cancel_json["cancelled"].as_bool(), Some(true));
    assert_eq!(cancel_json["id"].as_i64(), Some(basic_id));

    // The open-only list is empty; --all keeps the row as cancelled.
    let open_entries = ledger
        .spawn(&["follow-up", "list", "--session", CANCEL_SESSION, "--json"])
        .json_array();
    assert!(
        open_entries.is_empty(),
        "open list after cancel: {open_entries:?}"
    );

    let all_entries = ledger
        .spawn(&[
            "follow-up",
            "list",
            "--session",
            CANCEL_SESSION,
            "--all",
            "--json",
        ])
        .json_array();
    assert_eq!(all_entries.len(), 1);
    let cancelled = &all_entries[0];
    assert_eq!(cancelled["id"].as_i64(), Some(basic_id));
    assert_eq!(
        cancelled["resolution"]["status"].as_str(),
        Some("cancelled")
    );
    assert_eq!(cancelled["state"].as_str(), Some("cancelled"));

    // Repeating the cancel is a successful SQL no-op with the human line.
    let repeat_cancel = ledger.spawn(&["follow-up", "cancel", "--id", &basic_id.to_string()]);
    repeat_cancel.assert_success();
    assert!(
        repeat_cancel
            .stdout
            .contains(&format!("follow-up #{basic_id} cancelled")),
        "{}",
        repeat_cancel.stdout
    );

    // Cancelling an id that does not exist surfaces the SQL P0002 message.
    let missing_cancel = ledger.spawn(&["follow-up", "cancel", "--id", "999999999"]);
    assert_eq!(missing_cancel.code, 1);
    assert!(
        missing_cancel.stderr.contains("does not exist"),
        "{}",
        missing_cancel.stderr
    );
}

// ---------------------------------------------------------------------------
// #440 aged At exact-4-field replay: idempotent seeded-id return
// ---------------------------------------------------------------------------

#[test]
fn qa458_r4_cli_aged_at_exact_replay_returns_seeded_id_twice() {
    let mut ledger = Ledger::new("qa458_r4_cli_aged_ok");
    seed_aged_replay_row(&mut ledger);
    assert_eq!(ledger.count_session(REPLAY_SESSION), 1);

    let due_text = REPLAY_DUE_MS.to_string();
    let replay_args = [
        "follow-up",
        "set",
        "--session",
        REPLAY_SESSION,
        "--key",
        REPLAY_KEY,
        "--at",
        &due_text,
        "--note",
        REPLAY_NOTE,
        "--json",
    ];

    // The verbatim retry: ordinary validation refuses the aged lead
    // (TooSoon), the core replay rescue matches the exact four fields, and
    // the SQL idempotency path returns the SEEDED id rather than inserting.
    let first = ledger.spawn(&replay_args);
    let first_json = first.json();
    assert_eq!(
        first_json["id"].as_i64(),
        Some(REPLAY_SEEDED_ID),
        "aged exact replay must return the seeded id: stdout={} stderr={}",
        first.stdout,
        first.stderr
    );
    assert_eq!(ledger.count_session(REPLAY_SESSION), 1, "no duplicate row");

    // A second verbatim retry is equally idempotent.
    let second = ledger.spawn(&replay_args);
    assert_eq!(second.json()["id"].as_i64(), Some(REPLAY_SEEDED_ID));
    assert_eq!(ledger.count_session(REPLAY_SESSION), 1);
}

// ---------------------------------------------------------------------------
// #440 aged At replay mismatches fail closed with the Time refusal
// ---------------------------------------------------------------------------

#[test]
fn qa458_r4_cli_aged_at_mismatches_fail_closed_without_duplicate() {
    let mut ledger = Ledger::new("qa458_r4_cli_aged_mismatch");
    seed_aged_replay_row(&mut ledger);
    assert_eq!(ledger.count_session(REPLAY_SESSION), 1);

    // One-millisecond due mismatch: no identity match; the original Time
    // refusal propagates and nothing is written.
    let due_plus_one = (REPLAY_DUE_MS + 1).to_string();
    let due_mismatch = ledger.spawn(&[
        "follow-up",
        "set",
        "--session",
        REPLAY_SESSION,
        "--key",
        REPLAY_KEY,
        "--at",
        &due_plus_one,
        "--note",
        REPLAY_NOTE,
    ]);
    assert_eq!(due_mismatch.code, 1);
    assert!(
        due_mismatch.stderr.contains("too soon"),
        "{}",
        due_mismatch.stderr
    );
    assert_eq!(ledger.count_session(REPLAY_SESSION), 1);

    // Note mismatch (same due/key): the redacted-note field differs, so the
    // rescue fails closed with the same Time refusal.
    let due_text = REPLAY_DUE_MS.to_string();
    let note_mismatch = ledger.spawn(&[
        "follow-up",
        "set",
        "--session",
        REPLAY_SESSION,
        "--key",
        REPLAY_KEY,
        "--at",
        &due_text,
        "--note",
        "qa458 r4 a different replay note",
    ]);
    assert_eq!(note_mismatch.code, 1);
    assert!(
        note_mismatch.stderr.contains("too soon"),
        "{}",
        note_mismatch.stderr
    );
    assert_eq!(ledger.count_session(REPLAY_SESSION), 1);

    // A different key on the same aged due likewise fails closed.
    let key_mismatch = ledger.spawn(&[
        "follow-up",
        "set",
        "--session",
        REPLAY_SESSION,
        "--key",
        "qa458_r4_other_replay_key",
        "--at",
        &due_text,
        "--note",
        REPLAY_NOTE,
    ]);
    assert_eq!(key_mismatch.code, 1);
    assert!(
        key_mismatch.stderr.contains("too soon"),
        "{}",
        key_mismatch.stderr
    );
    assert_eq!(ledger.count_session(REPLAY_SESSION), 1);
}

// ---------------------------------------------------------------------------
// #440 cap=32 exact replay returns the seeded match id, twice
// ---------------------------------------------------------------------------

#[test]
fn qa458_r4_cli_cap32_exact_replay_returns_seeded_id_twice() {
    let mut ledger = Ledger::new("qa458_r4_cli_cap32_ok");
    seed_cap32_snapshot(&mut ledger);
    assert_eq!(ledger.count_session(CAP_SESSION), 32);

    let due_text = CAP_DUE_MS.to_string();
    let replay_args = [
        "follow-up",
        "set",
        "--session",
        CAP_SESSION,
        "--key",
        CAP_MATCH_KEY,
        "--at",
        &due_text,
        "--note",
        CAP_MATCH_NOTE,
        "--json",
    ];

    // At open_count == 32 the ordinary validator returns TooManyOpen first;
    // the exact four-field replay against the 32-row snapshot rescues and the
    // SQL idempotency path returns the match's seeded id.
    let first = ledger.spawn(&replay_args);
    let first_json = first.json();
    assert_eq!(
        first_json["id"].as_i64(),
        Some(CAP_MATCH_ID),
        "cap-32 exact replay must return seeded id {CAP_MATCH_ID}: stdout={} stderr={}",
        first.stdout,
        first.stderr
    );
    assert_eq!(
        ledger.count_session(CAP_SESSION),
        32,
        "cap stays at 32 rows"
    );

    let second = ledger.spawn(&replay_args);
    assert_eq!(second.json()["id"].as_i64(), Some(CAP_MATCH_ID));
    assert_eq!(ledger.count_session(CAP_SESSION), 32);
}

// ---------------------------------------------------------------------------
// #440 cap=32 mismatches keep the cap and the closed TooManyOpen wording
// ---------------------------------------------------------------------------

#[test]
fn qa458_r4_cli_cap32_mismatches_keep_cap_and_too_many_open() {
    let mut ledger = Ledger::new("qa458_r4_cli_cap32_mismatch");
    seed_cap32_snapshot(&mut ledger);
    assert_eq!(ledger.count_session(CAP_SESSION), 32);

    // A one-ms due mismatch at the cap: cap refusal is the entry arm and no
    // identity matches, so the closed TooManyOpen wording stands.
    let due_plus_one = (CAP_DUE_MS + 1).to_string();
    let mismatch = ledger.spawn(&[
        "follow-up",
        "set",
        "--session",
        CAP_SESSION,
        "--key",
        CAP_MATCH_KEY,
        "--at",
        &due_plus_one,
        "--note",
        CAP_MATCH_NOTE,
    ]);
    assert_eq!(mismatch.code, 1);
    assert!(
        mismatch
            .stderr
            .contains("session already has the maximum of 32 open follow-ups"),
        "{}",
        mismatch.stderr
    );
    assert_eq!(ledger.count_session(CAP_SESSION), 32);

    // A different note at the cap likewise cannot build the exact identity.
    let due_text = CAP_DUE_MS.to_string();
    let note_mismatch = ledger.spawn(&[
        "follow-up",
        "set",
        "--session",
        CAP_SESSION,
        "--key",
        CAP_MATCH_KEY,
        "--at",
        &due_text,
        "--note",
        "qa458 r4 cap different note",
    ]);
    assert_eq!(note_mismatch.code, 1);
    assert!(
        note_mismatch
            .stderr
            .contains("session already has the maximum of 32 open follow-ups"),
        "{}",
        note_mismatch.stderr
    );
    assert_eq!(ledger.count_session(CAP_SESSION), 32);
}

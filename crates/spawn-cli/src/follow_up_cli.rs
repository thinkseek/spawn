//! `spawn follow-up set|list|cancel` — the owner CLI for the wake-on-record
//! follow-up ledger (issue #418, epic #426).
//!
//! The ledger's validation, closed status ADT and clock classification live
//! in [`spawn_core::follow_up`]; this module only parses flags, opens the
//! owner store and prints the canonical shapes. `set` builds a
//! [`spawn_core::follow_up::Request`] and validates it through
//! [`spawn_core::follow_up::Request::validate_with_open_replay`] against the
//! database clock and the session's current open rows, so the CLI enforces
//! the same key, note, time and 32-open cap bounds as the SQL definer
//! function while an exact verbatim replay of an existing open row reaches
//! the SQL idempotency path instead of being refused for an aged lead or a
//! full cap (issue #440). `list`
//! classifies every row with [`spawn_core::follow_up::state`] and, without
//! `--all`, shows only rows whose resolution is still
//! [`Resolution::Open`] (`waiting`/`due`); `cancel` closes one open row.

use serde_json::{Value, json};
use spawn_core::follow_up::{FollowUpId, Request, Resolution, When, state};
use spawn_core::id::SessionId;
use spawn_core::time::Timestamp;

use crate::Flags;

/// The usage of `spawn follow-up`, the only copy (main's help reads it).
pub(crate) const USAGE: &str = "usage: spawn follow-up set --session <session_id> --key <key> (--in <ms> | --at <epoch_ms>) --note <note> [--json]\n       spawn follow-up list [--session <session_id>] [--all] [--json]\n       spawn follow-up cancel --id <id> [--json]";

/// `spawn follow-up <verb> ...`: schedule a one-shot reminder, list the
/// ledger, or cancel an open follow-up.
pub(crate) fn command(rest: &[String]) -> Result<i32, String> {
    let Some(verb) = rest.first() else {
        return Err(USAGE.to_string());
    };
    match verb.as_str() {
        "set" => set(&rest[1..]),
        "list" => list(&rest[1..]),
        "cancel" => cancel(&rest[1..]),
        other => Err(format!("unknown follow-up verb {other:?}\n{USAGE}")),
    }
}

/// Parse a millisecond flag as a whole `i64`; the ADT validation applies
/// the delay/lead bounds against the database clock. `unit` names the
/// flag's meaning in the parse error: `--in` is a delay in milliseconds,
/// while `--at` is an absolute epoch-millisecond instant (issue #440).
fn parse_ms(flag: &str, unit: &str, text: &str) -> Result<i64, String> {
    text.parse::<i64>()
        .map_err(|_| format!("{flag} must be a whole number of {unit}, not {text:?}"))
}

/// `spawn follow-up set`: validate and insert one follow-up.
fn set(arguments: &[String]) -> Result<i32, String> {
    let flags = Flags::parse_with_switches(arguments, &["json"])?;
    if let Some(other) = flags
        .names()
        .find(|flag| !["session", "key", "in", "at", "note"].contains(flag))
    {
        return Err(format!("unknown flag --{other}\n{USAGE}"));
    }
    let session_text = flags.required("session")?;
    let key = flags.required("key")?;
    let note = flags.required("note")?;
    let session = SessionId::new(session_text.as_str()).map_err(|error| error.to_string())?;
    let when = match (flags.get("in"), flags.get("at")) {
        (Some(delay), None) => When::In(parse_ms("--in", "delay milliseconds", &delay)?),
        (None, Some(at)) => When::At(Timestamp(parse_ms("--at", "epoch milliseconds", &at)?)),
        (Some(_), Some(_)) => {
            return Err(format!("--in and --at are mutually exclusive\n{USAGE}"));
        }
        (None, None) => {
            return Err(format!(
                "one of --in <delay-ms> or --at <epoch-ms> is required\n{USAGE}"
            ));
        }
    };
    let store = crate::open_store()?;
    let (db_now, open) = store.open_follow_ups().map_err(|error| error.to_string())?;
    let open_count = open
        .iter()
        .filter(|row| row.session_id() == &session)
        .count();
    // Exact verbatim replays of an accepted `--at` set are rescued past the
    // aged lead window and the 32-open cap so the SQL idempotency SELECT can
    // return the existing id; every non-matching request still fails closed
    // through the ordinary validator (issue #440).
    let validated = Request { when, note, key }
        .validate_with_open_replay(db_now, open_count, &session, &open)
        .map_err(|error| error.to_string())?;
    let id = store
        .follow_up_set(&session, &validated)
        .map_err(|error| error.to_string())?;
    if flags.switch("json") {
        let answer = json!({
            "id": id.as_i64(),
            "session_id": session.as_str(),
            "key": validated.key().as_str(),
            "due_ms": validated.due_at().0,
        });
        println!(
            "{}",
            serde_json::to_string_pretty(&answer).unwrap_or_else(|_| "{}".to_string())
        );
    } else {
        println!(
            "follow-up #{} set: session={} key={} due_ms={}",
            id.as_i64(),
            session.as_str(),
            validated.key().as_str(),
            validated.due_at().0
        );
    }
    Ok(0)
}

/// One list row as the CLI's stable JSON shape.
fn entry_json(row: &spawn_postgres::FollowUpRow, db_now: Timestamp) -> Result<Value, String> {
    let state = state(row.due_at, row.resolution, db_now);
    let resolution = serde_json::to_value(row.resolution)
        .map_err(|error| format!("follow-up #{} resolution: {error}", row.id.as_i64()))?;
    Ok(json!({
        "id": row.id.as_i64(),
        "session_id": row.session_id.as_str(),
        "key": row.key.as_str(),
        "due_ms": row.due_at.0,
        "state": state.as_str(),
        "note": row.note.as_str(),
        "set_by": row.set_by,
        "set_at_ms": row.set_at.0,
        "resolution": resolution,
    }))
}

/// `spawn follow-up list`: the ledger, open rows only unless `--all`.
fn list(arguments: &[String]) -> Result<i32, String> {
    let flags = Flags::parse_with_switches(arguments, &["json", "all"])?;
    if let Some(other) = flags.names().find(|flag| !["session"].contains(flag)) {
        return Err(format!("unknown flag --{other}\n{USAGE}"));
    }
    let session = match flags.get("session") {
        Some(text) => Some(SessionId::new(text.as_str()).map_err(|error| error.to_string())?),
        None => None,
    };
    let show_all = flags.switch("all");
    let store = crate::open_store()?;
    let (db_now, rows) = store
        .list_follow_ups(session.as_ref())
        .map_err(|error| error.to_string())?;
    let entries: Vec<Value> = rows
        .into_iter()
        .filter(|row| show_all || matches!(row.resolution, Resolution::Open {}))
        .map(|row| entry_json(&row, db_now))
        .collect::<Result<Vec<_>, String>>()?;
    if flags.switch("json") {
        println!(
            "{}",
            serde_json::to_string_pretty(&entries).map_err(|error| error.to_string())?
        );
    } else if entries.is_empty() {
        println!("no follow-ups");
    } else {
        for entry in &entries {
            println!(
                "#{:<5} {:<9} {} due_ms={} key={} note={}",
                entry["id"].as_i64().unwrap_or_default(),
                entry["state"].as_str().unwrap_or_default(),
                entry["session_id"].as_str().unwrap_or_default(),
                entry["due_ms"].as_i64().unwrap_or_default(),
                entry["key"].as_str().unwrap_or_default(),
                entry["note"].as_str().unwrap_or_default(),
            );
        }
    }
    Ok(0)
}

/// `spawn follow-up cancel`: close one open follow-up.
fn cancel(arguments: &[String]) -> Result<i32, String> {
    let flags = Flags::parse_with_switches(arguments, &["json"])?;
    if let Some(other) = flags.names().find(|flag| !["id"].contains(flag)) {
        return Err(format!("unknown flag --{other}\n{USAGE}"));
    }
    let raw = flags.required("id")?;
    let raw_id: i64 = raw
        .parse()
        .map_err(|_| format!("--id must be a positive integer, not {raw:?}\n{USAGE}"))?;
    let id = FollowUpId::new(raw_id).map_err(|error| error.to_string())?;
    let store = crate::open_store()?;
    store
        .follow_up_cancel(id)
        .map_err(|error| error.to_string())?;
    if flags.switch("json") {
        let answer = json!({"id": id.as_i64(), "cancelled": true});
        println!(
            "{}",
            serde_json::to_string_pretty(&answer).unwrap_or_else(|_| "{}".to_string())
        );
    } else {
        println!("follow-up #{} cancelled", id.as_i64());
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Build an owned argv vector from string literals.
    fn argv(words: &[&str]) -> Vec<String> {
        words.iter().map(|word| (*word).to_owned()).collect()
    }

    // ---- Pure flag/usage paths: every one returns before opening a store. ----

    #[test]
    fn qa438_no_verb_returns_the_usage() {
        assert_eq!(command(&[]).expect_err("a missing verb must fail"), USAGE);
    }

    #[test]
    fn qa438_unknown_verb_reports_it_with_usage() {
        let error = command(&argv(&["frobnicate"])).expect_err("an unknown verb fails");
        assert!(
            error.contains("unknown follow-up verb \"frobnicate\""),
            "{error}"
        );
        assert!(error.contains(USAGE), "{error}");
    }

    #[test]
    fn qa438_set_unknown_flag_is_rejected_with_usage() {
        let error = command(&argv(&[
            "set",
            "--session",
            "session_x",
            "--key",
            "k",
            "--note",
            "n",
            "--bogus",
            "value",
        ]))
        .expect_err("an unknown flag fails");
        assert!(error.contains("unknown flag --bogus"), "{error}");
        assert!(error.contains(USAGE), "{error}");
    }

    #[test]
    fn qa438_set_required_flags_are_named_in_order() {
        let missing_session =
            command(&argv(&["set", "--key", "k", "--note", "n"])).expect_err("session required");
        assert!(
            missing_session.contains("--session is required"),
            "{missing_session}"
        );

        let missing_key = command(&argv(&["set", "--session", "session_x", "--note", "n"]))
            .expect_err("key required");
        assert!(missing_key.contains("--key is required"), "{missing_key}");

        let missing_note = command(&argv(&["set", "--session", "session_x", "--key", "k"]))
            .expect_err("note required");
        assert!(
            missing_note.contains("--note is required"),
            "{missing_note}"
        );
    }

    #[test]
    fn qa438_set_bad_session_prefix_is_rejected() {
        let error = command(&argv(&[
            "set",
            "--session",
            "not-a-session",
            "--key",
            "k",
            "--note",
            "n",
            "--in",
            "120000",
        ]))
        .expect_err("a session without the session_ prefix fails");
        assert!(error.contains("identifier must be `session_`"), "{error}");
    }

    #[test]
    fn qa438_set_in_and_at_are_mutually_exclusive() {
        let error = command(&argv(&[
            "set",
            "--session",
            "session_x",
            "--key",
            "k",
            "--note",
            "n",
            "--in",
            "120000",
            "--at",
            "1700000000000",
        ]))
        .expect_err("--in and --at together fail");
        assert!(
            error.contains("--in and --at are mutually exclusive"),
            "{error}"
        );
        assert!(error.contains(USAGE), "{error}");
    }

    #[test]
    fn qa438_set_without_any_time_is_rejected() {
        let error = command(&argv(&[
            "set",
            "--session",
            "session_x",
            "--key",
            "k",
            "--note",
            "n",
        ]))
        .expect_err("a missing time fails");
        assert!(
            error.contains("one of --in <delay-ms> or --at <epoch-ms> is required"),
            "{error}"
        );
    }

    #[test]
    fn qa438_set_non_numeric_delay_is_a_parse_error() {
        let error = command(&argv(&[
            "set",
            "--session",
            "session_x",
            "--key",
            "k",
            "--note",
            "n",
            "--in",
            "not-a-number",
        ]))
        .expect_err("a non-numeric delay fails");
        assert!(
            error.contains("--in must be a whole number of delay milliseconds"),
            "{error}"
        );
    }

    #[test]
    fn qa438_list_rejects_unknown_flag_and_bad_session() {
        let unknown = command(&argv(&["list", "--all", "--bogus", "x"]))
            .expect_err("list unknown flag fails");
        assert!(unknown.contains("unknown flag --bogus"), "{unknown}");
        assert!(unknown.contains(USAGE), "{unknown}");

        let bad_session =
            command(&argv(&["list", "--session", "nope"])).expect_err("list bad session fails");
        assert!(
            bad_session.contains("identifier must be `session_`"),
            "{bad_session}"
        );
    }

    #[test]
    fn qa438_cancel_validates_id_before_opening_a_store() {
        let non_numeric =
            command(&argv(&["cancel", "--id", "abc"])).expect_err("non-numeric id fails");
        assert!(
            non_numeric.contains("--id must be a positive integer, not \"abc\""),
            "{non_numeric}"
        );
        assert!(non_numeric.contains(USAGE), "{non_numeric}");

        let zero = command(&argv(&["cancel", "--id", "0"])).expect_err("id zero fails");
        assert!(
            zero.contains("follow-up id must be positive, got 0"),
            "{zero}"
        );

        let missing = command(&argv(&["cancel"])).expect_err("missing id fails");
        assert!(missing.contains("--id is required"), "{missing}");
    }

    /// #461 snapshot of the QA438 live-matrix recipe: the PostgreSQL port is
    /// a shell variable (`${PORT}`), not a hard-coded placeholder, and the
    /// `spawn init-db` migration prerequisite is named. The human copy lives
    /// in the recipe comment above [`LiveLedger`]; this constant is the
    /// contract the gate pins.
    const QA438_LIVE_RECIPE: &str = "export SPAWN_DATABASE_URL=postgres://127.0.0.1:${PORT}/qa438cli\nspawn init-db\ncargo test -p spawn-cli --bin spawn qa438_live_cli -- --ignored --test-threads=1";

    #[test]
    fn qa438_recipe_uses_shell_port_variable_and_init_db() {
        assert!(
            !QA438_LIVE_RECIPE.contains("<port>"),
            "the recipe must not keep a literal port placeholder"
        );
        assert!(
            QA438_LIVE_RECIPE.contains("${PORT}"),
            "the recipe must parameterize the port with a shell variable"
        );
        assert!(
            QA438_LIVE_RECIPE.contains("spawn init-db"),
            "the recipe must mention the `spawn init-db` migration prerequisite"
        );
        assert!(QA438_LIVE_RECIPE.contains("qa438cli"));
    }

    // ---- Live PostgreSQL matrix against the migrated qa438cli install DB. ----
    //
    // These two tests are the independent QA438 acceptance matrix (commit
    // 1d27e79e, PR #438): they drive the real `spawn follow-up` CLI against a
    // *migrated* install database named by SPAWN_DATABASE_URL and are run
    // serially (`--test-threads=1`). They are therefore `#[ignore]`d from
    // the ordinary workspace gate that `rsi/scenarios/check-tests.sh` runs:
    // that scenario provides only SPAWN_TEST_DATABASE_URL (its fresh
    // `check_tests_*` database) and runs the whole workspace in parallel, so
    // the matrix cannot satisfy its provisioning contract there. Run the
    // matrix explicitly with a migrated database. Provision and migrate the
    // QA438 database first with `spawn init-db` (it reads the same
    // SPAWN_DATABASE_URL); PORT is a shell variable for the local/ephemeral
    // PostgreSQL port rather than a hard-coded placeholder:
    //
    //   export SPAWN_DATABASE_URL=postgres://127.0.0.1:${PORT}/qa438cli
    //   spawn init-db
    //   cargo test -p spawn-cli --bin spawn qa438_live_cli \
    //     -- --ignored --test-threads=1
    //
    // Each live test mints a unique session/key namespace from the nanosecond
    // clock, so repeated runs against the same database stay independent.

    /// A fresh unique ledger namespace plus an assertion store.
    struct LiveLedger {
        store: spawn_postgres::PostgresStore,
        session: String,
        session_id: SessionId,
        namespace: String,
    }

    impl LiveLedger {
        fn new(label: &str) -> Self {
            // The env is what `crate::open_store` reads; go through the
            // config boundary (the workspace bans bare `std::env::var`) so a
            // missing configuration fails with the QA438 contract.
            crate::config::env_value("SPAWN_DATABASE_URL")
                .expect("SPAWN_DATABASE_URL must point at the QA438 migrated install database");
            let store = crate::open_store().expect("open the QA438 CLI store");
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |elapsed| elapsed.as_nanos());
            let session = format!("session_qa438{label}_{nanos}");
            let session_id = SessionId::new(&session).expect("the unique session id is valid");
            Self {
                store,
                session,
                session_id,
                namespace: format!("qa438-{label}-{nanos}"),
            }
        }

        fn key(&self, suffix: &str) -> String {
            format!("{}-{suffix}", self.namespace)
        }

        fn rows(&self) -> Vec<spawn_postgres::FollowUpRow> {
            self.store
                .list_follow_ups(Some(&self.session_id))
                .expect("list the ledger session")
                .1
        }

        fn db_now(&self) -> Timestamp {
            self.store
                .list_follow_ups(Some(&self.session_id))
                .expect("read the database clock")
                .0
        }
    }

    #[test]
    #[ignore = "QA438 live-PG matrix: needs SPAWN_DATABASE_URL on a migrated qa438cli DB; run with --ignored --test-threads=1"]
    fn qa438_live_cli_set_json_shape_waiting_state_and_list() {
        let ledger = LiveLedger::new("a");
        let key = ledger.key("reminder");
        let note = "QA438 CLI marker ALPHA: rotate the backup key before noon";
        let at_ms = ledger.db_now().0 + 120_000;
        let at_text = at_ms.to_string();

        let rc = command(&argv(&[
            "set",
            "--session",
            ledger.session.as_str(),
            "--key",
            key.as_str(),
            "--at",
            at_text.as_str(),
            "--note",
            note,
            "--json",
        ]))
        .expect("JSON set returns Ok(0)");
        assert_eq!(rc, 0);

        let rows = ledger.rows();
        assert_eq!(rows.len(), 1, "exactly one row for the fresh session");
        let row = &rows[0];
        assert_eq!(row.key.as_str(), key);
        assert_eq!(row.note.as_str(), note);
        assert_eq!(row.set_by, "human", "the owner CLI writes set_by=human");
        assert_eq!(row.due_at.0, at_ms);
        assert!(matches!(row.resolution, Resolution::Open {}));

        let now = ledger.db_now();
        assert_eq!(
            state(row.due_at, row.resolution, now).as_str(),
            "waiting",
            "a row due 120 s out is waiting"
        );
        let json = entry_json(row, now).expect("the CLI JSON entry builds");
        assert_eq!(json["id"].as_i64(), Some(row.id.as_i64()));
        assert_eq!(json["session_id"].as_str(), Some(ledger.session.as_str()));
        assert_eq!(json["key"].as_str(), Some(key.as_str()));
        assert_eq!(json["due_ms"].as_i64(), Some(at_ms));
        assert_eq!(json["state"].as_str(), Some("waiting"));
        assert_eq!(json["note"].as_str(), Some(note));
        assert_eq!(json["set_by"].as_str(), Some("human"));
        assert_eq!(json["resolution"]["status"].as_str(), Some("open"));

        // Human-form `--in` set on a second key, then every list shape runs.
        let second_key = ledger.key("human");
        let human_rc = command(&argv(&[
            "set",
            "--session",
            ledger.session.as_str(),
            "--key",
            second_key.as_str(),
            "--in",
            "120000",
            "--note",
            "QA438 human-form marker BETA",
        ]))
        .expect("human-form --in set returns Ok(0)");
        assert_eq!(human_rc, 0);
        assert_eq!(ledger.rows().len(), 2);

        assert_eq!(
            command(&argv(&[
                "list",
                "--session",
                ledger.session.as_str(),
                "--json"
            ]))
            .expect("session JSON list"),
            0
        );
        assert_eq!(
            command(&argv(&["list", "--session", ledger.session.as_str()]))
                .expect("session human list"),
            0
        );
        assert_eq!(
            command(&argv(&["list", "--all", "--json"])).expect("global --all JSON list"),
            0
        );
        assert_eq!(command(&argv(&["list"])).expect("global human list"), 0);
    }

    #[test]
    #[ignore = "QA438 live-PG matrix: needs SPAWN_DATABASE_URL on a migrated qa438cli DB; run with --ignored --test-threads=1"]
    fn qa438_live_cli_idempotent_duplicate_conflict_short_lead_and_cancel() {
        let ledger = LiveLedger::new("b");
        let key = ledger.key("idem");
        let note = "QA438 idempotency marker";
        let at_ms = ledger.db_now().0 + 120_000;
        let at_text = at_ms.to_string();
        let set_once = || {
            argv(&[
                "set",
                "--session",
                ledger.session.as_str(),
                "--key",
                key.as_str(),
                "--at",
                at_text.as_str(),
                "--note",
                note,
                "--json",
            ])
        };

        assert_eq!(command(&set_once()).expect("first set"), 0);
        assert_eq!(
            command(&set_once()).expect("an identical repeat is idempotent"),
            0
        );
        let rows = ledger.rows();
        assert_eq!(
            rows.len(),
            1,
            "the identical (session,key,due,note) repeat returns the same id"
        );
        let first_id = rows[0].id;

        // Same key with a different due time is a 23505 field conflict.
        let conflict_text = (at_ms + 60_000).to_string();
        let conflict = command(&argv(&[
            "set",
            "--session",
            ledger.session.as_str(),
            "--key",
            key.as_str(),
            "--at",
            conflict_text.as_str(),
            "--note",
            note,
        ]))
        .expect_err("a different field set on the same key conflicts");
        assert!(conflict.contains("already exists"), "{conflict}");

        // The Rust contract rejects a 1000 ms lead with the 60000 ms message.
        let soon_key = ledger.key("soon");
        let soon = command(&argv(&[
            "set",
            "--session",
            ledger.session.as_str(),
            "--key",
            soon_key.as_str(),
            "--in",
            "1000",
            "--note",
            "too soon",
        ]))
        .expect_err("--in 1000 is below the 60 s minimum");
        assert!(soon.contains("at least 60000 ms"), "{soon}");
        assert_eq!(
            ledger.rows().len(),
            1,
            "the rejected short-lead set wrote nothing"
        );

        // Cancel the row twice: the first closes it, the repeat is a SQL no-op.
        let id_text = first_id.as_i64().to_string();
        assert_eq!(
            command(&argv(&["cancel", "--id", id_text.as_str(), "--json"])).expect("cancel JSON"),
            0
        );
        assert_eq!(
            command(&argv(&["cancel", "--id", id_text.as_str()]))
                .expect("a repeated cancel is idempotent"),
            0
        );

        let after = ledger.rows();
        assert_eq!(after.len(), 1);
        assert!(
            matches!(after[0].resolution, Resolution::Cancelled { .. }),
            "the row is cancelled: {:?}",
            after[0].resolution
        );
        assert_eq!(
            state(after[0].due_at, after[0].resolution, ledger.db_now()).as_str(),
            "cancelled"
        );
        let (_, open_rows) = ledger.store.open_follow_ups().expect("open scan");
        assert!(
            open_rows
                .iter()
                .all(|row| row.session_id() != &ledger.session_id),
            "the cancelled session has no open rows"
        );

        // Cancelling an id that does not exist surfaces the SQL P0002 message.
        let missing =
            command(&argv(&["cancel", "--id", "999999999"])).expect_err("missing id fails");
        assert!(missing.contains("does not exist"), "{missing}");
    }
}

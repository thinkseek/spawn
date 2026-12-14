//! `spawn follow-up set|list|cancel` — owner CLI for the wake-on-record follow-up ledger.

use serde_json::{Value, json};
use spawn_core::follow_up::{FollowUpId, Request, Resolution, When, state};
use spawn_core::id::SessionId;
use spawn_core::time::Timestamp;

use crate::Flags;

pub(crate) const USAGE: &str = "usage: spawn follow-up set --session <session_id> --key <key> (--in <ms> | --at <epoch_ms>) --note <note> [--json]\n       spawn follow-up list [--session <session_id>] [--all] [--json]\n       spawn follow-up cancel --id <id> [--json]";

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

fn check_allowed(flags: &Flags, allowed: &[&str]) -> Result<(), String> {
    if let Some(other) = flags.names().find(|f| !allowed.contains(f)) {
        return Err(format!("unknown flag --{other}\n{USAGE}"));
    }
    Ok(())
}

fn parse_ms(flag: &str, unit: &str, text: &str) -> Result<i64, String> {
    text.parse::<i64>()
        .map_err(|_| format!("{flag} must be a whole number of {unit}, not {text:?}"))
}

fn print_json(value: &Value) {
    println!(
        "{}",
        serde_json::to_string_pretty(value).unwrap_or_else(|_| "{}".to_string())
    );
}

fn set(arguments: &[String]) -> Result<i32, String> {
    let flags = Flags::parse_with_switches(arguments, &["json"])?;
    check_allowed(&flags, &["session", "key", "in", "at", "note"])?;
    let session = SessionId::new(flags.required("session")?.as_str()).map_err(|e| e.to_string())?;
    let key = flags.required("key")?;
    let note = flags.required("note")?;
    let when = match (flags.get("in"), flags.get("at")) {
        (Some(delay), None) => When::In(parse_ms("--in", "delay milliseconds", &delay)?),
        (None, Some(at)) => When::At(Timestamp(parse_ms("--at", "epoch milliseconds", &at)?)),
        (Some(_), Some(_)) => return Err(format!("--in and --at are mutually exclusive\n{USAGE}")),
        (None, None) => {
            return Err(format!(
                "one of --in <delay-ms> or --at <epoch-ms> is required\n{USAGE}"
            ));
        }
    };
    let store = crate::open_store()?;
    let (db_now, open) = store.open_follow_ups().map_err(|e| e.to_string())?;
    let open_count = open.iter().filter(|r| r.session_id() == &session).count();
    let validated = Request { when, note, key }
        .validate_with_open_replay(db_now, open_count, &session, &open)
        .map_err(|e| e.to_string())?;
    let id = store
        .follow_up_set(&session, &validated)
        .map_err(|e| e.to_string())?;
    if flags.switch("json") {
        print_json(&json!({
            "id": id.as_i64(),
            "session_id": session.as_str(),
            "key": validated.key().as_str(),
            "due_ms": validated.due_at().0,
        }));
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

fn entry_json(row: &spawn_postgres::FollowUpRow, db_now: Timestamp) -> Result<Value, String> {
    let resolution = serde_json::to_value(row.resolution)
        .map_err(|e| format!("follow-up #{} resolution: {e}", row.id.as_i64()))?;
    Ok(json!({
        "id": row.id.as_i64(),
        "session_id": row.session_id.as_str(),
        "key": row.key.as_str(),
        "due_ms": row.due_at.0,
        "state": state(row.due_at, row.resolution, db_now).as_str(),
        "note": row.note.as_str(),
        "set_by": row.set_by,
        "set_at_ms": row.set_at.0,
        "resolution": resolution,
    }))
}

fn list(arguments: &[String]) -> Result<i32, String> {
    let flags = Flags::parse_with_switches(arguments, &["json", "all"])?;
    check_allowed(&flags, &["session"])?;
    let session = flags
        .get("session")
        .map(|s| SessionId::new(s.as_str()).map_err(|e| e.to_string()))
        .transpose()?;
    let show_all = flags.switch("all");
    let store = crate::open_store()?;
    let (db_now, rows) = store
        .list_follow_ups(session.as_ref())
        .map_err(|e| e.to_string())?;
    let entries: Vec<Value> = rows
        .into_iter()
        .filter(|r| show_all || matches!(r.resolution, Resolution::Open {}))
        .map(|r| entry_json(&r, db_now))
        .collect::<Result<Vec<_>, String>>()?;
    if flags.switch("json") {
        println!(
            "{}",
            serde_json::to_string_pretty(&entries).map_err(|e| e.to_string())?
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

fn cancel(arguments: &[String]) -> Result<i32, String> {
    let flags = Flags::parse_with_switches(arguments, &["json"])?;
    check_allowed(&flags, &["id"])?;
    let raw = flags.required("id")?;
    let raw_id: i64 = raw
        .parse()
        .map_err(|_| format!("--id must be a positive integer, not {raw:?}\n{USAGE}"))?;
    let id = FollowUpId::new(raw_id).map_err(|e| e.to_string())?;
    crate::open_store()?
        .follow_up_cancel(id)
        .map_err(|e| e.to_string())?;
    if flags.switch("json") {
        print_json(&json!({"id": id.as_i64(), "cancelled": true}));
    } else {
        println!("follow-up #{} cancelled", id.as_i64());
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    const QA438_LIVE_RECIPE: &str = "export SPAWN_DATABASE_URL=postgres://127.0.0.1:${PORT}/qa438cli\nspawn init-db\ncargo test -p spawn-cli --bin spawn qa438_live_cli -- --ignored --test-threads=1";

    fn argv(words: &[&str]) -> Vec<String> {
        words.iter().map(|w| (*w).to_owned()).collect()
    }

    #[test]
    fn qa438_cli_flag_usage_validation_and_recipe_contract() {
        assert_eq!(command(&[]).unwrap_err(), USAGE);
        let cases: &[(&str, &str, bool)] = &[
            ("frobnicate", "unknown follow-up verb \"frobnicate\"", true),
            (
                "set --session session_x --key k --note n --bogus v",
                "unknown flag --bogus",
                true,
            ),
            ("set --key k --note n", "--session is required", false),
            (
                "set --session session_x --note n",
                "--key is required",
                false,
            ),
            (
                "set --session session_x --key k",
                "--note is required",
                false,
            ),
            (
                "set --session not-a-session --key k --note n --in 120000",
                "identifier must be `session_`",
                false,
            ),
            (
                "set --session session_x --key k --note n --in 120000 --at 1700000000000",
                "--in and --at are mutually exclusive",
                true,
            ),
            (
                "set --session session_x --key k --note n",
                "one of --in <delay-ms> or --at <epoch-ms> is required",
                false,
            ),
            (
                "set --session session_x --key k --note n --in not-a-number",
                "--in must be a whole number of delay milliseconds",
                false,
            ),
            ("list --all --bogus x", "unknown flag --bogus", true),
            (
                "list --session nope",
                "identifier must be `session_`",
                false,
            ),
            (
                "cancel --id abc",
                "--id must be a positive integer, not \"abc\"",
                true,
            ),
            (
                "cancel --id 0",
                "follow-up id must be positive, got 0",
                false,
            ),
            ("cancel", "--id is required", false),
        ];
        for (line, needle, has_usage) in cases {
            let words: Vec<&str> = line.split_whitespace().collect();
            let err = command(&argv(&words)).expect_err(line);
            assert!(err.contains(needle), "{line}: {err}");
            if *has_usage {
                assert!(err.contains(USAGE), "{line}: {err}");
            }
        }
        assert!(
            !QA438_LIVE_RECIPE.contains("<port>")
                && QA438_LIVE_RECIPE.contains("${PORT}")
                && QA438_LIVE_RECIPE.contains("spawn init-db")
                && QA438_LIVE_RECIPE.contains("qa438cli")
        );
    }

    struct LiveLedger {
        store: spawn_postgres::PostgresStore,
        session: String,
        session_id: SessionId,
        namespace: String,
    }

    impl LiveLedger {
        fn new(label: &str) -> Self {
            crate::config::env_value("SPAWN_DATABASE_URL")
                .expect("SPAWN_DATABASE_URL must point at the QA438 migrated install database");
            let store = crate::open_store().expect("open the QA438 CLI store");
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos());
            let session = format!("session_qa438{label}_{nanos}");
            let session_id = SessionId::new(&session).unwrap();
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
                .unwrap()
                .1
        }

        fn db_now(&self) -> Timestamp {
            self.store
                .list_follow_ups(Some(&self.session_id))
                .unwrap()
                .0
        }
    }

    #[test]
    #[ignore = "QA438 live-PG matrix: needs SPAWN_DATABASE_URL on a migrated qa438cli DB; run with --ignored --test-threads=1"]
    fn qa438_live_cli_set_json_shape_waiting_state_and_list() {
        let ledger = LiveLedger::new("a");
        let (key, note) = (
            ledger.key("reminder"),
            "QA438 CLI marker ALPHA: rotate the backup key before noon",
        );
        let at_ms = ledger.db_now().0 + 120_000;
        let at_text = at_ms.to_string();
        assert_eq!(
            command(&argv(&[
                "set",
                "--session",
                &ledger.session,
                "--key",
                &key,
                "--at",
                &at_text,
                "--note",
                note,
                "--json"
            ]))
            .unwrap(),
            0
        );
        let rows = ledger.rows();
        assert_eq!(rows.len(), 1);
        let row = &rows[0];
        assert_eq!(
            (
                row.key.as_str(),
                row.note.as_str(),
                row.set_by.as_str(),
                row.due_at.0
            ),
            (key.as_str(), note, "human", at_ms)
        );
        assert!(matches!(row.resolution, Resolution::Open {}));
        let now = ledger.db_now();
        assert_eq!(state(row.due_at, row.resolution, now).as_str(), "waiting");
        let json = entry_json(row, now).unwrap();
        assert_eq!(
            (
                &json["id"],
                &json["session_id"],
                &json["key"],
                &json["due_ms"],
                &json["state"],
                &json["note"],
                &json["set_by"],
                &json["resolution"]["status"]
            ),
            (
                &json!(row.id.as_i64()),
                &json!(ledger.session),
                &json!(key),
                &json!(at_ms),
                &json!("waiting"),
                &json!(note),
                &json!("human"),
                &json!("open")
            )
        );
        let k2 = ledger.key("human");
        assert_eq!(
            command(&argv(&[
                "set",
                "--session",
                &ledger.session,
                "--key",
                &k2,
                "--in",
                "120000",
                "--note",
                "QA438 human-form marker BETA"
            ]))
            .unwrap(),
            0
        );
        assert_eq!(ledger.rows().len(), 2);
        for args in [
            &["list", "--session", ledger.session.as_str(), "--json"][..],
            &["list", "--session", ledger.session.as_str()][..],
            &["list", "--all", "--json"][..],
            &["list"][..],
        ] {
            assert_eq!(command(&argv(args)).unwrap(), 0);
        }
    }

    #[test]
    #[ignore = "QA438 live-PG matrix: needs SPAWN_DATABASE_URL on a migrated qa438cli DB; run with --ignored --test-threads=1"]
    fn qa438_live_cli_idempotent_duplicate_conflict_short_lead_and_cancel() {
        let ledger = LiveLedger::new("b");
        let (key, note) = (ledger.key("idem"), "QA438 idempotency marker");
        let at_ms = ledger.db_now().0 + 120_000;
        let at_text = at_ms.to_string();
        let set_once = argv(&[
            "set",
            "--session",
            &ledger.session,
            "--key",
            &key,
            "--at",
            &at_text,
            "--note",
            note,
            "--json",
        ]);
        assert_eq!(
            (command(&set_once).unwrap(), command(&set_once).unwrap()),
            (0, 0)
        );
        let rows = ledger.rows();
        assert_eq!(rows.len(), 1);
        let id_text = rows[0].id.as_i64().to_string();

        let conflict_text = (at_ms + 60_000).to_string();
        assert!(
            command(&argv(&[
                "set",
                "--session",
                &ledger.session,
                "--key",
                &key,
                "--at",
                &conflict_text,
                "--note",
                note
            ]))
            .unwrap_err()
            .contains("already exists")
        );
        let soon_key = ledger.key("soon");
        assert!(
            command(&argv(&[
                "set",
                "--session",
                &ledger.session,
                "--key",
                &soon_key,
                "--in",
                "1000",
                "--note",
                "too soon"
            ]))
            .unwrap_err()
            .contains("at least 60000 ms")
        );
        assert_eq!(ledger.rows().len(), 1);

        assert_eq!(
            command(&argv(&["cancel", "--id", &id_text, "--json"])).unwrap(),
            0
        );
        assert_eq!(command(&argv(&["cancel", "--id", &id_text])).unwrap(), 0);
        let after = ledger.rows();
        assert!(after.len() == 1 && matches!(after[0].resolution, Resolution::Cancelled { .. }));
        assert_eq!(
            state(after[0].due_at, after[0].resolution, ledger.db_now()).as_str(),
            "cancelled"
        );
        assert!(
            ledger
                .store
                .open_follow_ups()
                .unwrap()
                .1
                .iter()
                .all(|r| r.session_id() != &ledger.session_id)
        );
        assert!(
            command(&argv(&["cancel", "--id", "999999999"]))
                .unwrap_err()
                .contains("does not exist")
        );
    }
}

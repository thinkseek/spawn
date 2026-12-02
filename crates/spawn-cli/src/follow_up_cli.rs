//! `spawn follow-up set|list|cancel` — the owner CLI for the wake-on-record
//! follow-up ledger (issue #418, epic #426).
//!
//! The ledger's validation, closed status ADT and clock classification live
//! in [`spawn_core::follow_up`]; this module only parses flags, opens the
//! owner store and prints the canonical shapes. `set` builds a
//! [`spawn_core::follow_up::Request`] and validates it through
//! [`spawn_core::follow_up::Request::validate`] against the database clock
//! and the session's current open count, so the CLI enforces the same key,
//! note, time and 32-open cap bounds as the SQL definer function. `list`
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
/// the delay/lead bounds against the database clock.
fn parse_ms(flag: &str, text: &str) -> Result<i64, String> {
    text.parse::<i64>()
        .map_err(|_| format!("{flag} must be a whole number of epoch milliseconds, not {text:?}"))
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
        (Some(delay), None) => When::In(parse_ms("--in", &delay)?),
        (None, Some(at)) => When::At(Timestamp(parse_ms("--at", &at)?)),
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
    let validated = Request { when, note, key }
        .validate(db_now, open_count)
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

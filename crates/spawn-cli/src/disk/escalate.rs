//! The supervisor's digest items for the disk: each path's latest
//! `host.disk` record ([`escalations`]) and the integrator's gates that had
//! no room to judge for hours ([`gate_room_escalations`]).

use serde_json::Value;

use super::gib;
use crate::dispatch::{Escalation, Why};

/// How long a `recovered` record is news for the supervisor's digest: one
/// nobody was told of within a day is stale. A `low` record has no window:
/// it holds until its path recovers.
pub(super) const RECOVERY_NEWS_MS: i64 = 86_400_000;

/// The `reason` of a `recovered` record that closes the `low` record of a
/// path the loop no longer watches ([`Monitor::unwatched`]): nothing was
/// read there, so it is not news of room ([`escalations`]).
///
/// [`Monitor::unwatched`]: super::Monitor::unwatched
pub(super) const UNWATCHED: &str = "unwatched";

/// The digest items for `records`, the latest per path (as
/// `PostgresStore::host_disk` returns them): a `low` record, whatever its
/// age, since its path has not recovered ([`Why::Disk`], a condition); a
/// `recovered` one of the last [`RECOVERY_NEWS_MS`] ([`Why::DiskRecovered`],
/// news: once told, [`crate::dispatch::decide_with`] drops it). A `low`
/// record whose path the loop stopped watching is closed by the loop
/// ([`Monitor::unwatched`]), and that closing record is no item.
///
/// [`Monitor::unwatched`]: super::Monitor::unwatched
pub(crate) fn escalations(records: &[Value], now_ms: i64) -> Vec<Escalation> {
    records
        .iter()
        .filter_map(|record| {
            let id = record["event_id"].as_i64()?;
            let at_ms = record["at_ms"].as_i64()?;
            let free = gib(record["free_bytes"].as_u64()?);
            let path = record["path"].as_str()?;
            let label = record["label"].as_str().unwrap_or("disk");
            let (why, line) = match record["state"].as_str()? {
                "low" => (
                    Why::Disk,
                    format!(
                        "{label} {path} has {free} free, under {} (`SPAWN_DISK_WARN_GB`). Under {} \
no new executions start; free space (old workspaces, build output) or tell the owner.",
                        gib(record["warn_bytes"].as_u64().unwrap_or_default()),
                        gib(record["floor_bytes"].as_u64().unwrap_or_default()),
                    ),
                ),
                // Closed because its path is no longer watched: no room
                // was read there, so there is nothing to tell.
                "recovered" if record["reason"] == UNWATCHED => return None,
                "recovered" if now_ms - at_ms < RECOVERY_NEWS_MS => (
                    Why::DiskRecovered,
                    format!("{label} {path} has {free} free again"),
                ),
                _ => return None,
            };
            Some(Escalation {
                session_id: "host".to_string(),
                id: format!("disk-{id}"),
                why,
                line,
                since_ms: Some(at_ms),
            })
        })
        .collect()
}

/// The digest items for `records`, the integrator's `no_room` gate records
/// that carry `escalate` (`PostgresStore::gate_room_escalations`): a
/// mission's gate has had no room to judge for more than two hours. Each
/// names the check that fell short (`disk`, `memory` or `database`; a record
/// that names none is the gate's own disk floor), its measure and its
/// threshold. No time window: a record stays an item until a digest carrying
/// its tag reaches the supervisor, and after that while the run of `no_room`
/// it escalated goes on (the mission's `gate_room_*`), so the plan holds it
/// as told and unresolved until the gate gets room or the task leaves the
/// gate. The integrator writes one per run, so the supervisor is told once.
pub(crate) fn gate_room_escalations(records: &[Value]) -> Vec<Escalation> {
    records
        .iter()
        .filter_map(|record| {
            let id = record["event_id"].as_i64()?;
            let mission = record["mission"]
                .as_i64()
                .map_or_else(|| "a mission".to_string(), |id| format!("mission {id}"));
            let check = record["check"].as_str().unwrap_or("disk");
            let text = |name: &str| match &record[name] {
                Value::String(text) => text.clone(),
                Value::Null => String::new(),
                other => other.to_string(),
            };
            let (what, advice) = match check {
                "memory" => (
                    format!(
                        "{} MiB of memory available, under SPAWN_GATE_MIN_FREE_MEMORY_MB={}",
                        text("measured"),
                        text("threshold")
                    ),
                    "free memory on this host",
                ),
                "database" => (
                    format!(
                        "the test database{} failed the probe \"{}\": {}",
                        record["server"]
                            .as_str()
                            .map_or_else(String::new, |server| format!(" ({server})")),
                        text("threshold"),
                        text("measured")
                    ),
                    "repair the test database server (its /dev/shm, its connections)",
                ),
                // A scenario run that waited past its bound for one of the
                // host's slots: the same room statement, about the fifth
                // resource — and the advice has to name what the owner can
                // act on, or the escalation only repeats the symptom.
                "host scenario slot" => (
                    format!(
                        "a scenario run waited {} for one of SPAWN_GATE_HOST_JOBS={} scenario \
                         slots (other gates on this host were running, or a hand-run gate was \
                         left waiting)",
                        crate::gate::spoken_ms(record["measured"].as_u64().unwrap_or_default()),
                        text("threshold")
                    ),
                    "find what holds the slots (another mission's gate, an owner gate left \
                     waiting in its log) and finish or stop it, or raise SPAWN_GATE_HOST_JOBS if \
                     this host can serve more scenarios",
                ),
                _ => (
                    format!(
                        "{} free in TMPDIR {}, under SPAWN_GATE_MIN_FREE_GB={}",
                        gib(record["free_kb"].as_u64()?.saturating_mul(1024)),
                        record["tmpdir"].as_str()?,
                        record["min_gb"].as_u64().unwrap_or_default()
                    ),
                    "free space there (old gate scratch, build output)",
                ),
            };
            Some(Escalation {
                session_id: "host".to_string(),
                id: format!("gate-room-{id}"),
                why: Why::GateRoom,
                line: format!(
                    "{check} check: the gate of {mission} has had no room to judge for over two \
hours: {what}. Its work waits (no halt counts); {advice} or tell the owner."
                ),
                since_ms: record["at_ms"].as_i64(),
            })
        })
        .collect()
}

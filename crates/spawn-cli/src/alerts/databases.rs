//! `database_size` alerts comparing live and test database sizes against the event log.

use serde_json::{Value, json};
use spawn_postgres::PostgresStore;

use super::scrub::scrub;
use super::state::{Event, Monitor};

#[derive(Debug, Clone, PartialEq, Eq)]
struct DatabaseSize {
    role: &'static str,
    name: String,
    bytes: u64,
    schemas: u64,
}

impl DatabaseSize {
    fn from_value(role: &'static str, value: &Value) -> Option<Self> {
        Some(Self {
            role,
            name: value["name"].as_str()?.to_string(),
            bytes: value["bytes"].as_u64()?,
            schemas: value["schemas"].as_u64()?,
        })
    }
}

pub(super) fn ratio_of(bytes: u64, log_bytes: u64) -> Option<f64> {
    if log_bytes == 0 {
        return None;
    }
    let (bytes, log) = (u128::from(bytes), u128::from(log_bytes));
    let tenths = (bytes * 20 + log) / (2 * log);
    format!("{}.{}", tenths / 10, tenths % 10).parse().ok()
}

pub(super) fn size_text(bytes: u64) -> String {
    const MIB: u128 = 1024 * 1024;
    let bytes = u128::from(bytes);
    let (unit, scale) = if bytes < 1024 * MIB {
        ("MB", MIB)
    } else {
        ("GB", 1024 * MIB)
    };
    let tenths = (bytes * 20 + scale) / (2 * scale);
    format!("{}.{} {unit}", tenths / 10, tenths % 10)
}

impl Monitor {
    pub(super) fn read_databases(
        &mut self,
        store: &PostgresStore,
        now: i64,
        out: &mut Vec<Event>,
        lines: &mut Vec<String>,
    ) {
        let live = store.database_size().map_err(|e| e.to_string());
        let passfile = crate::config::pg_passfile();
        let tests: Vec<(&'static str, Result<Value, String>)> = self
            .settings
            .test_databases
            .iter()
            .map(|(role, url)| {
                (
                    *role,
                    spawn_postgres::test_database_size_with_passfile(&url.0, passfile.as_deref())
                        .map_err(|e| e.to_string()),
                )
            })
            .collect();
        self.database_events(now, live, &tests, out, lines);
    }

    pub(super) fn database_events(
        &self,
        now: i64,
        live: Result<Value, String>,
        tests: &[(&'static str, Result<Value, String>)],
        out: &mut Vec<Event>,
        lines: &mut Vec<String>,
    ) {
        let live = match live {
            Ok(live) => live,
            Err(error) => {
                lines.push(format!(
                    "alerts: the live database's size: {}",
                    scrub(&error)
                ));
                return;
            }
        };
        let Some(log_bytes) = live["log_bytes"].as_u64() else {
            lines.push("alerts: the live database's size: no event log bytes".to_string());
            return;
        };
        let mut readings: Vec<DatabaseSize> = Vec::new();
        let mut read = |role: &'static str, value: &Value, lines: &mut Vec<String>| {
            match DatabaseSize::from_value(role, value) {
                Some(r) if readings.iter().all(|seen| seen.name != r.name) => readings.push(r),
                Some(_) => {}
                None => lines.push(format!("alerts: the {role} database's size: unreadable")),
            }
        };
        read("live", &live, lines);
        for (role, reading) in tests {
            match reading {
                Ok(v) => read(role, v, lines),
                Err(error) => lines.push(format!(
                    "alerts: the {role} database's size: {}",
                    scrub(error)
                )),
            }
        }
        let floor = u128::from(self.settings.database_floor_mb) * 1024 * 1024;
        let ratio = u128::from(self.settings.database_ratio);
        for r in readings {
            let subject = format!("database {}", r.name);
            let bytes = u128::from(r.bytes);
            let evidence = json!({
                "database": r.name, "role": r.role, "bytes": r.bytes, "log_bytes": log_bytes,
                "ratio": ratio_of(r.bytes, log_bytes), "schemas": r.schemas,
                "floor_mb": self.settings.database_floor_mb,
                "max_ratio": self.settings.database_ratio, "reading_ms": now,
            });
            let open = self.open_keys("database_size", &subject);
            if bytes >= floor && bytes > ratio * u128::from(log_bytes) {
                if open.is_empty() {
                    let against = ratio_of(r.bytes, log_bytes).map_or_else(
                        || "and the live event log is empty".to_string(),
                        |ratio| {
                            format!(
                                "{ratio} times its live event log of {}",
                                size_text(log_bytes)
                            )
                        },
                    );
                    out.push(Event::fire(
                        format!("database_size:{}:{now}", r.name),
                        "database_size",
                        subject,
                        evidence,
                        format!(
                            "database {} ({}) holds {}, {against}: {} schemas",
                            r.name,
                            r.role,
                            size_text(r.bytes),
                            r.schemas
                        ),
                    ));
                }
            } else {
                Self::clear_keys(open, &evidence, out);
            }
        }
    }
}

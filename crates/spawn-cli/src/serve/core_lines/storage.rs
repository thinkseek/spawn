//! The storage line.

use std::collections::BTreeSet;

use serde_json::{Map, Value, json};

use super::{Figure, Line};

const HOUR_MS: i64 = 3_600_000;
const REBUILDABLE: [&str; 3] = ["scratch", "build_cache", "test_databases"];

pub(super) fn storage_line(storage: &Value) -> Line {
    let database = &storage["database"];
    let ratio = match (database["bytes"].as_f64(), database["log_bytes"].as_f64()) {
        (Some(bytes), Some(log)) if log > 0.0 => json!(bytes / log),
        _ => Value::Null,
    };
    let largest = |field: &str| {
        storage["test_databases"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|reading| reading[field].as_u64())
            .max()
            .map_or(Value::Null, |most| json!(most))
    };
    Line {
        name: "storage",
        north_star: Figure {
            measuring_since_ms: storage["days_left_measuring_since_ms"].clone(),
            ..Figure::new(
                "storage.days_left",
                "Days until the disk is full",
                "days",
                storage["days_left"].clone(),
            )
        },
        guardrails: vec![
            Figure::new(
                "storage.free_bytes",
                "Free disk",
                "bytes",
                storage["free_bytes"].clone(),
            ),
            Figure::new(
                "storage.archive_growth",
                "Transcript archive growth",
                "bytes_per_day",
                storage["growth_bytes_per_day"].clone(),
            ),
            Figure::new(
                "storage.database_ratio",
                "Database against its log",
                "ratio",
                ratio,
            ),
            Figure::new(
                "storage.test_database_bytes",
                "Largest test database",
                "bytes",
                largest("bytes"),
            ),
            Figure::new(
                "storage.test_database_schemas",
                "Most test schemas",
                "count",
                largest("schemas"),
            ),
            Figure::new(
                "storage.unowned_scratch_bytes",
                "Scratch nobody owns",
                "bytes",
                storage["unowned_scratch_bytes"].clone(),
            ),
            Figure::new(
                "storage.leaked_test_schemas",
                "Leaked test schemas",
                "count",
                storage["leaked_test_schemas"].clone(),
            ),
            Figure {
                basis: storage["disk_fall_basis"].as_str().map(str::to_string),
                ..Figure::new(
                    "storage.disk_fall",
                    "Free disk lost a day",
                    "bytes_per_day",
                    storage["disk_fall_bytes_per_day"].clone(),
                )
            },
            Figure {
                store: storage["grew_most"]["store"].as_str().map(str::to_string),
                ..Figure::new(
                    "storage.grew_most",
                    "Store that grew most",
                    "bytes_per_day",
                    storage["grew_most"]["bytes_per_day"].clone(),
                )
            },
            bytes_per_landing(&storage["readings"]),
            rebuildable_bytes(&storage["readings"]),
            landed_scratch(storage),
        ],
    }
}

fn landed_scratch(storage: &Value) -> Figure {
    let landed = &storage["landed_scratch"];
    Figure {
        note: landed["note"].as_str().map(str::to_string),
        by_owner: landed.get("by_owner").filter(|r| r.is_array()).cloned(),
        ..Figure::new(
            "storage.landed_scratch_bytes",
            "Scratch of landed objectives",
            "bytes",
            landed["bytes"].clone(),
        )
    }
}

fn not_measured(
    key: &'static str,
    name: &'static str,
    as_of_ms: Option<i64>,
    note: String,
) -> Figure {
    Figure {
        as_of_ms,
        note: Some(note),
        ..Figure::not_measured_yet(key, name, "bytes")
    }
}

fn bytes_of(sources: &Value, name: &str) -> Option<i64> {
    sources[name]["bytes"].as_i64()
}

pub(super) fn bytes_per_landing(readings: &Value) -> Figure {
    const KEY: &str = "storage.bytes_per_landing";
    const NAME: &str = "Bytes a landing leaves behind";
    let newest = &readings["newest"];
    let Some(newest_at) = newest["at_ms"].as_i64() else {
        return not_measured(
            KEY,
            NAME,
            None,
            "not measured yet: no storage reading yet".to_string(),
        );
    };
    let older = &readings["older"];
    let Some(older_at) = older["at_ms"].as_i64() else {
        return not_measured(
            KEY,
            NAME,
            Some(newest_at),
            "not measured yet: the figure needs two storage readings a day apart".to_string(),
        );
    };
    let names: BTreeSet<&String> = [&newest["sources"], &older["sources"]]
        .into_iter()
        .filter_map(Value::as_object)
        .flat_map(Map::keys)
        .collect();
    let mut gains = Map::new();
    let mut one_only: Vec<&str> = Vec::new();
    let mut total: i64 = 0;
    for name in names {
        match (
            bytes_of(&newest["sources"], name),
            bytes_of(&older["sources"], name),
        ) {
            (Some(now), Some(then)) => {
                let gain = now.saturating_sub(then);
                total = total.saturating_add(gain);
                gains.insert(name.clone(), json!(gain));
            }
            _ => one_only.push(name),
        }
    }
    let hours = newest_at.saturating_sub(older_at) / HOUR_MS;
    let landings = readings["landings"].as_i64().unwrap_or(0);
    let left_out = if one_only.is_empty() {
        String::new()
    } else {
        format!("; not measured in both readings: {}", one_only.join(", "))
    };
    if gains.is_empty() {
        return not_measured(
            KEY,
            NAME,
            Some(newest_at),
            format!("not measured: no source is measured in both readings{left_out}"),
        );
    }
    let by_source = Some(Value::Object(gains));
    if landings <= 0 {
        return Figure {
            by_source,
            ..not_measured(
                KEY,
                NAME,
                Some(newest_at),
                format!(
                    "not measured: no landing in the {hours} h between the two readings{left_out}"
                ),
            )
        };
    }
    Figure {
        as_of_ms: Some(newest_at),
        by_source,
        note: Some(format!(
            "{landings} landing(s) in the {hours} h between the two readings (the integrator's \
             and the owner's, on every mission and source){left_out}"
        )),
        ..Figure::new(KEY, NAME, "bytes", json!(total / landings))
    }
}

pub(super) fn rebuildable_bytes(readings: &Value) -> Figure {
    const KEY: &str = "storage.rebuildable_bytes";
    const NAME: &str = "Rebuildable bytes";
    let newest = &readings["newest"];
    let Some(newest_at) = newest["at_ms"].as_i64() else {
        return not_measured(
            KEY,
            NAME,
            None,
            "not measured yet: no storage reading yet".to_string(),
        );
    };
    let sources = &newest["sources"];
    let mut by_source = Map::new();
    let mut whys: Vec<String> = Vec::new();
    let mut total: i64 = 0;
    for name in REBUILDABLE {
        match bytes_of(sources, name) {
            Some(bytes) => {
                total = total.saturating_add(bytes);
                by_source.insert(name.to_string(), json!(bytes));
            }
            None => whys.push(format!(
                "{name}: {}",
                sources[name]["not_measured"]
                    .as_str()
                    .unwrap_or("not in the reading")
            )),
        }
    }
    if !whys.is_empty() {
        return not_measured(
            KEY,
            NAME,
            Some(newest_at),
            format!("not measured: {}", whys.join("; ")),
        );
    }
    Figure {
        as_of_ms: Some(newest_at),
        by_source: Some(Value::Object(by_source)),
        ..Figure::new(KEY, NAME, "bytes", json!(total))
    }
}

#[cfg(test)]
mod tests {
    use super::super::{Observed, lines};
    use serde_json::{Value, json};

    #[test]
    fn storage_core_line_surfaces_days_left_and_guardrails() {
        let storage = json!({
            "days_left": 1234, "free_bytes": 104, "growth_bytes_per_day": 1_048_576,
            "database": {"bytes": 300, "log_bytes": 100},
            "test_databases": [{"role": "test", "bytes": 7, "schemas": 3}],
            "unowned_scratch_bytes": 401_000, "leaked_test_schemas": 4,
            "disk_fall_bytes_per_day": 2_000_000, "disk_fall_basis": "day"
        });
        let all = lines(
            &storage,
            &Value::Null,
            &Observed::default(),
            Value::Null,
            vec![],
        );
        let sl = all.iter().find(|l| l.name == "storage").unwrap();
        assert_eq!(sl.north_star.value, json!(1234));
    }
}

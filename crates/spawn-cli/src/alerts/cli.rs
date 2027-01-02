//! CLI commands: `spawn alerts --once|--follow` and `spawn alert judge|record`.

use std::io::Write;
use std::time::Duration;

use serde_json::Value;
use spawn_postgres::PostgresStore;

use super::notices;
use super::settings::Settings;
use super::step::BATCH;
use super::util::{parse_span, time_text};
use crate::config::open_store;

pub(crate) const USAGE: &str = "usage: spawn alerts --once [--json] [--since <90s|30m|2h|1d|ms>]\n       spawn alerts --follow [--json] [--since <event id>]";
pub(crate) const VERDICTS: [&str; 4] = ["right", "false", "stale", "duplicate"];
pub(crate) const JUDGE_USAGE: &str = "usage: spawn alert judge <key> [<key>...] right|false|stale|duplicate\n       \
                           spawn alert resolve <key> [<key>...] [--note <reason>]\n       \
                           spawn alert record < <one alert.fired or alert.cleared JSON object>";
const RECORD_TAKES: &str =
    "spawn alert record takes one alert.fired or alert.cleared JSON object on stdin";

pub(crate) fn window_ms(since: Option<&str>) -> Result<i64, String> {
    match since.map(str::trim).filter(|s| !s.is_empty()) {
        None => Ok(Settings::from_env().0.window_ms),
        Some(text) => parse_span(text)
            .ok_or_else(|| format!("--since {text:?} is not a span (90s, 30m, 2h, 1d) or ms")),
    }
}

pub(crate) fn window(store: &PostgresStore, since: Option<&str>) -> Result<Value, String> {
    let span = window_ms(since)?;
    let now = store.now_ms().map_err(|e| e.to_string())?;
    let mut rows = store
        .alerts(now.saturating_sub(span))
        .map_err(|e| e.to_string())?;
    notices::fold(&mut rows);
    Ok(rows)
}

pub(crate) fn active_window(store: &PostgresStore, since: Option<&str>) -> Result<Value, String> {
    let span = window_ms(since)?;
    let now = store.now_ms().map_err(|e| e.to_string())?;
    let mut rows = store
        .active_alerts(now.saturating_sub(span))
        .map_err(|e| e.to_string())?;
    notices::fold(&mut rows);
    Ok(rows)
}

pub(super) fn lines(alerts: &[Value]) -> Vec<String> {
    let current = notices::current(alerts);
    alerts
        .iter()
        .filter_map(|alert| {
            if alert["state"].as_str() != Some("notice") {
                return Some(line(alert));
            }
            let (_, earlier) = current.iter().find(|(row, _)| std::ptr::eq(*row, alert))?;
            Some(if *earlier > 0 {
                format!("{} · {earlier} earlier", line(alert))
            } else {
                line(alert)
            })
        })
        .collect()
}

pub(crate) fn command(arguments: &[String]) -> Result<i32, String> {
    let (mut once, mut follow, mut json, mut since) = (false, false, false, None::<String>);
    let mut words = arguments.iter();
    while let Some(word) = words.next() {
        match word.as_str() {
            "--once" => once = true,
            "--follow" => follow = true,
            "--json" => json = true,
            "--since" => {
                since = Some(
                    words
                        .next()
                        .ok_or_else(|| format!("--since needs a value\n{USAGE}"))?
                        .clone(),
                );
            }
            other => return Err(format!("unexpected argument {other}\n{USAGE}")),
        }
    }
    if once == follow {
        return Err(USAGE.to_string());
    }
    let store = open_store()?;
    if once {
        let alerts = window(&store, since.as_deref())?;
        let alerts = alerts.as_array().cloned().unwrap_or_default();
        if json {
            println!("{}", Value::Array(alerts));
        } else {
            for line in lines(&alerts) {
                println!("{line}");
            }
        }
        return Ok(0);
    }
    let after = if let Some(text) = since.as_deref() {
        text.trim()
            .parse::<i64>()
            .map_err(|_| format!("--since {text:?} is not an event id\n{USAGE}"))?
    } else {
        let rows = store.open_alert_rows().map_err(|e| e.to_string())?;
        rows["cursor"].as_i64().unwrap_or_default()
    };
    follow_stream(&store, after, json)
}

pub(crate) fn record_argument(text: &str) -> Result<Value, String> {
    let record: Value =
        serde_json::from_str(text.trim()).map_err(|e| format!("not JSON ({e}): {RECORD_TAKES}"))?;
    match record.get("type").and_then(Value::as_str) {
        Some("alert.fired" | "alert.cleared") if record.is_object() => Ok(record),
        Some(other) if record.is_object() => Err(format!("{other:?} is not one: {RECORD_TAKES}")),
        _ => Err(format!("not an alert record object: {RECORD_TAKES}")),
    }
}

pub(crate) fn judge_arguments(arguments: &[String]) -> Result<(Vec<String>, String), String> {
    let [verb, keys @ .., verdict] = arguments else {
        return Err(JUDGE_USAGE.to_string());
    };
    if verb != "judge" || keys.is_empty() {
        return Err(JUDGE_USAGE.to_string());
    }
    if !VERDICTS.contains(&verdict.as_str()) {
        return Err(format!(
            "{verdict:?} is not a verdict (right, false, stale or duplicate): the last word is \
             the verdict\n{JUDGE_USAGE}"
        ));
    }
    for key in keys {
        if key.trim().is_empty() {
            return Err(format!("a key is empty\n{JUDGE_USAGE}"));
        }
        if VERDICTS.contains(&key.as_str()) {
            return Err(format!(
                "{key:?} is a verdict, not a key: only the last word is the verdict; nothing \
                 was judged\n{JUDGE_USAGE}"
            ));
        }
    }
    Ok((keys.to_vec(), verdict.clone()))
}

pub(crate) fn resolve_arguments(
    arguments: &[String],
) -> Result<(Vec<String>, Option<String>), String> {
    let mut keys = Vec::new();
    let mut note: Option<String> = None;
    let mut i = 1;
    while i < arguments.len() {
        let arg = &arguments[i];
        if arg == "--note" {
            i += 1;
            let val = arguments
                .get(i)
                .ok_or_else(|| format!("--note needs a value\n{JUDGE_USAGE}"))?;
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                note = Some(trimmed.to_string());
            }
        } else if let Some(val) = arg.strip_prefix("--note=") {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                note = Some(trimmed.to_string());
            }
        } else if arg.starts_with('-') {
            return Err(format!("unexpected flag {arg}\n{JUDGE_USAGE}"));
        } else if arg.trim().is_empty() {
            return Err(format!("a key is empty\n{JUDGE_USAGE}"));
        } else {
            keys.push(arg.clone());
        }
        i += 1;
    }
    if keys.is_empty() {
        return Err(JUDGE_USAGE.to_string());
    }
    Ok((keys, note))
}

pub(crate) fn alert(arguments: &[String]) -> Result<i32, String> {
    if matches!(arguments, [verb] if verb == "record") {
        return record_from_stdin();
    }
    if arguments.first().map(String::as_str) == Some("resolve") {
        let (keys, note) = resolve_arguments(arguments)?;
        let store = open_store()?;
        let res = store
            .alert_resolve(&keys, note.as_deref())
            .map_err(|e| format!("the alert was not resolved: {e}"))?;
        println!("{res}");
        let not_found = res["not_found"].as_array().map_or(0, Vec::len);
        return Ok(i32::from(not_found > 0));
    }
    let (keys, verdict) = judge_arguments(arguments)?;
    let store = open_store()?;
    Ok(judge_each(
        &store,
        &keys,
        &verdict,
        &mut |said| match said {
            Ok(line) => println!("{line}"),
            Err(line) => eprintln!("spawn: {line}"),
        },
    ))
}

pub(super) fn judge_each(
    store: &PostgresStore,
    keys: &[String],
    verdict: &str,
    say: &mut dyn FnMut(Result<String, String>),
) -> i32 {
    let mut status = 0;
    for key in keys {
        match store.alert_judge(key, verdict) {
            Ok(id) => say(Ok(format!("judged {key} {verdict} (event {id})"))),
            Err(error) => {
                say(Err(format!("{key} was not judged: {error}")));
                status = 1;
            }
        }
    }
    status
}

fn record_from_stdin() -> Result<i32, String> {
    let mut text = String::new();
    std::io::Read::read_to_string(&mut std::io::stdin(), &mut text)
        .map_err(|e| format!("read the alert record on stdin: {e}"))?;
    let record = record_argument(&text)?;
    let store = open_store()?;
    let event = store
        .alert_record(&record)
        .map_err(|e| format!("the alert was not recorded: {e}"))?;
    println!("{}", serde_json::json!({"event": event}));
    Ok(0)
}

pub(super) fn line(alert: &Value) -> String {
    let state = alert["state"].as_str().unwrap_or("open");
    let at = alert
        .get("cleared_at_ms")
        .and_then(Value::as_i64)
        .or_else(|| alert["fired_at_ms"].as_i64())
        .unwrap_or_default();
    let scored = alert["scored_at_ms"]
        .as_i64()
        .map(|s| format!(" (last scored {})", time_text(s)))
        .unwrap_or_default();
    format!(
        "{state} {} {} {} {}{scored}",
        alert["kind"].as_str().unwrap_or("alert"),
        alert["subject"].as_str().unwrap_or(""),
        time_text(at),
        alert["text"].as_str().unwrap_or("")
    )
}

fn follow_stream(store: &PostgresStore, after: i64, json: bool) -> Result<i32, String> {
    let mut cursor = after;
    let mut out = std::io::stdout();
    loop {
        let transitions = match store.alert_transitions(cursor, BATCH) {
            Ok(t) => t,
            Err(error) => {
                eprintln!("spawn alerts: {error}");
                std::thread::sleep(Duration::from_secs(1));
                continue;
            }
        };
        for t in transitions.as_array().into_iter().flatten() {
            cursor = cursor.max(t["event_id"].as_i64().unwrap_or_default());
            if json {
                let _ = writeln!(out, "{t}");
            } else {
                let _ = writeln!(
                    out,
                    "{} {} {} {} {}",
                    t["transition"].as_str().unwrap_or("fired"),
                    t["kind"].as_str().unwrap_or("alert"),
                    t["subject"].as_str().unwrap_or(""),
                    time_text(t["at_ms"].as_i64().unwrap_or_default()),
                    t["key"].as_str().unwrap_or("")
                );
            }
            let _ = out.flush();
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_arguments_parses_keys_and_note() {
        let args: Vec<String> = [
            "resolve",
            "backup_budget:1",
            "drill_failed:2",
            "--note",
            "pruned R2",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        let (keys, note) = resolve_arguments(&args).unwrap();
        assert_eq!(keys, vec!["backup_budget:1", "drill_failed:2"]);
        assert_eq!(note.as_deref(), Some("pruned R2"));

        let eq_args: Vec<String> = ["resolve", "k1", "--note=verified"]
            .into_iter()
            .map(String::from)
            .collect();
        let (keys2, note2) = resolve_arguments(&eq_args).unwrap();
        assert_eq!(keys2, vec!["k1"]);
        assert_eq!(note2.as_deref(), Some("verified"));

        assert!(resolve_arguments(&["resolve".into()]).is_err());
        assert!(resolve_arguments(&["resolve".into(), "k1".into(), "--note".into()]).is_err());
        assert!(resolve_arguments(&["resolve".into(), "--unknown".into()]).is_err());
    }
}

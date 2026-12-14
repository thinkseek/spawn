//! The commands: `spawn alerts --once|--follow` and `spawn alert
//! judge|record`.

use std::io::Write;
use std::time::Duration;

use serde_json::Value;
use spawn_postgres::PostgresStore;

use super::notices;
use super::settings::Settings;
use super::step::BATCH;
use super::time::{parse_span, time_text};
use crate::config::open_store;

/// The window `spawn alerts --once` and `/api/alerts` show, in ms: `since`
/// is a span (`90s`, `30m`, `2h`, `1d`, or a number of ms), else the
/// configured window.
pub(crate) fn window_ms(since: Option<&str>) -> Result<i64, String> {
    match since {
        None => Ok(Settings::from_env().0.window_ms),
        Some(text) if text.trim().is_empty() => Ok(Settings::from_env().0.window_ms),
        Some(text) => parse_span(text)
            .ok_or_else(|| format!("--since {text:?} is not a span (90s, 30m, 2h, 1d) or ms")),
    }
}

/// The alert window as `spawn alerts --once --json` and `/api/alerts`
/// answer it: the one array both show, with the notice fold (objectives 151
/// and 166, [`notices::fold`]): each task's or mission's notice that its
/// subject's next one follows says `superseded_by`, that one's key. Every
/// row stays; nothing is recorded.
pub(crate) fn window(store: &PostgresStore, since: Option<&str>) -> Result<Value, String> {
    let span = window_ms(since)?;
    let now = store.now_ms().map_err(|error| error.to_string())?;
    let mut rows = store
        .alerts(now.saturating_sub(span))
        .map_err(|error| error.to_string())?;
    notices::fold(&mut rows);
    Ok(rows)
}

/// Active-only slice of [`window`] for `/api/alerts?active=1` and `/api/home`:
/// fetches open alerts and notices in window (skipping cleared history in SQL)
/// and runs the same notice fold.
pub(crate) fn active_window(store: &PostgresStore, since: Option<&str>) -> Result<Value, String> {
    let span = window_ms(since)?;
    let now = store.now_ms().map_err(|error| error.to_string())?;
    let mut rows = store
        .active_alerts(now.saturating_sub(span))
        .map_err(|error| error.to_string())?;
    notices::fold(&mut rows);
    Ok(rows)
}

/// `spawn alerts --once` in text (objective 166), in the window's order:
/// each open and cleared alert's [`line`], and of the notices each
/// subject's newest only ([`notices::current`]), with " · N earlier" after
/// its line when notices came before it, as the Alerts view shows them.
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

/// The usage of `spawn alerts`, the only copy (main's help reads it).
pub(crate) const USAGE: &str = "usage: spawn alerts --once [--json] [--since <90s|30m|2h|1d|ms>]\n       spawn alerts --follow [--json] [--since <event id>]";

/// `spawn alerts`: the alerts now, or each transition as it is recorded.
pub(crate) fn command(arguments: &[String]) -> Result<i32, String> {
    let mut once = false;
    let mut follow = false;
    let mut json = false;
    let mut since: Option<String> = None;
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
            println!("{}", Value::Array(alerts.clone()));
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
        let rows = store.alert_rows().map_err(|error| error.to_string())?;
        rows["cursor"].as_i64().unwrap_or_default()
    };
    follow_stream(&store, after, json)
}

/// The verdicts an owner may give an alert (objective 092; `right`, a real
/// need, objective 148).
pub(crate) const VERDICTS: [&str; 4] = ["right", "false", "stale", "duplicate"];

/// The usage of `spawn alert`, the only copy (main's help reads it).
pub(crate) const JUDGE_USAGE: &str = "usage: spawn alert judge <key> [<key>...] right|false|stale|duplicate\n       \
                           spawn alert record < <one alert.fired or alert.cleared JSON object>";

/// What `spawn alert record` takes, as its refusals name it.
const RECORD_TAKES: &str =
    "spawn alert record takes one alert.fired or alert.cleared JSON object on stdin";

/// The record `spawn alert record` was given on stdin (`text`): one JSON
/// object whose `type` is `alert.fired` or `alert.cleared`, or why it is
/// not. Anything else is refused here, before the store (objective 172);
/// the store checks the record's shape and its rules.
pub(crate) fn record_argument(text: &str) -> Result<Value, String> {
    let record: Value = serde_json::from_str(text.trim())
        .map_err(|error| format!("not JSON ({error}): {RECORD_TAKES}"))?;
    match record.get("type").and_then(Value::as_str) {
        Some("alert.fired" | "alert.cleared") if record.is_object() => Ok(record),
        Some(other) if record.is_object() => Err(format!("{other:?} is not one: {RECORD_TAKES}")),
        _ => Err(format!("not an alert record object: {RECORD_TAKES}")),
    }
}

/// The arguments of `spawn alert`: `judge <key> [<key>...] <verdict>`, the
/// keys and the verdict, or why they are not (issue #71 (A)): the last word
/// is the verdict, every one before it a key. A key that is itself a
/// verdict word is refused here, before anything is judged: `judge k false
/// stale` is a slip, not a key named `false`, and judging `k` stale while
/// dropping the word would lose it silently.
pub(crate) fn judge_arguments(arguments: &[String]) -> Result<(Vec<String>, String), String> {
    let [verb, keys @ .., verdict] = arguments else {
        return Err(JUDGE_USAGE.to_string());
    };
    if verb != "judge" {
        return Err(JUDGE_USAGE.to_string());
    }
    if !VERDICTS.contains(&verdict.as_str()) {
        return Err(format!(
            "{verdict:?} is not a verdict (right, false, stale or duplicate): the last word is \
             the verdict\n{JUDGE_USAGE}"
        ));
    }
    if keys.is_empty() {
        return Err(JUDGE_USAGE.to_string());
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

/// `spawn alert judge <key> [<key>...] right|false|stale|duplicate`: the
/// owner's judgement of one alert or several, a real need (`right`,
/// objective 148) or one that should not have been raised. Each key records
/// its own `alert.judged` through `spawn_alert_record` and prints its own
/// line; an open alert is cleared by any verdict but `right`. The store
/// refuses a key no alert has, a notice and an alert judged already: a
/// refused key is said on stderr, the keys after it are still judged, and
/// the status is 1 when any was refused (issue #71 (A)).
pub(crate) fn alert(arguments: &[String]) -> Result<i32, String> {
    if matches!(arguments, [verb] if verb == "record") {
        return record_from_stdin();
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

/// Judge each of `keys` `verdict` through the store, in order, saying each
/// one's line as it is judged (`Err` for a refused key); a refusal does not
/// stop the keys after it. The status: 1 when any key was refused, else 0.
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

/// `spawn alert record`: one alert.fired or alert.cleared on stdin
/// ([`record_argument`]), recorded through the store's `alert_record`, which
/// masks its free text (objective 170) and checks its shape and rules (a
/// second fired, an unknown cleared, the owner). scripts/rsi/nightly.sh
/// records its alerts so, never by psql (objective 172). Prints `{event}`.
fn record_from_stdin() -> Result<i32, String> {
    let mut text = String::new();
    std::io::Read::read_to_string(&mut std::io::stdin(), &mut text)
        .map_err(|error| format!("read the alert record on stdin: {error}"))?;
    let record = record_argument(&text)?;
    let store = open_store()?;
    let event = store
        .alert_record(&record)
        .map_err(|error| format!("the alert was not recorded: {error}"))?;
    println!("{}", serde_json::json!({"event": event}));
    Ok(0)
}

/// One alert as a line for a person: its state, kind, subject, time and
/// text; an open `agent_stuck` also says when the session was last scored
/// (`scored_at_ms`, read with the window): a judge that has been down
/// since leaves the alert on an old score.
pub(super) fn line(alert: &Value) -> String {
    let state = alert["state"].as_str().unwrap_or("open");
    let at = alert
        .get("cleared_at_ms")
        .and_then(Value::as_i64)
        .or_else(|| alert["fired_at_ms"].as_i64())
        .unwrap_or_default();
    let scored = alert["scored_at_ms"]
        .as_i64()
        .map(|scored| format!(" (last scored {})", time_text(scored)))
        .unwrap_or_default();
    format!(
        "{state} {} {} {} {}{scored}",
        alert["kind"].as_str().unwrap_or("alert"),
        alert["subject"].as_str().unwrap_or(""),
        time_text(at),
        alert["text"].as_str().unwrap_or("")
    )
}

/// Print each transition after `after` as it is recorded, until stopped.
fn follow_stream(store: &PostgresStore, after: i64, json: bool) -> Result<i32, String> {
    let mut cursor = after;
    let mut out = std::io::stdout();
    loop {
        let transitions = match store.alert_transitions(cursor, BATCH) {
            Ok(transitions) => transitions,
            Err(error) => {
                // A read that failed is tried again: a stream that ends on
                // one glitch tells nobody what happened after it.
                eprintln!("spawn alerts: {error}");
                std::thread::sleep(Duration::from_secs(1));
                continue;
            }
        };
        for transition in transitions.as_array().into_iter().flatten() {
            let event_id = transition["event_id"].as_i64().unwrap_or_default();
            cursor = cursor.max(event_id);
            if json {
                let _ = writeln!(out, "{transition}");
            } else {
                let _ = writeln!(
                    out,
                    "{} {} {} {} {}",
                    transition["transition"].as_str().unwrap_or("fired"),
                    transition["kind"].as_str().unwrap_or("alert"),
                    transition["subject"].as_str().unwrap_or(""),
                    time_text(transition["at_ms"].as_i64().unwrap_or_default()),
                    transition["key"].as_str().unwrap_or("")
                );
            }
            let _ = out.flush();
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

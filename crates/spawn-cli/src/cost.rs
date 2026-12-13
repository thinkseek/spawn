//! What the fleet's model calls cost (objective 041; docs/fleet-architecture.md
//! §3.5).
//!
//! The Bridge appends one `model.usage` event per assistant message it reads
//! from an execution's transcript (crate spawn-core, `ingest::claude_usage`).
//! The loop's cost step ([`record`]) folds them into `spawn_cost_messages`:
//! once per message id, its largest usage, at its earliest line's time,
//! under its model, for the execution, its agent, the task the agent held
//! then and that task's mission, and prices it there and then by
//! [`Prices`]: a later price change rewrites no past cost, and a restarted
//! loop counts no message twice. `GET /api/cost` ([`window`]) answers the
//! totals of the last 24 h or 7 d; the alerts step reads each budgeted
//! mission's spend of the UTC day (crate::alerts, `cost_budget`).
//! Each time the loop starts, [`archive`] counts what only the transcript
//! archive holds (objective 048), and the answer says `counted_since_ms`,
//! the time of the earliest message the record holds.

use serde_json::{Value, json};
use spawn_postgres::{ModelPrice, PostgresStore};

pub(crate) use crate::model_prices::Prices;

pub(crate) mod archive;
pub(crate) mod sessions;

/// The loop's cost step: fold what the Bridge recorded since, priced now.
/// A line for the loop's log when it recorded anything.
pub(crate) fn record(store: &PostgresStore, prices: &Prices) -> Result<Option<String>, String> {
    let count = store
        .cost_record(prices.as_value())
        .map_err(|error| format!("cost: {error}"))?;
    Ok((count > 0).then(|| format!("cost: recorded {count} model call{}", plural(count))))
}

/// The one-time startup backfill of rows the fleet's newer names left
/// unpriced (`spawn_cost_backfill_unpriced`): never rewrites a priced row.
/// A line for the loop's log when it backfilled any row.
pub(crate) fn backfill_unpriced(
    store: &PostgresStore,
    prices: &Prices,
) -> Result<Option<String>, String> {
    store
        .cost_seed(Prices::built_in().as_value(), prices.as_value())
        .map_err(|e| e.to_string())?;
    let count = store
        .cost_backfill_unpriced(prices.as_value())
        .map_err(|error| format!("cost backfill: {error}"))?;
    Ok((count > 0).then(|| {
        format!(
            "cost: backfilled {count} unpriced model call{}",
            plural(count)
        )
    }))
}

pub(crate) const USAGE: &str = "usage: spawn cost price set <model> (--price <input,output,cache_write,cache_read> | --price-like <model> | --price-free)";

pub(crate) fn command(args: &[String]) -> Result<i32, String> {
    let [price, set, model, rest @ ..] = args else {
        return Err(USAGE.into());
    };
    if price != "price" || set != "set" || !spawn_core::command::is_model_label(model) {
        return Err(USAGE.into());
    }
    let flags = crate::Flags::parse_with_switches(rest, &["price-free"])?;
    if flags.names().any(|f| !matches!(f, "price" | "price-like")) {
        return Err(USAGE.into());
    }
    let declaration = crate::model_prices::declaration(&flags)?;
    if matches!(declaration, ModelPrice::Lookup {}) {
        return Err(USAGE.into());
    }
    let (_, count) = crate::open_store()?
        .cost_price(Prices::from_env()?.as_value(), model, &declaration, None)
        .map_err(|e| e.to_string())?;
    println!("{}", json!({"model":model, "backfilled":count}));
    Ok(0)
}

fn plural(count: i64) -> &'static str {
    if count == 1 { "" } else { "s" }
}

/// The windows `/api/cost` answers, and their length.
const WINDOWS: [(&str, i64); 2] = [("24h", 86_400_000), ("7d", 7 * 86_400_000)];

/// The window a request names (`24h` when it names none), and its length.
pub(crate) fn window_of(asked: Option<&str>) -> Result<(&'static str, i64), String> {
    let asked = asked.filter(|text| !text.is_empty()).unwrap_or("24h");
    WINDOWS
        .iter()
        .find(|(name, _)| *name == asked)
        .copied()
        .ok_or_else(|| format!("window is 24h or 7d, not {asked}"))
}

const HOUR_MS: i64 = 3_600_000;
const DAY_MS: i64 = 86_400_000;

/// The step of a window's trend: an hour in a day's window, a day in a
/// longer one.
fn trend_step(length_ms: i64) -> i64 {
    if length_ms <= DAY_MS { HOUR_MS } else { DAY_MS }
}

/// `GET /api/cost?window=`: the cost of the messages timed in [now minus
/// the window, now), on the database's clock. For the page's dashboard
/// (GitHub #64) it also says: `previous`, the window of equal length just
/// before it, as [`summary`] gives it (`total`, `landed`,
/// `usd_per_landing`, `since_ms`, `until_ms`); `trend`, the window in steps
/// of an hour (24h) or a day (7d) ([`PostgresStore::cost_trend`]); and
/// `budgets`, each mission with a daily budget and its spend of the UTC day
/// so far, the very reading the `cost_budget` alert takes
/// ([`PostgresStore::cost_budgets`]). And `sessions`: the other Claude Code
/// sessions on this host in the same window, KEPT APART from every figure
/// above (`{total, rows (one per project directory), counted_since_ms}`,
/// [`PostgresStore::cost_sessions`]; counted by [`sessions`]). And
/// `coverage` (GitHub #728): every remote agent job that finished in the
/// window, joined by execution id to those same cost messages, as
/// `{total, collected, collected_unpriced, not_provided, collection_failed,
/// with_usage, missing, unpriced, model_mismatch, retried, reasons,
/// outcomes, listed, truncated, executions}` ([`PostgresStore::cost_coverage`]);
/// a job without usage says why (unsupported source, failed run, no
/// execution, unknown), and its actual paid amount is unknown without a
/// receipt, never zero.
pub(crate) fn window(store: &PostgresStore, name: &str, length_ms: i64) -> Result<Value, String> {
    let mut answer = timed(store, name, length_ms, PostgresStore::cost_window)?;
    let (Some(since_ms), Some(until_ms)) =
        (answer["since_ms"].as_i64(), answer["until_ms"].as_i64())
    else {
        return Ok(answer);
    };
    let previous_since = since_ms.saturating_sub(length_ms);
    let mut previous = store
        .cost_summary(previous_since, since_ms)
        .map_err(|error| error.to_string())?;
    if let Value::Object(map) = &mut previous {
        map.insert("since_ms".to_string(), json!(previous_since));
        map.insert("until_ms".to_string(), json!(since_ms));
    }
    let trend = store
        .cost_trend(since_ms, until_ms, trend_step(length_ms))
        .map_err(|error| error.to_string())?;
    let day_start = until_ms - until_ms.rem_euclid(DAY_MS);
    let budgets = store
        .cost_budgets(day_start, until_ms.saturating_add(1))
        .map_err(|error| error.to_string())?;
    let sessions = store
        .cost_sessions(since_ms, until_ms)
        .map_err(|error| error.to_string())?;
    let coverage = store
        .cost_coverage(since_ms, until_ms)
        .map_err(|error| error.to_string())?;
    if let Value::Object(map) = &mut answer {
        map.insert("previous".to_string(), previous);
        map.insert("trend_step_ms".to_string(), json!(trend_step(length_ms)));
        map.insert("trend".to_string(), trend);
        map.insert("budgets".to_string(), budgets);
        map.insert("sessions".to_string(), sessions);
        map.insert("coverage".to_string(), coverage);
    }
    Ok(answer)
}

/// The same window's `total`, `landed` and `usd_per_landing` alone
/// ([`PostgresStore::cost_summary`]), for the Core lines card.
pub(crate) fn summary(store: &PostgresStore, name: &str, length_ms: i64) -> Result<Value, String> {
    timed(store, name, length_ms, PostgresStore::cost_summary)
}

/// `read` over [now minus `length_ms`, now) on the database's clock, the
/// window's name and bounds added.
fn timed(
    store: &PostgresStore,
    name: &str,
    length_ms: i64,
    read: fn(&PostgresStore, i64, i64) -> Result<Value, spawn_core::port::StoreError>,
) -> Result<Value, String> {
    let until_ms = store.database_now_ms().map_err(|error| error.to_string())?;
    let since_ms = until_ms.saturating_sub(length_ms);
    let mut answer = read(store, since_ms, until_ms).map_err(|error| error.to_string())?;
    if let Value::Object(map) = &mut answer {
        map.insert("window".to_string(), json!(name));
        map.insert("since_ms".to_string(), json!(since_ms));
        map.insert("until_ms".to_string(), json!(until_ms));
    }
    Ok(answer)
}

/// An amount in dollars as the alert's text says it: to the cent, and a
/// cost that is not zero never as $0.00.
pub(crate) fn dollars(usd: f64) -> String {
    let cents = (usd * 100.0).round() / 100.0;
    if usd > 0.0 && cents == 0.0 {
        "<$0.01".to_string()
    } else {
        format!("${cents:.2}")
    }
}

#[cfg(test)]
mod tests {
    use super::{dollars, window_of};

    #[test]
    fn a_days_trend_steps_by_the_hour_and_a_weeks_by_the_day() {
        assert_eq!(super::trend_step(86_400_000), 3_600_000);
        assert_eq!(super::trend_step(7 * 86_400_000), 86_400_000);
    }

    #[test]
    fn the_window_is_24h_by_default_or_7d_and_nothing_else() {
        assert_eq!(window_of(None), Ok(("24h", 86_400_000)));
        assert_eq!(window_of(Some("")), Ok(("24h", 86_400_000)));
        assert_eq!(window_of(Some("7d")), Ok(("7d", 604_800_000)));
        assert!(window_of(Some("30d")).is_err());
    }

    #[test]
    fn an_amount_reads_to_the_cent_and_never_zero_when_it_is_not() {
        assert_eq!(dollars(0.9355), "$0.94");
        assert_eq!(dollars(0.5), "$0.50");
        assert_eq!(dollars(0.001), "<$0.01");
        assert_eq!(dollars(0.0), "$0.00");
    }
}

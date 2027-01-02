//! `spawn scorecard` and `/api/scorecard` across fleet, missions, and UTC days.

mod ab;
pub(crate) mod delivery;
pub(crate) mod fleet;
mod history;
pub(crate) mod interventions;
mod measure;
pub(crate) mod queue_posts;
pub(crate) mod time;
mod transcripts;

#[cfg(test)]
mod tests;

use std::fmt::Write as _;
use std::path::Path;

use serde_json::{Value, json};
use spawn_core::port::TranscriptArchive as _;
use spawn_core::stage_progress::summarize_ab_gains;
use spawn_postgres::PostgresStore;

pub(crate) use ab::extract_feature_from_goal;
use ab::fold_ab_trail;
use history::{Facts, History};
use measure::{
    MIN_N, Scope, Window, active_missions, collect_scope_buckets, dimensions, system_friction,
    trust,
};
use time::{DAY_MS, format_rfc3339, parse_rfc3339, parse_span};

const DEFAULT_SPAN_MS: i64 = 7 * DAY_MS;
const MAX_WINDOW_DAYS: i64 = 400;

pub(crate) const USAGE: &str = "usage: spawn scorecard [--mission N] [--since <time>] [--until <time>] [--json] [--root <dir>]\n       spawn scorecard delivery [--mission N] [--since <time>] [--until <time>] [--json] [--tasks]";

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Query {
    pub(crate) mission: Option<String>,
    pub(crate) since: Option<String>,
    pub(crate) until: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Failure {
    Request(String),
    Record(String),
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Request(e) | Self::Record(e) => f.write_str(e),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum When {
    At(i64),
    Ago(i64),
}

pub(super) fn named_window(
    table: &[(&'static str, i64)],
    window: Option<&str>,
    until: Option<&str>,
    now: impl FnOnce() -> Result<i64, Failure>,
) -> Result<(&'static str, Window), Failure> {
    let asked = window.unwrap_or("24h");
    let (name, len) = table
        .iter()
        .find(|(n, _)| *n == asked)
        .copied()
        .ok_or_else(|| {
            let names: Vec<_> = table.iter().map(|(n, _)| *n).collect();
            Failure::Request(format!("window {asked}: not one of {}", names.join(", ")))
        })?;
    let until = match until {
        Some(t) => parse_rfc3339(t).ok_or_else(|| {
            Failure::Request(format!(
                "until {t}: not an RFC 3339 time (2026-10-31T00:00:00Z)"
            ))
        })?,
        None => now()?,
    };
    Ok((
        name,
        Window {
            since: until.saturating_sub(len),
            until,
        },
    ))
}

fn when(flag: &str, text: &str) -> Result<When, Failure> {
    parse_rfc3339(text).map(When::At).or_else(|| parse_span(text).map(When::Ago)).ok_or_else(|| {
        Failure::Request(format!(
            "--{flag} {text}: not an RFC 3339 time (2026-10-02T00:00:00Z) or a span back (36h, 7d)"
        ))
    })
}

pub(super) fn window(
    since: Option<When>,
    until: Option<When>,
    now: i64,
) -> Result<Window, Failure> {
    let until = match until {
        None => now,
        Some(When::At(at)) => at,
        Some(When::Ago(span)) => now.saturating_sub(span),
    };
    let since = match since {
        None => until.saturating_sub(DEFAULT_SPAN_MS),
        Some(When::At(at)) => at,
        Some(When::Ago(span)) => until.saturating_sub(span),
    };
    if since >= until {
        return Err(Failure::Request(format!(
            "the window [{}, {}) is empty: --since must be before --until",
            format_rfc3339(since),
            format_rfc3339(until)
        )));
    }
    if until - since > MAX_WINDOW_DAYS * DAY_MS {
        return Err(Failure::Request(format!(
            "the window is longer than {MAX_WINDOW_DAYS} days"
        )));
    }
    Ok(Window { since, until })
}

type ParsedQuery = (Option<i64>, Option<When>, Option<When>);

pub(super) fn parse_query(q: &Query) -> Result<ParsedQuery, Failure> {
    let mission = q
        .mission
        .as_deref()
        .map(|t| {
            t.parse::<i64>()
                .ok()
                .filter(|id| *id > 0)
                .ok_or_else(|| Failure::Request(format!("--mission {t}: not a mission id")))
        })
        .transpose()?;
    let since = q.since.as_deref().map(|t| when("since", t)).transpose()?;
    let until = q.until.as_deref().map(|t| when("until", t)).transpose()?;
    Ok((mission, since, until))
}

pub(crate) fn validate_query(query: &Query) -> Result<(), Failure> {
    parse_query(query).map(|_| ())
}

pub(crate) fn measure(
    store: &PostgresStore,
    root: Option<&Path>,
    query: &Query,
) -> Result<Value, Failure> {
    let root = root.ok_or_else(|| {
        Failure::Record(
            "no transcript archive to read the cost from: SPAWN_WORKSPACE_ROOT is not set (or pass --root)".to_string(),
        )
    })?;
    measure_archive(store, Some(root), query)
}

pub(crate) fn measure_api(
    store: &PostgresStore,
    root: Option<&Path>,
    query: &Query,
) -> Result<Value, Failure> {
    measure_archive(store, root, query)
}

fn rec_err(e: impl std::fmt::Display) -> Failure {
    Failure::Record(e.to_string())
}

fn measure_archive(
    store: &PostgresStore,
    root: Option<&Path>,
    query: &Query,
) -> Result<Value, Failure> {
    let (mission, since, until) = parse_query(query)?;
    let now = match (since, until) {
        (Some(When::At(_)), Some(When::At(_))) => 0,
        _ => store.database_now_ms().map_err(rec_err)?,
    };
    let win = window(since, until, now)?;
    let mut facts: Facts =
        serde_json::from_value(store.scorecard_facts(win.until).map_err(rec_err)?)
            .map_err(|e| Failure::Record(format!("the record's facts: {e}")))?;
    let undeployed = store.scorecard_undeployed_missions().map_err(rec_err)?;
    facts.undeployed_missions = Some(
        serde_json::from_value(undeployed)
            .map_err(|e| Failure::Record(format!("the missions no deploy ships: {e}")))?,
    );
    let prev_since = win.since - (win.until - win.since);
    let (progress, messages, reach) = match root {
        Some(root) => {
            let archive = root.join(spawn_host::TRANSCRIPT_DIRECTORY);
            let progress = spawn_host::LocalTranscriptArchive::new(&archive)
                .progress()
                .map_err(rec_err)?;
            let (messages, reach) =
                transcripts::read_archive(&archive, prev_since).map_err(Failure::Record)?;
            (progress, messages, reach)
        }
        None => (Vec::new(), Vec::new(), transcripts::Reach::From(None)),
    };
    let mut history = History::from_record(&facts, &messages);
    if let Some(posts) = interventions::queue_posts_between(prev_since, win.until) {
        history.queue_posts(&posts);
    }
    history.clip(prev_since, win.until);
    let mut out = card(&history, win, mission)?;
    attach_pg_cost(store, &mut out, win, prev_since);
    settle(
        &mut out,
        spawn_core::transcripts::settling(&progress, win.until),
    );
    reach_tokens(&mut out, reach, win.since, prev_since);
    if fleet_has_pg_cost(&out)
        && let Some(obj) = out.as_object_mut()
    {
        obj.insert("tokens_short".into(), Value::Null);
        obj.insert("tokens_from_ms".into(), Value::Null);
    }
    if let Some(obj) = out.as_object_mut() {
        obj.insert("owner_runs_from_ms".into(), json!(facts.owner_runs_from_ms));
    }
    Ok(out)
}

fn attach_pg_cost(store: &PostgresStore, card: &mut Value, win: Window, prev_since: i64) {
    for scope in card["scopes"].as_array_mut().into_iter().flatten() {
        let mid = scope["mission"].as_i64();
        let Ok(cur) = store.cost_summary_for_mission(win.since, win.until, mid) else {
            continue;
        };
        let usd_total = cur["total"]["usd"].as_f64().unwrap_or(0.0);
        let t = &cur["total"]["tokens"];
        let pg_tokens: i64 = ["input", "output", "cache_write", "cache_read"]
            .iter()
            .filter_map(|k| t[*k].as_i64())
            .sum();
        let unpriced_tokens = cur["total"]["unpriced_tokens"].as_i64().unwrap_or(0);
        if usd_total <= 0.0 && pg_tokens == 0 && unpriced_tokens == 0 {
            continue;
        }
        let landed = scope["dimensions"]["cost"]["n"].as_i64().unwrap_or(0);
        #[allow(clippy::cast_precision_loss)]
        let usd_per_landing = cur["usd_per_landing"]
            .as_f64()
            .or_else(|| (landed > 0 && usd_total > 0.0).then(|| usd_total / landed as f64));
        let prev_usd = store
            .cost_summary_for_mission(prev_since, win.since, mid)
            .ok()
            .and_then(|p| p["usd_per_landing"].as_f64());
        if let Some(cost) = scope
            .pointer_mut("/dimensions/cost")
            .and_then(Value::as_object_mut)
        {
            cost.insert("usd_total".into(), json!(usd_total));
            cost.insert("usd_per_landing".into(), json!(usd_per_landing));
            cost.insert("previous_usd_per_landing".into(), json!(prev_usd));
            cost.insert("pg_tokens".into(), json!(pg_tokens));
            cost.insert("unpriced_tokens".into(), json!(unpriced_tokens));
            if usd_per_landing.is_some() {
                let enough = cost.get("enough").and_then(Value::as_bool).unwrap_or(false);
                cost.insert(
                    "trend".into(),
                    json!(usd_cost_trend(usd_per_landing, prev_usd, enough)),
                );
            }
        }
    }
}

pub(super) fn usd_cost_trend(
    cur: Option<f64>,
    prev: Option<f64>,
    enough: bool,
) -> Option<&'static str> {
    const EPS: f64 = 1e-4;
    let (cur, prev) = (enough.then_some(cur).flatten()?, prev?);
    if !cur.is_finite() || !prev.is_finite() {
        return None;
    }
    Some(if cur + EPS < prev {
        "better"
    } else if cur > prev + EPS {
        "worse"
    } else {
        "same"
    })
}

fn fleet_has_pg_cost(card: &Value) -> bool {
    card["scopes"].as_array().into_iter().flatten().any(|s| {
        s["dimensions"]["cost"]["pg_tokens"].as_i64().unwrap_or(0) > 0
            || s["dimensions"]["cost"]["usd_total"]
                .as_f64()
                .is_some_and(|u| u > 0.0)
    })
}

fn reach_tokens(card: &mut Value, reach: transcripts::Reach, since: i64, prev_since: i64) {
    let (short, from) = match reach {
        transcripts::Reach::From(None) => (Some("window"), None),
        transcripts::Reach::From(Some(o)) if o > since => (Some("window"), Some(o)),
        transcripts::Reach::From(Some(o)) if o > prev_since => (Some("previous"), Some(o)),
        transcripts::Reach::Before | transcripts::Reach::From(Some(_)) => (None, None),
    };
    if let Some(obj) = card.as_object_mut() {
        obj.insert("tokens_short".into(), json!(short));
        obj.insert("tokens_from_ms".into(), json!(from));
    }
}

fn settle(card: &mut Value, settling: bool) {
    if let Some(obj) = card.as_object_mut() {
        obj.insert("settling".into(), json!(settling));
    }
}

fn card(history: &History, win: Window, mission: Option<i64>) -> Result<Value, Failure> {
    let prev = Window {
        since: win.since - (win.until - win.since),
        until: win.since,
    };
    let both = Window {
        since: prev.since,
        until: win.until,
    };
    let scopes: Vec<Scope> = match mission {
        Some(id) if history.missions.contains(&id) => vec![Scope::Mission(id)],
        Some(id) => {
            return Err(Failure::Request(format!(
                "no record names mission {id} before {}",
                format_rfc3339(win.until)
            )));
        }
        None => {
            let active_ids = active_missions(history, both);
            std::iter::once(Scope::Fleet)
                .chain(
                    history
                        .missions
                        .iter()
                        .copied()
                        .filter(|id| active_ids.contains(id))
                        .map(Scope::Mission),
                )
                .collect()
        }
    };
    let day_windows = time::days(win.since, win.until);
    let scopes: Vec<Value> = collect_scope_buckets(history, &scopes, win, prev, &day_windows)
        .into_iter()
        .map(|bucket| {
            let days: Vec<Value> = day_windows
                .iter()
                .zip(&bucket.days)
                .map(|((day, _, _), dc)| {
                    json!({
                        "day": day,
                        "trust": trust(dc, None),
                        "dimensions": dimensions(dc, None),
                    })
                })
                .collect();
            let (kind, id) = match bucket.scope {
                Scope::Fleet => ("fleet", None),
                Scope::Mission(id) => ("mission", Some(id)),
            };
            json!({
                "scope": kind,
                "mission": id,
                "trust": trust(&bucket.now, Some(&bucket.before)),
                "dimensions": dimensions(&bucket.now, Some(&bucket.before)),
                "system_friction": system_friction(&bucket.now),
                "ab_gains": summarize_ab_gains(&bucket.now.ab_gains),
                "ab_experiments": fold_ab_trail(&bucket.now.ab_experiments),
                "days": days,
            })
        })
        .collect();
    Ok(json!({
        "since_ms": win.since,
        "until_ms": win.until,
        "previous_since_ms": prev.since,
        "min_n": MIN_N,
        "scopes": scopes,
    }))
}

pub(crate) fn command(arguments: &[String]) -> Result<i32, String> {
    if let Some((first, rest)) = arguments.split_first()
        && first == "delivery"
    {
        return delivery::command(rest);
    }
    let (mut query, mut json, mut root) = (Query::default(), false, None);
    let mut words = arguments.iter();
    while let Some(word) = words.next() {
        if word == "--json" {
            json = true;
            continue;
        }
        let slot = match word.as_str() {
            "--mission" => &mut query.mission,
            "--since" => &mut query.since,
            "--until" => &mut query.until,
            "--root" => &mut root,
            other => return Err(format!("unexpected argument {other}; {USAGE}")),
        };
        let val = words
            .next()
            .filter(|v| !v.starts_with("--"))
            .ok_or_else(|| format!("{word} needs a value; {USAGE}"))?;
        *slot = Some(val.clone());
    }
    validate_query(&query).map_err(|e| e.to_string())?;
    let root = root.or_else(|| crate::env_value("SPAWN_WORKSPACE_ROOT"));
    let store = crate::open_store()?;
    let card =
        measure(&store, root.as_deref().map(Path::new), &query).map_err(|e| e.to_string())?;
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&card).map_err(|e| e.to_string())?
        );
    } else {
        print!("{}", text(&card));
    }
    Ok(0)
}

fn show(value: &Value) -> String {
    let s = value.to_string();
    s.strip_suffix(".0").map_or(s.clone(), str::to_string)
}

fn span(ms: i64) -> String {
    let s = ms / 1000;
    if s >= 3600 {
        format!("{}h{:02}m", s / 3600, s / 60 % 60)
    } else if s >= 60 {
        format!("{}m{:02}s", s / 60, s % 60)
    } else {
        format!("{s}s")
    }
}

fn ms(value: &Value) -> String {
    value
        .as_i64()
        .map_or_else(|| show(value), |m| format!("{m} ms ({})", span(m)))
}

fn counts_of(value: &Value, order: &[&str]) -> String {
    order
        .iter()
        .map(|n| {
            format!(
                "{n} {}",
                value.get(*n).map_or_else(|| "0".to_string(), show)
            )
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn parts_of(name: &str, f: &Value) -> String {
    match name {
        "throughput" => format!(
            "landed {}, open hours {}",
            show(&f["landed"]),
            show(&f["open_hours"])
        ),
        "first_pass" => format!("first pass {}", show(&f["first_pass"])),
        "report_to_live" => {
            let since = match (f["covered"].as_bool(), f["measured_from_ms"].as_i64()) {
                (Some(false), Some(from)) => format!(", measured since {}", format_rfc3339(from)),
                _ => String::new(),
            };
            format!("not live yet {}{since}", show(&f["not_live"]))
        }
        "rework" => format!(
            "send-backs {}: {}",
            show(&f["send_backs"]),
            counts_of(
                &f["by_verdict"],
                &["rejected", "conflict", "incompatible", "reviewed"]
            )
        ),
        "autonomy" => {
            let mut kinds = vec!["command", "resume", "owner_task", "cancel_reassign"];
            for k in ["owner_decision", "steering"] {
                if f["by_kind"].get(k).is_some() {
                    kinds.push(k);
                }
            }
            format!(
                "interventions {}: {}",
                show(&f["interventions"]),
                counts_of(&f["by_kind"], &kinds)
            )
        }
        "reliability" => format!(
            "events {}: {}",
            show(&f["events"]),
            counts_of(
                &f["by_kind"],
                &[
                    "failed_command",
                    "spent_delivery",
                    "stall",
                    "gate_infrastructure"
                ]
            )
        ),
        "cost" => {
            let models = f["by_model"]
                .as_object()
                .map(|m| {
                    m.iter()
                        .map(|(k, p)| {
                            let t = p.get("tokens").map(show).unwrap_or_default();
                            match p.get("per_landed").filter(|v| !v.is_null()) {
                                Some(per) => format!("{k} {t} ({} per landing)", show(per)),
                                None => format!("{k} {t}"),
                            }
                        })
                        .collect::<Vec<_>>()
                        .join(", ")
                })
                .unwrap_or_default();
            let per = &f["gate_ms_per_landed"];
            let per_s = if per.is_null() {
                String::new()
            } else {
                format!(", {} ms per landing", show(per))
            };
            format!(
                "tokens {}{}{models}; gate machine time {}{per_s}",
                show(&f["tokens"]),
                if models.is_empty() { "" } else { ": " },
                ms(&f["gate_ms"]),
            )
        }
        "gate_time" => format!(
            "runs {} (the owner's {}, tasks' {}); undecided {} of {} over {} runs",
            show(&f["runs"]),
            show(&f["owner_runs"]),
            show(&f["task_runs"]),
            ms(&f["undecided_ms"]),
            ms(&f["total_ms"]),
            show(&f["undecided_runs"])
        ),
        _ => String::new(),
    }
}

fn line(name: &str, dim: &Value, min_n: &Value) -> String {
    let enough = dim["enough"].as_bool().unwrap_or(false);
    let n = show(&dim["n"]);
    let as_ms = matches!(name, "lead_time" | "gate_time" | "report_to_live");
    let shown = |v: &Value| if as_ms { ms(v) } else { show(v) };
    let val = &dim["value"];
    let value = if enough && !val.is_null() {
        match name {
            "throughput" => format!("{} landings per open hour", show(val)),
            "lead_time" => format!("median {}, p90 {}, n {n}", ms(val), ms(&dim["p90"])),
            "first_pass" => format!("{} of landings, n {n}", show(val)),
            "rework" => format!("{} send-backs per landing, n {n}", show(val)),
            "autonomy" => format!("{} interventions per landing, n {n}", show(val)),
            "reliability" => format!("{} failures per landing, n {n}", show(val)),
            "cost" => format!("{} tokens per landing, n {n}", show(val)),
            "gate_time" => format!("median {} over {n} runs", ms(val)),
            "report_to_live" => format!("median {}, p90 {}, n {n} live", ms(val), ms(&dim["p90"])),
            _ => show(val),
        }
    } else {
        format!("not enough data (n {n}, minimum {})", show(min_n))
    };
    let prev = &dim["previous"];
    let prev_s = if prev.is_null() {
        "previous none".to_string()
    } else {
        format!("previous {}", shown(prev))
    };
    let trend = dim["trend"]
        .as_str()
        .map_or(String::new(), |t| format!(", {t}"));
    let label = name.replace('_', " ");
    let parts = parts_of(name, dim);
    let parts = if parts.is_empty() || name == "lead_time" {
        String::new()
    } else {
        format!(" ({parts})")
    };
    format!(
        "  {label:<12} {value}{parts}  [{} is better; {prev_s}{trend}]\n",
        dim["better"].as_str().unwrap_or("?")
    )
}

fn days_table(days: &[Value]) -> String {
    const COLS: [(&str, &str); 8] = [
        ("throughput", "throughput"),
        ("lead_time", "lead_time_ms"),
        ("first_pass", "first_pass"),
        ("rework", "rework"),
        ("autonomy", "autonomy"),
        ("reliability", "reliability"),
        ("cost", "cost"),
        ("gate_time", "gate_time_ms"),
    ];
    let mut out = String::from("  days (- not enough data):\n    day       ");
    for (_, h) in COLS {
        let _ = write!(out, "  {h:>12}");
    }
    out.push('\n');
    for day in days {
        let _ = write!(out, "    {}", day["day"].as_str().unwrap_or("?"));
        for (name, _) in COLS {
            let v = day
                .pointer(&format!("/dimensions/{name}/value"))
                .filter(|v| !v.is_null())
                .map_or_else(|| "-".to_string(), show);
            let _ = write!(out, "  {v:>12}");
        }
        out.push('\n');
    }
    out
}

fn friction_line(f: &Value) -> String {
    let tax = match f["tax"].as_f64() {
        Some(t) => format!(
            "{:.1}% of {} judged tasks",
            t * 100.0,
            show(&f["judged_tasks"])
        ),
        None => "no judged task".to_string(),
    };
    let top = f["top"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|t| {
            format!(
                "{} {} ({} s)",
                t["bucket"].as_str().unwrap_or("?").replace('_', " "),
                show(&t["incidents"]),
                show(&t["wasted_secs"])
            )
        })
        .collect::<Vec<_>>()
        .join(", ");
    let top = if top.is_empty() {
        String::new()
    } else {
        format!("; top: {top}")
    };
    format!(
        "  system       tax {tax}; {} friction(s) hit {} task(s), {} s wasted{top}\n",
        show(&f["incidents"]),
        show(&f["affected_tasks"]),
        show(&f["wasted_secs"])
    )
}

pub(crate) fn text(card: &Value) -> String {
    let at = |k: &str| card[k].as_i64().unwrap_or(0);
    let min_n = &card["min_n"];
    let settling = if card["settling"].as_bool() == Some(true) {
        "; settling: a turn running at the window's end may add to its cost"
    } else {
        ""
    };
    let short = match (
        card["tokens_short"].as_str(),
        card["tokens_from_ms"].as_i64(),
    ) {
        (Some("window"), Some(from)) => format!(
            "; tokens: the transcript archive begins at {}, after this window's start: tokens before it are not counted",
            format_rfc3339(from)
        ),
        (Some("window"), None) => {
            "; tokens: the transcript archive holds no model call: no tokens are counted"
                .to_string()
        }
        (Some("previous"), Some(from)) => format!(
            "; tokens: the transcript archive begins at {}, after the previous window's start: its tokens before it are not counted",
            format_rfc3339(from)
        ),
        _ => String::new(),
    };
    let mut out = format!(
        "spawn scorecard {} to {} (previous window from {}); minimum n {}{settling}{short}\n",
        format_rfc3339(at("since_ms")),
        format_rfc3339(at("until_ms")),
        format_rfc3339(at("previous_since_ms")),
        show(min_n)
    );
    for scope in card["scopes"].as_array().into_iter().flatten() {
        let title = scope["mission"]
            .as_i64()
            .map_or_else(|| "fleet".to_string(), |id| format!("mission {id}"));
        let _ = write!(out, "\n{title}\n");
        if let Some(t) = scope.get("trust") {
            let val = t["value"].as_f64().map_or_else(
                || format!("not enough data (n {})", show(&t["n"])),
                |v| format!("{:.1}% (n {})", v * 100.0, show(&t["n"])),
            );
            let _ = writeln!(out, "  trust        {val}");
        }
        for name in measure::NAMES {
            if let Some(dim) = scope.pointer(&format!("/dimensions/{name}")) {
                out.push_str(&line(name, dim, min_n));
            }
        }
        if let Some(friction) = scope.get("system_friction") {
            out.push_str(&friction_line(friction));
        }
        if let Some(days) = scope["days"].as_array() {
            out.push_str(&days_table(days));
        }
    }
    out
}

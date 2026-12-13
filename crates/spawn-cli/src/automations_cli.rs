//! `spawn automation`: CLI for authorized schedules, event triggers, and
//! long-running goals (Issue #740).

use serde_json::{Value, json};
use spawn_core::automation::{
    DeliveryTarget, LongRunLimits, MisfirePolicy, OutboundAuth, PaidUsageAuth, TriggerSpec,
};
use spawn_core::time::{Clock, SystemClock};

use crate::automations::{
    EventIngestRequest, LocalSandboxAdapter, ingest_event, initial_next_due_ms,
    step_outbound_delivery, tick, timeline_json,
};
use crate::{Flags, open_store};

/// Usage text for `spawn automation`, referenced by `main.rs`.
pub(crate) const USAGE: &str = "usage:
  spawn automation list [--mission N] [--json]
  spawn automation create --mission N --name <name> --brief <text> (--cron <expr> | --every <secs> | --event-source <src> --event-type <type> | --long-running --max-rounds N --max-spend-usd <usd> --max-wall-secs <secs> [--check-every <secs>]) [--tz <iana>] [--misfire skip|catch_up_once] [--delivery <location>] [--outbound-channel <ch> --outbound-recipient <r>] [--paid-max-usd <usd> --paid-grant <id>] [--outbound-grant <id>] [--now-ms <ms>] [--json]
  spawn automation pause|resume|cancel|revoke-auth --id N [--reason <text>] [--json]
  spawn automation event --source <src> --event-id <id> --event-type <type> [--summary <text>] [--paid-usd <usd>] [--now-ms <ms>] [--json]
  spawn automation tick [--now-ms <ms>] [--json]
  spawn automation deliver --run-id N [--now-ms <ms>] [--json]
  spawn automation timeline [--mission N] [--id N] [--limit N] [--json]";

pub(crate) fn command(args: &[String]) -> Result<i32, String> {
    let Some(verb) = args.first().map(String::as_str) else {
        return Err(USAGE.to_string());
    };
    let rest = &args[1..];
    match verb {
        "list" => cmd_list(rest),
        "create" => cmd_create(rest),
        "pause" | "resume" | "cancel" | "revoke-auth" => cmd_lifecycle(verb, rest),
        "event" => cmd_event(rest),
        "tick" => cmd_tick(rest),
        "deliver" => cmd_deliver(rest),
        "timeline" => cmd_timeline(rest),
        other => Err(format!("unknown automation verb '{other}'\n{USAGE}")),
    }
}

fn now_ms() -> i64 {
    SystemClock.now().0
}

fn cmd_list(args: &[String]) -> Result<i32, String> {
    let flags = Flags::parse_with_switches(args, &["json"])?;
    let mission_id = parse_opt_i64(flags.get("mission").as_deref(), "--mission")?;
    let store = open_store()?;
    let rows = store
        .list_automations(mission_id)
        .map_err(|error| error.to_string())?;
    print_json(&json!({ "automations": rows }))
}

fn cmd_create(args: &[String]) -> Result<i32, String> {
    let flags = Flags::parse_with_switches(args, &["long-running", "json"])?;
    let mission_id = parse_req_i64(flags.get("mission").as_deref(), "--mission")?;
    let name = flags.required("name")?;
    let brief = flags.required("brief")?;
    let timezone = flags.get("tz").unwrap_or_else(|| "UTC".to_string());
    let misfire_raw = flags.get("misfire").unwrap_or_else(|| "skip".to_string());
    let misfire = MisfirePolicy::parse(&misfire_raw)?;
    let now = parse_opt_i64(flags.get("now-ms").as_deref(), "--now-ms")?.unwrap_or_else(now_ms);

    let (trigger_spec, long_run_limits) = build_trigger_spec(&flags, &timezone, misfire, now)?;
    let delivery_target = build_delivery_target(&flags)?;
    let paid_auth = build_paid_auth(&flags)?;
    let outbound_auth = build_outbound_auth(&flags, &delivery_target)?;

    trigger_spec.validate(None)?;
    delivery_target.validate()?;
    paid_auth.validate()?;
    outbound_auth.validate()?;

    let next_due = initial_next_due_ms(&trigger_spec, now)?;
    let payload = json!({
        "mission_id": mission_id,
        "name": name,
        "brief": brief,
        "trigger_kind": trigger_spec.kind_str(),
        "trigger_spec": trigger_spec,
        "timezone": timezone,
        "misfire_policy": misfire.as_str(),
        "delivery_target": delivery_target,
        "paid_auth": paid_auth,
        "outbound_auth": outbound_auth,
        "long_run_limits": long_run_limits,
        "started_at_ms": now,
        "last_slot_ms": now,
        "next_due_ms": next_due,
    });
    let store = open_store()?;
    let created = store
        .human_automation("create", &payload)
        .map_err(|error| error.to_string())?;
    print_json(&created)
}

fn cmd_lifecycle(verb: &str, args: &[String]) -> Result<i32, String> {
    let flags = Flags::parse_with_switches(args, &["json"])?;
    let id = parse_req_i64(flags.get("id").as_deref(), "--id")?;
    let op = if verb == "revoke-auth" {
        "revoke_auth"
    } else {
        verb
    };
    let payload = json!({
        "id": id,
        "reason": flags.get("reason"),
    });
    let store = open_store()?;
    let res = store
        .human_automation(op, &payload)
        .map_err(|error| error.to_string())?;
    print_json(&res)
}

fn cmd_event(args: &[String]) -> Result<i32, String> {
    let flags = Flags::parse_with_switches(args, &["json"])?;
    let source = flags.required("source")?;
    let event_id = flags.required("event-id")?;
    let event_type = flags.required("event-type")?;
    let summary = flags.get("summary").unwrap_or_default();
    let estimated_paid_usd_micros = flags
        .get("paid-usd")
        .as_deref()
        .map(parse_usd_micros)
        .transpose()?;
    let now = parse_opt_i64(flags.get("now-ms").as_deref(), "--now-ms")?.unwrap_or_else(now_ms);
    let store = open_store()?;
    let results = ingest_event(
        &store,
        &EventIngestRequest {
            source,
            event_id,
            event_type,
            summary,
            estimated_paid_usd_micros,
            now_ms: now,
        },
    )?;
    print_json(&json!({ "results": results }))
}

fn cmd_tick(args: &[String]) -> Result<i32, String> {
    let flags = Flags::parse_with_switches(args, &["json"])?;
    let now = parse_opt_i64(flags.get("now-ms").as_deref(), "--now-ms")?.unwrap_or_else(now_ms);
    let store = open_store()?;
    let (lines, next_due_ms) = tick(&store, now)?;
    print_json(&json!({
        "now_ms": now,
        "lines": lines,
        "next_due_ms": next_due_ms,
    }))
}

fn cmd_deliver(args: &[String]) -> Result<i32, String> {
    let flags = Flags::parse_with_switches(args, &["json"])?;
    let run_id = parse_req_i64(flags.get("run-id").as_deref(), "--run-id")?;
    let now = parse_opt_i64(flags.get("now-ms").as_deref(), "--now-ms")?.unwrap_or_else(now_ms);
    let store = open_store()?;
    let runs = store
        .list_automation_runs(None, None, 2000)
        .map_err(|error| error.to_string())?;
    let run = runs
        .into_iter()
        .find(|r| r.id == run_id)
        .ok_or_else(|| format!("automation run {run_id} not found"))?;
    let autos = store
        .list_automations(Some(run.mission_id))
        .map_err(|error| error.to_string())?;
    let auto = autos
        .into_iter()
        .find(|a| a.id == run.automation_id)
        .ok_or_else(|| format!("automation {} not found", run.automation_id))?;
    let mut adapter = LocalSandboxAdapter::new();
    let next_state = step_outbound_delivery(&store, &auto, &run, &mut adapter, now)?;
    print_json(&json!({ "run_id": run_id, "outbound_state": next_state }))
}

fn cmd_timeline(args: &[String]) -> Result<i32, String> {
    let flags = Flags::parse_with_switches(args, &["json"])?;
    let mission_id = parse_opt_i64(flags.get("mission").as_deref(), "--mission")?;
    let automation_id = parse_opt_i64(flags.get("id").as_deref(), "--id")?;
    let limit = parse_opt_i64(flags.get("limit").as_deref(), "--limit")?.unwrap_or(200);
    let store = open_store()?;
    let payload = timeline_json(&store, automation_id, mission_id, limit)?;
    print_json(&payload)
}

fn build_trigger_spec(
    flags: &Flags,
    timezone: &str,
    misfire: MisfirePolicy,
    now: i64,
) -> Result<(TriggerSpec, Option<LongRunLimits>), String> {
    if let Some(cron) = flags.get("cron") {
        return Ok((
            TriggerSpec::Schedule {
                cron,
                timezone: timezone.to_string(),
                misfire,
            },
            None,
        ));
    }
    if let Some(every_raw) = flags.get("every") {
        let every_secs: u64 = every_raw
            .parse()
            .map_err(|_| format!("invalid --every '{every_raw}'"))?;
        return Ok((
            TriggerSpec::Interval {
                every_secs,
                anchor_ms: now,
                misfire,
            },
            None,
        ));
    }
    if let Some(source) = flags.get("event-source") {
        let event_type = flags.required("event-type")?;
        return Ok((TriggerSpec::Event { source, event_type }, None));
    }
    if flags.switch("long-running") {
        let max_rounds: u32 = flags
            .required("max-rounds")?
            .parse()
            .map_err(|_| "invalid --max-rounds".to_string())?;
        let spend_raw = flags.required("max-spend-usd")?;
        let max_spend_usd_micros = parse_usd_micros(&spend_raw)?;
        let wall_secs = parse_req_i64(flags.get("max-wall-secs").as_deref(), "--max-wall-secs")?;
        let check_secs =
            parse_opt_i64(flags.get("check-every").as_deref(), "--check-every")?.unwrap_or(300);
        let limits = LongRunLimits {
            max_rounds,
            max_spend_usd_micros,
            max_wall_clock_ms: wall_secs.saturating_mul(1_000),
            progress_check_every_ms: check_secs.saturating_mul(1_000),
        };
        return Ok((
            TriggerSpec::LongRunning {
                limits: limits.clone(),
            },
            Some(limits),
        ));
    }
    Err("specify one of --cron, --every, --event-source, or --long-running".to_string())
}

fn build_delivery_target(flags: &Flags) -> Result<DeliveryTarget, String> {
    if let Some(channel) = flags.get("outbound-channel") {
        let recipient = flags.required("outbound-recipient")?;
        return Ok(DeliveryTarget::OutboundChannel { channel, recipient });
    }
    Ok(DeliveryTarget::MissionReport {
        location: flags
            .get("delivery")
            .unwrap_or_else(|| "deliverables".to_string()),
    })
}

fn build_paid_auth(flags: &Flags) -> Result<PaidUsageAuth, String> {
    match (flags.get("paid-max-usd"), flags.get("paid-grant")) {
        (None, None) => Ok(PaidUsageAuth::SubscriptionOnly {}),
        (Some(usd), Some(grant_id)) => Ok(PaidUsageAuth::Authorized {
            max_usd_micros: parse_usd_micros(&usd)?,
            grant_id,
            expires_at_ms: None,
        }),
        _ => Err("--paid-max-usd and --paid-grant must be provided together".to_string()),
    }
}

fn build_outbound_auth(flags: &Flags, target: &DeliveryTarget) -> Result<OutboundAuth, String> {
    let Some(grant_id) = flags.get("outbound-grant") else {
        return Ok(OutboundAuth::DraftOnly {});
    };
    let DeliveryTarget::OutboundChannel { channel, recipient } = target else {
        return Err(
            "--outbound-grant requires --outbound-channel and --outbound-recipient".to_string(),
        );
    };
    Ok(OutboundAuth::PublishAuthorized {
        channel: channel.clone(),
        allowed_recipients: vec![recipient.clone()],
        grant_id,
        expires_at_ms: None,
    })
}

fn parse_req_i64(raw: Option<&str>, flag: &str) -> Result<i64, String> {
    let value = raw.ok_or_else(|| format!("missing {flag}"))?;
    value
        .parse()
        .map_err(|_| format!("invalid {flag} '{value}'"))
}

fn parse_opt_i64(raw: Option<&str>, flag: &str) -> Result<Option<i64>, String> {
    raw.map(|v| v.parse().map_err(|_| format!("invalid {flag} '{v}'")))
        .transpose()
}

fn parse_usd_micros(raw: &str) -> Result<i64, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.starts_with('-') {
        return Err(format!("invalid USD amount '{raw}'"));
    }
    let (whole_s, frac_s) = match trimmed.split_once('.') {
        Some((w, f)) => (w, f),
        None => (trimmed, ""),
    };
    if whole_s.is_empty() || !whole_s.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!("invalid USD amount '{raw}'"));
    }
    if frac_s.len() > 6 || !frac_s.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!(
            "USD amount supports at most 6 decimal places: '{raw}'"
        ));
    }
    let whole: i64 = whole_s
        .parse()
        .map_err(|_| format!("USD amount overflow: '{raw}'"))?;
    if whole > 100_000 {
        return Err(format!("USD amount out of range: '{raw}'"));
    }
    let mut frac_micros: i64 = 0;
    let mut scale: i64 = 100_000;
    for b in frac_s.bytes() {
        frac_micros += i64::from(b - b'0') * scale;
        scale /= 10;
    }
    Ok(whole * 1_000_000 + frac_micros)
}

fn print_json(value: &Value) -> Result<i32, String> {
    let text = serde_json::to_string_pretty(value).map_err(|error| error.to_string())?;
    println!("{text}");
    Ok(0)
}

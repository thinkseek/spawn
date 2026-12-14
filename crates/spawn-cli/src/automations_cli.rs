//! `spawn automation`: CLI for schedules, event triggers, and long-running goals (Issue #740).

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
        "list" => {
            let flags = Flags::parse_with_switches(rest, &["json"])?;
            let mid = opt_i64(&flags, "mission")?;
            let rows = open_store()?
                .list_automations(mid)
                .map_err(|e| e.to_string())?;
            print_json(&json!({ "automations": rows }))
        }
        "create" => cmd_create(rest),
        "pause" | "resume" | "cancel" | "revoke-auth" => {
            let flags = Flags::parse_with_switches(rest, &["json"])?;
            let id = req_i64(&flags, "id")?;
            let op = if verb == "revoke-auth" {
                "revoke_auth"
            } else {
                verb
            };
            let res = open_store()?
                .human_automation(op, &json!({ "id": id, "reason": flags.get("reason") }))
                .map_err(|e| e.to_string())?;
            print_json(&res)
        }
        "event" => cmd_event(rest),
        "tick" => {
            let flags = Flags::parse_with_switches(rest, &["json"])?;
            let now = now_flag(&flags)?;
            let (lines, next_due_ms) = tick(&open_store()?, now)?;
            print_json(&json!({ "now_ms": now, "lines": lines, "next_due_ms": next_due_ms }))
        }
        "deliver" => cmd_deliver(rest),
        "timeline" => {
            let flags = Flags::parse_with_switches(rest, &["json"])?;
            let limit = opt_i64(&flags, "limit")?.unwrap_or(200);
            let payload = timeline_json(
                &open_store()?,
                opt_i64(&flags, "id")?,
                opt_i64(&flags, "mission")?,
                limit,
            )?;
            print_json(&payload)
        }
        other => Err(format!("unknown automation verb '{other}'\n{USAGE}")),
    }
}

fn now_flag(flags: &Flags) -> Result<i64, String> {
    Ok(opt_i64(flags, "now-ms")?.unwrap_or_else(|| SystemClock.now().0))
}

fn cmd_create(args: &[String]) -> Result<i32, String> {
    let flags = Flags::parse_with_switches(args, &["long-running", "json"])?;
    let mission_id = req_i64(&flags, "mission")?;
    let (name, brief) = (flags.required("name")?, flags.required("brief")?);
    let timezone = flags.get("tz").unwrap_or_else(|| "UTC".to_string());
    let misfire =
        MisfirePolicy::parse(&flags.get("misfire").unwrap_or_else(|| "skip".to_string()))?;
    let now = now_flag(&flags)?;
    let (trigger_spec, long_run_limits) = build_trigger_spec(&flags, &timezone, misfire, now)?;
    let delivery_target = match flags.get("outbound-channel") {
        Some(channel) => DeliveryTarget::OutboundChannel {
            channel,
            recipient: flags.required("outbound-recipient")?,
        },
        None => DeliveryTarget::MissionReport {
            location: flags
                .get("delivery")
                .unwrap_or_else(|| "deliverables".to_string()),
        },
    };
    let paid_auth = match (flags.get("paid-max-usd"), flags.get("paid-grant")) {
        (None, None) => PaidUsageAuth::SubscriptionOnly {},
        (Some(usd), Some(grant_id)) => PaidUsageAuth::Authorized {
            max_usd_micros: parse_usd_micros(&usd)?,
            grant_id,
            expires_at_ms: None,
        },
        _ => return Err("--paid-max-usd and --paid-grant must be provided together".to_string()),
    };
    let outbound_auth = match flags.get("outbound-grant") {
        None => OutboundAuth::DraftOnly {},
        Some(grant_id) => match &delivery_target {
            DeliveryTarget::OutboundChannel { channel, recipient } => {
                OutboundAuth::PublishAuthorized {
                    channel: channel.clone(),
                    allowed_recipients: vec![recipient.clone()],
                    grant_id,
                    expires_at_ms: None,
                }
            }
            DeliveryTarget::MissionReport { .. } => {
                return Err(
                    "--outbound-grant requires --outbound-channel and --outbound-recipient"
                        .to_string(),
                );
            }
        },
    };
    trigger_spec.validate(None)?;
    delivery_target.validate()?;
    paid_auth.validate()?;
    outbound_auth.validate()?;
    let next_due = initial_next_due_ms(&trigger_spec, now)?;
    let created = open_store()?
        .human_automation(
            "create",
            &json!({
                "mission_id": mission_id, "name": name, "brief": brief,
                "trigger_kind": trigger_spec.kind_str(), "trigger_spec": trigger_spec,
                "timezone": timezone, "misfire_policy": misfire.as_str(),
                "delivery_target": delivery_target, "paid_auth": paid_auth,
                "outbound_auth": outbound_auth, "long_run_limits": long_run_limits,
                "started_at_ms": now, "last_slot_ms": now, "next_due_ms": next_due,
            }),
        )
        .map_err(|e| e.to_string())?;
    print_json(&created)
}

fn cmd_event(args: &[String]) -> Result<i32, String> {
    let flags = Flags::parse_with_switches(args, &["json"])?;
    let results = ingest_event(
        &open_store()?,
        &EventIngestRequest {
            source: flags.required("source")?,
            event_id: flags.required("event-id")?,
            event_type: flags.required("event-type")?,
            summary: flags.get("summary").unwrap_or_default(),
            estimated_paid_usd_micros: flags
                .get("paid-usd")
                .as_deref()
                .map(parse_usd_micros)
                .transpose()?,
            now_ms: now_flag(&flags)?,
        },
    )?;
    print_json(&json!({ "results": results }))
}

fn cmd_deliver(args: &[String]) -> Result<i32, String> {
    let flags = Flags::parse_with_switches(args, &["json"])?;
    let (run_id, now) = (req_i64(&flags, "run-id")?, now_flag(&flags)?);
    let store = open_store()?;
    let run = store
        .list_automation_runs(None, None, 2000)
        .map_err(|e| e.to_string())?
        .into_iter()
        .find(|r| r.id == run_id)
        .ok_or_else(|| format!("automation run {run_id} not found"))?;
    let auto = store
        .list_automations(Some(run.mission_id))
        .map_err(|e| e.to_string())?
        .into_iter()
        .find(|a| a.id == run.automation_id)
        .ok_or_else(|| format!("automation {} not found", run.automation_id))?;
    let next_state =
        step_outbound_delivery(&store, &auto, &run, &mut LocalSandboxAdapter::new(), now)?;
    print_json(&json!({ "run_id": run_id, "outbound_state": next_state }))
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
    if let Some(raw) = flags.get("every") {
        let every_secs = raw
            .parse()
            .map_err(|_| format!("invalid --every '{raw}'"))?;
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
        return Ok((
            TriggerSpec::Event {
                source,
                event_type: flags.required("event-type")?,
            },
            None,
        ));
    }
    if flags.switch("long-running") {
        let max_rounds = flags
            .required("max-rounds")?
            .parse()
            .map_err(|_| "invalid --max-rounds".to_string())?;
        let limits = LongRunLimits {
            max_rounds,
            max_spend_usd_micros: parse_usd_micros(&flags.required("max-spend-usd")?)?,
            max_wall_clock_ms: req_i64(flags, "max-wall-secs")?.saturating_mul(1_000),
            progress_check_every_ms: opt_i64(flags, "check-every")?
                .unwrap_or(300)
                .saturating_mul(1_000),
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

fn req_i64(flags: &Flags, name: &str) -> Result<i64, String> {
    let val = flags.get(name).ok_or_else(|| format!("missing --{name}"))?;
    val.parse().map_err(|_| format!("invalid --{name} '{val}'"))
}

fn opt_i64(flags: &Flags, name: &str) -> Result<Option<i64>, String> {
    flags
        .get(name)
        .map(|v| v.parse().map_err(|_| format!("invalid --{name} '{v}'")))
        .transpose()
}

fn parse_usd_micros(raw: &str) -> Result<i64, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.starts_with('-') {
        return Err(format!("invalid USD amount '{raw}'"));
    }
    let (whole_s, frac_s) = trimmed.split_once('.').unwrap_or((trimmed, ""));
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
    let (mut frac_micros, mut scale) = (0_i64, 100_000_i64);
    for b in frac_s.bytes() {
        frac_micros += i64::from(b - b'0') * scale;
        scale /= 10;
    }
    Ok(whole * 1_000_000 + frac_micros)
}

fn print_json(value: &Value) -> Result<i32, String> {
    println!(
        "{}",
        serde_json::to_string_pretty(value).map_err(|e| e.to_string())?
    );
    Ok(0)
}

//! `spawn ops patrol [--snapshot-only]`: host snapshot & debounced ops wake.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};
use spawn_core::command::{CommandAction, Submission};
use spawn_core::grading::friction_analyst::{FrictionAnalystConfig, plan_patrol_friction_wakes};
use spawn_core::grading::{FrictionBucket, FrictionBucketTotal, FrictionSummary};
use spawn_core::id::{AgentId, IdempotencyKey, Principal, SessionId};
use spawn_core::port::CommandQueue;
use spawn_core::redact::redact;
use spawn_postgres::{PostgresStore, RemoteJobKind, RemoteJobState, TaskFriction};

use crate::alerts::time_text;
use crate::config::{env_value, open_store};
use crate::disk::{gib, statvfs};

use super::{atomic_write, cmd_out, env_path, home, ls, nm};

const UNITS: &str =
    "spawn-loop spawn-integrate spawn-node spawn-model-relay spawn-jev-relay spawn-hc";

#[derive(Debug, Clone)]
pub(super) struct RunawayProc {
    pub(super) pct: f64,
    pub(super) pid: u32,
    pub(super) flags: String,
    pub(super) comm: String,
}

#[derive(Debug, Clone)]
pub(super) struct HostLoad {
    pub(super) load: [f64; 3],
    pub(super) cores: usize,
    pub(super) mem_avail_gib: f64,
    pub(super) suspects: Vec<RunawayProc>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ResidentState {
    Offline,
    Working,
    Idle,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum WakeDecision {
    Wake(&'static str),
    Skip(&'static str),
}

fn env_or(a: &str, b: &str, def: &str) -> String {
    env_value(a)
        .or_else(|| env_value(b))
        .unwrap_or_else(|| def.into())
}

fn env_i64(a: &str, b: &str, def: i64) -> i64 {
    env_value(a)
        .or_else(|| env_value(b))
        .and_then(|v| v.parse().ok())
        .unwrap_or(def)
}

pub(super) fn decide_wake(
    now: i64,
    last: i64,
    fps: (&str, &str),
    has_alerts: bool,
    timing: (i64, i64, i64),
    res: ResidentState,
    confirmed: bool,
) -> WakeDecision {
    let ((lfp, fp), (cd, per, retry)) = (fps, timing);
    match res {
        ResidentState::Offline => WakeDecision::Skip("offline"),
        ResidentState::Working => WakeDecision::Skip("working"),
        ResidentState::Idle if retry > now => WakeDecision::Skip("retry_after"),
        ResidentState::Idle if has_alerts && (fp != lfp || (!confirmed && now - last >= cd)) => {
            WakeDecision::Wake("anomaly")
        }
        ResidentState::Idle if !confirmed && now - last >= per => WakeDecision::Wake("periodic"),
        ResidentState::Idle => WakeDecision::Skip("debounced"),
    }
}

fn parse_proc(dir: &Path, up: f64, tck: f64) -> Option<RunawayProc> {
    let pid: u32 = nm(dir).parse().ok()?;
    let raw = fs::read_to_string(dir.join("stat")).ok()?;
    let cols: Vec<_> = raw.rsplit_once(')')?.1.split_whitespace().collect();
    let pf = |idx: usize| cols.get(idx)?.parse::<f64>().ok();
    let alive = up - pf(19)? / tck;
    let pct = if alive >= 1800.0 {
        100.0 * (pf(11)? + pf(12)?) / tck / alive
    } else {
        0.0
    };
    if pct < 90.0 {
        return None;
    }
    let comm: String = fs::read_to_string(dir.join("comm"))
        .unwrap_or_default()
        .trim()
        .into();
    let cwd = fs::read_link(dir.join("cwd"));
    let del = cwd.is_ok_and(|p| p.to_string_lossy().ends_with(" (deleted)"));
    let flags = match (cols.get(1) == Some(&"1"), del) {
        (true, true) => "orphan,cwd-deleted",
        (true, false) => "orphan",
        (false, true) => "cwd-deleted",
        _ => "-",
    };
    Some(RunawayProc {
        pct,
        pid,
        flags: flags.into(),
        comm,
    })
}

#[allow(clippy::cast_precision_loss)]
pub(super) fn read_host_load(root: &Path) -> Option<HostLoad> {
    let la = fs::read_to_string(root.join("loadavg")).ok()?;
    let mut lv = la.split_whitespace().filter_map(|s| s.parse::<f64>().ok());
    let load = [lv.next()?, lv.next()?, lv.next()?];
    let up_s = fs::read_to_string(root.join("uptime")).ok()?;
    let up: f64 = up_s.split_whitespace().next()?.parse().ok()?;
    let cores = std::thread::available_parallelism().map_or(0, std::num::NonZeroUsize::get);
    let tck = rustix::param::clock_ticks_per_second().max(1) as f64;
    let mem_s = fs::read_to_string(root.join("meminfo")).unwrap_or_default();
    let mut mem_avail_gib = 0.0;
    for l in mem_s.lines() {
        let Some(rest) = l.strip_prefix("MemAvailable:") else {
            continue;
        };
        if let Some(kb) = rest
            .split_whitespace()
            .next()
            .and_then(|v| v.parse::<f64>().ok())
        {
            mem_avail_gib = kb / 1_048_576.0;
        }
    }
    let mut suspects: Vec<_> = ls(root)
        .iter()
        .filter_map(|d| parse_proc(d, up, tck))
        .collect();
    suspects.sort_by(|a, b| b.pct.total_cmp(&a.pct));
    suspects.truncate(8);
    Some(HostLoad {
        load,
        cores,
        mem_avail_gib,
        suspects,
    })
}

fn db_summary(
    st: &PostgresStore,
    ops_s: &str,
    now_ms: i64,
) -> (String, Vec<String>, ResidentState) {
    let (mut out, cut, mut keys) = (String::new(), now_ms.saturating_sub(3_600_000), Vec::new());
    for kind in [RemoteJobKind::Gate, RemoteJobKind::Agent] {
        for job in st.remote_jobs_recent(kind, 10).unwrap_or_default() {
            let st_ = job.state();
            let act = matches!(
                st_,
                RemoteJobState::Queued | RemoteJobState::Leased | RemoteJobState::ResultPending
            );
            let ts = job
                .completion()
                .map_or(job.enqueued_at_ms, |c| c.finished_at_ms);
            if act || ts > cut {
                let _ = writeln!(out, "{}|{:?}|{st_:?}", job.job_id, job.kind);
            }
        }
    }
    let _ = writeln!(out, "== alerts ==");
    if let Ok(Value::Array(rows)) = crate::alerts::active_window(st, None) {
        for it in rows {
            if it["state"].as_str() != Some("open") {
                continue;
            }
            let kind = it["kind"].as_str().unwrap_or("alert");
            let subj = it["subject"].as_str().unwrap_or("");
            let key = it["key"]
                .as_str()
                .map_or_else(|| format!("{kind}:{subj}"), str::to_string);
            let _ = writeln!(
                out,
                "[{kind}] {key} | {}",
                it["text"].as_str().unwrap_or("")
            );
            if !(kind == "message_not_taken" && subj == ops_s) {
                keys.push(key);
            }
        }
    }
    let fleet = st.fleet_json().ok();
    let rows = fleet.as_ref().and_then(Value::as_array);
    let hit = rows.and_then(|arr| {
        arr.iter()
            .find(|r| r["session_id"].as_str() == Some(ops_s) && r["live"].as_bool() == Some(true))
    });
    let res = match hit {
        None => ResidentState::Offline,
        Some(r) if r["state"].as_str() == Some("WORKING") => ResidentState::Working,
        Some(_) => ResidentState::Idle,
    };
    (out, keys, res)
}

fn step_wake(
    st: &PostgresStore,
    state: &mut Map<String, Value>,
    open_k: &[String],
    res: ResidentState,
    snap: &Path,
    now: i64,
) -> (String, bool) {
    let ops_a = env_or("OPS_AGENT", "SPAWN_OPS_AGENT", "agent_resident_ops");
    let ops_s = env_or("OPS_SESSION", "SPAWN_OPS_SESSION", "session_resident_ops");
    let mut confirmed = false;
    if let Some(w) = state
        .get("wake")
        .cloned()
        .filter(|w| w["command"].as_u64().unwrap_or(0) > 0)
    {
        let cmd = w["command"].as_u64().unwrap_or(0);
        let sub = w["submitted_at"].as_i64().unwrap_or(0);
        let tail = SessionId::new(&ops_s)
            .ok()
            .and_then(|sid| st.tail_json(&sid, 200).ok());
        let evs = tail.as_ref().and_then(|t| t["events"].as_array());
        let taken = evs.and_then(|arr| {
            arr.iter().find_map(|e| {
                let ok = e["event_name"].as_str() == Some("message.taken")
                    && e["detail"]["command_id"].as_u64() == Some(cmd);
                ok.then(|| e["recorded_at_ms"].as_i64().map_or(now, |m| m / 1_000))
            })
        });
        let Some(at) = taken else {
            return (format!("wake #{cmd} pending"), false);
        };
        state.insert("last_wake".into(), json!(sub.max(now.min(at))));
        state.insert("last_fp".into(), json!(w["fp"].as_str().unwrap_or("")));
        state.remove("wake");
        confirmed = true;
    }
    let uniq: BTreeSet<_> = open_k.iter().cloned().collect();
    let fp = serde_json::to_string(&uniq).unwrap_or_else(|_| "[]".into());
    let cd = env_i64(
        "ANOMALY_COOLDOWN_SECS",
        "SPAWN_OPS_ANOMALY_COOLDOWN_SECS",
        1200,
    );
    let per = env_i64(
        "PERIODIC_INTERVAL_SECS",
        "SPAWN_OPS_PERIODIC_INTERVAL_SECS",
        1800,
    );
    let retry = state
        .get("wake_retry")
        .and_then(|w| w["retry_after_at"].as_i64())
        .unwrap_or(0);
    let lw = state.get("last_wake").and_then(Value::as_i64).unwrap_or(0);
    let lfp = state.get("last_fp").and_then(Value::as_str).unwrap_or("");
    let dec = decide_wake(
        now,
        lw,
        (lfp, &fp),
        !uniq.is_empty(),
        (cd, per, retry),
        res,
        confirmed,
    );
    let WakeDecision::Wake(why) = dec else {
        return ("debounced".into(), false);
    };
    let (n, sp_disp) = (uniq.len(), snap.display());
    let text = format!("[ops-patrol] trigger={why} open_alerts={n}. Snapshot: {sp_disp}");
    let Ok(agent_id) = AgentId::new(&ops_a) else {
        return ("bad id".into(), true);
    };
    let Ok(session_id) = SessionId::new(&ops_s) else {
        return ("bad id".into(), true);
    };
    let Ok(idempotency_key) = IdempotencyKey::new(format!("ops-patrol-{now}")) else {
        return ("bad id".into(), true);
    };
    let action = CommandAction::Input { text, tags: vec![] };
    let sub = Submission {
        agent_id,
        session_id,
        idempotency_key,
        action,
    };
    let out = match env_value("SPAWN_GATEWAY") {
        Some(_) => st.submit_via_gateway(&sub),
        None => st.submit(&Principal::new("spawn-ops-patrol").expect("p"), &sub),
    };
    match out {
        Ok(id) => {
            let val = json!({"command": id.0, "fp": fp, "submitted_at": now});
            state.insert("wake".into(), val);
            (format!("woke #{}", id.0), false)
        }
        Err(err) => {
            eprintln!("ops-patrol: {err}");
            ("submit failed".into(), true)
        }
    }
}

pub(super) fn format_friction_rsi_wake(
    wakes: &[FrictionBucketTotal],
    rows: &[TaskFriction],
    summary: &FrictionSummary,
    window_hours: u64,
) -> String {
    let tax = summary
        .tax_milli()
        .map_or_else(|| "n/a".into(), |m| format!("{}.{}%", m / 10, m % 10));
    let mut out = format!(
        "[friction-rsi] {} recurring system friction bucket(s) in last {window_hours}h \
         (tax={tax}, incidents={}, wasted={}s). Triage reproducible Spawn platform defects \
         and dispatch scoped Mission #1 repair task(s) (`--difficulty l2` for single-crate fixes):",
        wakes.len(),
        summary.incidents,
        summary.wasted_secs,
    );
    for total in wakes {
        let mut missions = BTreeSet::new();
        let mut tasks = BTreeSet::new();
        let mut samples = Vec::new();
        for row in rows.iter().filter(|r| r.incident.bucket == total.bucket) {
            if let Some(m) = row.mission_id {
                missions.insert(m);
            }
            tasks.insert(row.task_id);
            if samples.len() < 2
                && let Some(raw) = row.sample.as_deref()
            {
                let clean = redact(raw).replace(['\n', '\r'], " ");
                if !clean.is_empty() && !samples.contains(&clean) {
                    samples.push(clean);
                }
            }
        }
        let m_list: Vec<String> = missions
            .into_iter()
            .take(6)
            .map(|m| m.to_string())
            .collect();
        let t_list: Vec<String> = tasks.into_iter().take(8).map(|t| format!("#{t}")).collect();
        let _ = write!(
            out,
            "\n- {}: {} incidents across {} task(s), {}s wasted | missions=[{}] tasks=[{}]",
            total.bucket.as_str(),
            total.incidents,
            total.affected_tasks,
            total.wasted_secs,
            m_list.join(","),
            t_list.join(","),
        );
        if !samples.is_empty() {
            let _ = write!(out, " | samples=[{}]", samples.join(" ; "));
        }
        let _ = write!(out, " | hint: {}", total.bucket.remediation());
    }
    out
}

fn step_friction_rsi(st: &PostgresStore, state: &mut Map<String, Value>, now: i64) -> String {
    let interval = env_i64(
        "FRICTION_RSI_INTERVAL_SECS",
        "SPAWN_FRICTION_RSI_INTERVAL_SECS",
        900,
    );
    if interval <= 0 {
        return "disabled".into();
    }
    let last_scan = state
        .get("friction_last_scan")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    if now.saturating_sub(last_scan) < interval {
        return "debounced".into();
    }
    state.insert("friction_last_scan".into(), json!(now));
    let win_h = u64::try_from(env_i64(
        "FRICTION_RSI_WINDOW_HOURS",
        "SPAWN_FRICTION_RSI_WINDOW_HOURS",
        24,
    ))
    .unwrap_or(24)
    .clamp(1, 168);
    let cfg = FrictionAnalystConfig {
        window_hours: win_h,
        ..FrictionAnalystConfig::default()
    };
    let since_ms = now
        .saturating_mul(1_000)
        .saturating_sub(i64::try_from(win_h.saturating_mul(3_600_000)).unwrap_or(i64::MAX));
    let (Ok(rows), Ok(judged)) = (
        st.grading_frictions(since_ms),
        st.grading_judged_tasks(since_ms),
    ) else {
        return "query failed".into();
    };
    let summary = FrictionSummary::from_incidents(
        rows.iter().map(|r| (r.task_id, r.incident, r.judged)),
        judged,
        FrictionBucket::ALL.len(),
    );
    let mut last_woken: BTreeMap<String, i64> = state
        .get("friction_last_woken")
        .and_then(Value::as_object)
        .map(|m| {
            m.iter()
                .filter_map(|(k, v)| Some((k.clone(), v.as_i64()?)))
                .collect()
        })
        .unwrap_or_default();
    let wakes = plan_patrol_friction_wakes(&summary, &last_woken, now, &cfg);
    if wakes.is_empty() {
        return format!(
            "clear (incidents={} wasted={}s)",
            summary.incidents, summary.wasted_secs
        );
    }
    let text = format_friction_rsi_wake(&wakes, &rows, &summary, win_h);
    let (Ok(agent_id), Ok(session_id), Ok(idempotency_key)) = (
        AgentId::new("agent_supervisor"),
        SessionId::new("session_supervisor"),
        IdempotencyKey::new(format!("friction-rsi-{now}")),
    ) else {
        return "bad id".into();
    };
    let sub = Submission {
        agent_id,
        session_id,
        idempotency_key,
        action: CommandAction::Input { text, tags: vec![] },
    };
    let out = match env_value("SPAWN_GATEWAY") {
        Some(_) => st.submit_via_gateway(&sub),
        None => st.submit(&Principal::new("spawn-ops-patrol").expect("p"), &sub),
    };
    match out {
        Ok(id) => {
            let names: Vec<&str> = wakes.iter().map(|w| w.bucket.as_str()).collect();
            for name in &names {
                last_woken.insert((*name).to_string(), now);
            }
            state.insert("friction_last_woken".into(), json!(last_woken));
            format!("woke supervisor #{} ({})", id.0, names.join(","))
        }
        Err(err) => {
            eprintln!("ops-patrol friction-rsi: {err}");
            "submit failed".into()
        }
    }
}

pub(super) fn run(args: &[String]) -> Result<i32, String> {
    let snap_only = match args {
        [] => false,
        [a] if a == "--snapshot-only" => true,
        _ => return Ok(2),
    };
    let ops_s = env_or("OPS_SESSION", "SPAWN_OPS_SESSION", "session_resident_ops");
    let def_dir = home().join(".local/state/spawn");
    let def_s = def_dir.to_string_lossy();
    let sdir = PathBuf::from(env_or("STATE_DIR", "SPAWN_OPS_STATE_DIR", &def_s));
    let now_s = spawn_core::server_error::now_ms() / 1_000;
    let now = env_i64("OPS_PATROL_NOW_EPOCH", "SPAWN_OPS_NOW_EPOCH", now_s);
    let mut ua = vec!["--user", "is-active"];
    ua.extend(UNITS.split_whitespace());
    let (units, mut disk, mut load) = (cmd_out("systemctl", &ua), String::new(), "no /proc".into());
    for p in ["/", "/tmp"] {
        if let Ok(st) = statvfs(Path::new(p)) {
            let f = st.figures;
            let (u, a, pct) = (gib(f.used_bytes), gib(f.avail_bytes), f.used_pct());
            let _ = writeln!(disk, "{p} used={u} avail={a} ({pct}%)");
        }
    }
    let proc_dir = env_path("PROC_ROOT", PathBuf::from("/proc"));
    if let Some(l) = read_host_load(&proc_dir) {
        let ([a, b, c], cores, mem) = (l.load, l.cores, l.mem_avail_gib);
        load = format!("load {a:.2} {b:.2} {c:.2} ({cores}c) mem {mem:.1}G");
        for s in l.suspects {
            let _ = write!(load, "\n{:.0}% pid={} {} {}", s.pct, s.pid, s.flags, s.comm);
        }
    }
    let store = open_store().ok();
    let (db_txt, open_k, res) = match store.as_ref() {
        Some(st) => db_summary(st, &ops_s, now.saturating_mul(1_000)),
        None => (String::new(), vec![], ResidentState::Offline),
    };
    let sp = sdir.join("ops-patrol.state.json");
    let sn = sdir.join("ops-health-snapshot.txt");
    let raw_st = fs::read_to_string(&sp).unwrap_or_default();
    let mut state: Map<String, Value> = serde_json::from_str(&raw_st).unwrap_or_default();
    let (wake_txt, failed) = match (!snap_only, store.as_ref()) {
        (true, Some(st)) => step_wake(st, &mut state, &open_k, res, &sn, now),
        _ => ("skipped".into(), false),
    };
    let friction_txt = match (!snap_only, store.as_ref()) {
        (true, Some(st)) => step_friction_rsi(st, &mut state, now),
        _ => "skipped".into(),
    };
    let ts = time_text(now.saturating_mul(1_000));
    let body = format!(
        "utc: {ts}\n== load ==\n{load}\n== units ==\n{units}\n== disk ==\n{disk}== jobs ==\n{db_txt}== wake ==\n{wake_txt}\n== friction ==\n{friction_txt}\n"
    );
    atomic_write(&sn, &body)?;
    if !snap_only {
        let out = serde_json::to_string_pretty(&Value::Object(state)).unwrap_or_default() + "\n";
        atomic_write(&sp, &out)?;
    }
    Ok(i32::from(failed))
}

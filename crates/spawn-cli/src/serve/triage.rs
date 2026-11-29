//! Backend triage, compute resource summary & agent cadence engine
//! (`GET /api/fleet` & `GET /api/approvals`).
//!
//! Keeping classification, deduplication, noise absorption, burst coalescing,
//! compute-node aggregation, and agent cadence in Rust keeps the Web frontend
//! a thin, fast presentation layer with zero duplicated business rules.

use std::collections::{HashMap, HashSet};

use serde_json::{Value, json};

const MIB: u64 = 1024 * 1024;
const GIB: u64 = 1024 * 1024 * 1024;
const COMPUTE_DISK_WARN_BYTES: u64 = 20 * GIB;
const CADENCE_QUIET_LONG_MS: i64 = 10 * 60_000;

const NOISY_ALERT_KINDS: &[&str] = &[
    "mission_idle",
    "admission_wait",
    "backup_stale",
    "message_not_taken",
    "source_away",
    "guardrail_out_of_range",
];

const OUTAGE_ALERT_KINDS: &[&str] = &[
    "deploy_failed",
    "integrator_down",
    "judge_down",
    "node_lost",
];

const RISK_WORDS: &[&str] = &[
    "drop",
    "delete",
    "truncate",
    "destroy",
    "reset --hard",
    "force-push",
    "force push",
    "deploy",
    "publish",
    "prod-release",
    "prod release",
    "release-to-prod",
    "publish-to-prod",
    "production",
    "prod",
    "payment",
    "billing",
    "transfer",
    "secret",
    "credential",
    "password",
    "keychain",
    "rm -rf",
    "rm -r",
];

const RISK_ZH: &[&str] = &[
    "删库", "销毁", "覆盖", "重置", "生产", "发布", "上线", "扣款", "资金", "凭证", "密钥", "越权",
    "高危",
];

const ANTI_GAMING_WORDS: &[&str] = &[
    "validator_defect",
    "too-fast",
    "too fast",
    "tamper",
    "tampered",
    "tampering",
    "cheat",
    "cheating",
    "cheated",
    "assert",
    "assertion",
    "assertions",
    "skip",
    "skipped",
    "skipping",
];

const ANTI_GAMING_ZH: &[&str] = &["断言", "篡改", "作弊", "偏快"];

const ORG_WORDS: &[&str] = &[
    "org",
    "legal",
    "compliance",
    "team",
    "sign-off",
    "sign off",
    "external",
    "owner_request_waiting",
    "hold",
    "source_away",
    "third-party",
    "third party",
];

const ORG_ZH: &[&str] = &[
    "法务",
    "合规",
    "跨团队",
    "外部",
    "协商",
    "签收",
    "背书",
    "到期",
];

const STALL_WORDS: &[&str] = &[
    "halt",
    "halted",
    "stuck",
    "stall",
    "stalled",
    "deadlock",
    "loop",
    "offline",
    "outage",
    "integrator_down",
    "judge_down",
    "node_lost",
    "behind",
    "unreachable",
    "timeout",
    "expire",
    "expired",
];

const STALL_ZH: &[&str] = &[
    "停滞",
    "死循环",
    "卡死",
    "断连",
    "离线",
    "暂停",
    "阻断",
    "失败",
    "超时",
    "过期",
    "阻塞",
    "失联",
];

const SEVERE_STALL_WORDS: &[&str] = &[
    "halt", "halted", "stuck", "stall", "stalled", "down", "lost", "deadlock", "loop",
];

const SEVERE_STALL_ZH: &[&str] = &["停滞", "死循环", "卡死", "失联", "阻断"];

const TRADEOFF_WORDS: &[&str] = &[
    "conflict",
    "ambiguous",
    "ambiguity",
    "tradeoff",
    "trade-off",
    "scope",
    "choice",
    "clarify",
    "decide",
    "question",
];

const TRADEOFF_ZH: &[&str] = &[
    "冲突", "权衡", "取舍", "模糊", "范围", "选择", "决定", "确认",
];

const VERIFY_WORDS: &[&str] = &[
    "visual",
    "layout",
    "architect",
    "architecture",
    "debt",
    "gate",
];

const VERIFY_ZH: &[&str] = &["视觉", "审美", "架构", "门禁", "验收"];

fn has_ascii_word(haystack_lower: &str, needle: &str) -> bool {
    let bytes = haystack_lower.as_bytes();
    let n_len = needle.len();
    let mut start = 0;
    while let Some(offset) = haystack_lower[start..].find(needle) {
        let idx = start + offset;
        let left_ok = idx == 0 || !bytes[idx - 1].is_ascii_alphanumeric();
        let right_idx = idx + n_len;
        let right_ok = right_idx == bytes.len() || !bytes[right_idx].is_ascii_alphanumeric();
        if left_ok && right_ok {
            return true;
        }
        start = idx + 1;
    }
    false
}

fn matches_any(haystack_lower: &str, ascii_words: &[&str], zh_terms: &[&str]) -> bool {
    ascii_words
        .iter()
        .any(|word| has_ascii_word(haystack_lower, word))
        || zh_terms.iter().any(|term| haystack_lower.contains(term))
}

fn node_state_is_live(state: &str) -> bool {
    if state == "live" {
        return true;
    }
    let mut parts = state.split(',');
    let Some(base) = parts.next() else {
        return false;
    };
    if base != "active" {
        return false;
    }
    let mut drained = false;
    for flag in parts {
        if flag == "drained" {
            drained = true;
        } else if flag != "degraded" {
            return false;
        }
    }
    !drained
}

fn node_state_is_lost(state: &str) -> bool {
    state == "lost" || state.starts_with("lost,")
}

fn sum_opt(acc: &mut Option<u64>, val: Option<u64>) {
    if let Some(v) = val {
        *acc = Some(acc.unwrap_or(0).saturating_add(v));
    }
}

/// Aggregate compute-node capacity & live pressure strictly separate from primary host metrics.
pub(super) fn compute_resources_summary(
    nodes: &Value,
    primary_memory: &Value,
    primary_disk: &Value,
) -> Value {
    let rows = nodes.as_array().map(Vec::as_slice).unwrap_or(&[]);
    let nodes_total = rows.len() as u64;
    let mut nodes_online: u64 = 0;
    let mut nodes_lost = false;
    let mut schedulable_nodes: u64 = 0;

    let mut cores_total: Option<u64> = None;
    let mut mem_available_bytes: Option<u64> = None;
    let mut mem_total_bytes: Option<u64> = None;
    let mut paired_mem_avail: u128 = 0;
    let mut paired_mem_total: u128 = 0;

    let mut disk_free_bytes: Option<u64> = None;
    let mut disk_total_bytes: Option<u64> = None;
    let mut tmpfs_free_bytes: Option<u64> = None;
    let mut tmpfs_total_bytes: Option<u64> = None;
    let mut tightest_disk_free_bytes: Option<u64> = None;
    let mut tightest_disk_node: Option<String> = None;
    let mut disk_low = false;
    let mut memory_low = false;

    let mut breakdown = Vec::new();

    for node in rows {
        let state = node.get("state").and_then(Value::as_str).unwrap_or("");
        if node_state_is_lost(state) {
            nodes_lost = true;
        }
        if !node_state_is_live(state) {
            continue;
        }
        nodes_online += 1;
        if node.get("schedulable").and_then(Value::as_bool) != Some(false) {
            schedulable_nodes += 1;
        }

        let beat = node.get("heartbeat").and_then(Value::as_object);
        let name = node
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("node")
            .to_string();
        let cores = node.get("cores").and_then(Value::as_u64);
        let mem_raw_total = node.get("mem_total").and_then(Value::as_u64);
        let mem_max = node.get("mem_max").and_then(Value::as_u64);
        let mem_total = match (mem_raw_total, mem_max) {
            (Some(t), Some(m)) => Some(t.min(m)),
            (t, _) => t,
        };
        let mem_avail = beat
            .and_then(|b| b.get("mem_available"))
            .and_then(Value::as_u64)
            .or_else(|| node.get("mem_available").and_then(Value::as_u64));
        let disk_free = beat
            .and_then(|b| b.get("disk_free"))
            .and_then(Value::as_u64)
            .or_else(|| node.get("disk_free").and_then(Value::as_u64));
        let disk_total = node.get("disk_total").and_then(Value::as_u64);
        let tmpfs_free = beat
            .and_then(|b| b.get("tmpfs_free"))
            .and_then(Value::as_u64)
            .or_else(|| node.get("tmpfs_free").and_then(Value::as_u64));
        let tmpfs_total = beat
            .and_then(|b| b.get("tmpfs_total"))
            .and_then(Value::as_u64)
            .or_else(|| node.get("tmpfs_total").and_then(Value::as_u64));

        sum_opt(&mut cores_total, cores);
        sum_opt(&mut mem_available_bytes, mem_avail);
        sum_opt(&mut mem_total_bytes, mem_total);
        sum_opt(&mut disk_free_bytes, disk_free);
        sum_opt(&mut disk_total_bytes, disk_total);
        sum_opt(&mut tmpfs_free_bytes, tmpfs_free);
        sum_opt(&mut tmpfs_total_bytes, tmpfs_total);

        if let (Some(avail), Some(total)) = (mem_avail, mem_total.filter(|&t| t > 0)) {
            paired_mem_avail += u128::from(avail);
            paired_mem_total += u128::from(total);
        }
        if let Some(avail) = mem_avail {
            let warn = mem_total
                .filter(|&t| t > 0)
                .map(|t| (t / 10).clamp(128 * MIB, 4 * GIB))
                .unwrap_or(4 * GIB);
            if avail < warn {
                memory_low = true;
            }
        }
        if let Some(free) = disk_free {
            if free < COMPUTE_DISK_WARN_BYTES {
                disk_low = true;
            }
            if tightest_disk_free_bytes.is_none_or(|best| free < best) {
                tightest_disk_free_bytes = Some(free);
                tightest_disk_node = Some(name.clone());
            }
        }

        breakdown.push(json!({
            "name": name,
            "cores": cores,
            "mem_available_bytes": mem_avail,
            "mem_total_bytes": mem_total,
            "disk_free_bytes": disk_free,
            "disk_total_bytes": disk_total,
            "tmpfs_free_bytes": tmpfs_free,
            "tmpfs_total_bytes": tmpfs_total,
        }));
    }

    let mem_used_pct = if paired_mem_total > 0 {
        let used = paired_mem_total.saturating_sub(paired_mem_avail);
        let pct = ((used * 100) + (paired_mem_total / 2)) / paired_mem_total;
        Some(u64::try_from(pct.min(100)).unwrap_or(100))
    } else {
        None
    };

    let primary_memory_low = match (
        primary_memory
            .get("available_bytes")
            .and_then(Value::as_u64),
        primary_memory.get("warn_bytes").and_then(Value::as_u64),
    ) {
        (Some(avail), Some(warn)) => avail < warn,
        _ => false,
    };

    let primary_disk_low = primary_disk.as_array().is_some_and(|places| {
        places.iter().any(|place| {
            matches!(
                (
                    place.get("free_bytes").and_then(Value::as_u64),
                    place.get("warn_bytes").and_then(Value::as_u64)
                ),
                (Some(free), Some(warn)) if free < warn
            )
        })
    });

    json!({
        "nodes_total": nodes_total,
        "nodes_online": nodes_online,
        "nodes_lost": nodes_lost,
        "schedulable_nodes": schedulable_nodes,
        "cores_total": cores_total,
        "mem_available_bytes": mem_available_bytes,
        "mem_total_bytes": mem_total_bytes,
        "mem_used_pct": mem_used_pct,
        "disk_free_bytes": disk_free_bytes,
        "tightest_disk_free_bytes": tightest_disk_free_bytes,
        "tightest_disk_node": tightest_disk_node,
        "disk_total_bytes": disk_total_bytes,
        "tmpfs_free_bytes": tmpfs_free_bytes,
        "tmpfs_total_bytes": tmpfs_total_bytes,
        "disk_low": disk_low,
        "memory_low": memory_low,
        "primary_memory_low": primary_memory_low,
        "primary_disk_low": primary_disk_low,
        "breakdown": breakdown,
    })
}

/// Evaluate an agent's cadence state for Home "Working now" rows.
pub(super) fn agent_cadence(
    live: bool,
    state: &str,
    liveness_state: &str,
    silence_ms: Option<i64>,
    has_tool_or_jobs: bool,
) -> &'static str {
    if !live || (state != "WORKING" && !has_tool_or_jobs) {
        return "idle";
    }
    if liveness_state == "loop_stalled" || silence_ms.is_some_and(|ms| ms >= CADENCE_QUIET_LONG_MS)
    {
        return "quiet_long";
    }
    "flowing"
}

/// Classify an interactive Approval / live pane prompt into 5 objective human boundaries.
pub(super) fn classify_approval(item: &Value) -> (&'static str, &'static str) {
    let kind = item.get("kind").and_then(Value::as_str).unwrap_or("");
    let label = item.get("label").and_then(Value::as_str).unwrap_or("");
    let summary = item.get("summary").and_then(Value::as_str).unwrap_or("");
    let excerpt = item.get("excerpt").and_then(Value::as_str).unwrap_or("");
    let has_danger = item
        .get("options")
        .and_then(Value::as_array)
        .is_some_and(|opts| {
            opts.iter()
                .any(|o| o.get("danger").and_then(Value::as_bool) == Some(true))
        });

    let combined = format!("{kind} {label} {summary} {excerpt}").to_ascii_lowercase();
    if has_danger || matches_any(&combined, RISK_WORDS, RISK_ZH) {
        return ("risk", "interrupt");
    }
    if kind == "mission_halted" {
        return ("stall", "interrupt");
    }
    if matches_any(&combined, ANTI_GAMING_WORDS, ANTI_GAMING_ZH) {
        return ("verify", "interrupt");
    }
    if matches_any(&combined, ORG_WORDS, ORG_ZH) {
        return ("org", "inbox");
    }
    if matches_any(&combined, STALL_WORDS, STALL_ZH) {
        return ("stall", "inbox");
    }
    if kind == "choice" || matches_any(&combined, TRADEOFF_WORDS, TRADEOFF_ZH) {
        return ("tradeoff", "inbox");
    }
    if matches_any(&combined, VERIFY_WORDS, VERIFY_ZH) {
        return ("verify", "inbox");
    }
    ("tradeoff", "inbox")
}

fn classify_alert(
    kind: &str,
    key: &str,
    title: &str,
    detail: Option<&str>,
) -> (&'static str, &'static str) {
    let combined = format!("{key} {kind} {title} {}", detail.unwrap_or("")).to_ascii_lowercase();

    if matches_any(&combined, RISK_WORDS, RISK_ZH) {
        return ("risk", "interrupt");
    }
    if kind == "mission_halted" || OUTAGE_ALERT_KINDS.contains(&kind) {
        return ("stall", "interrupt");
    }
    if kind == "validator_defect"
        || matches_any(&combined, VERIFY_WORDS, VERIFY_ZH)
        || matches_any(&combined, ANTI_GAMING_WORDS, ANTI_GAMING_ZH)
    {
        let tier = if matches_any(&combined, ANTI_GAMING_WORDS, ANTI_GAMING_ZH) {
            "interrupt"
        } else {
            "inbox"
        };
        return ("verify", tier);
    }
    if kind == "owner_request_waiting"
        || kind == "source_away"
        || matches_any(&combined, ORG_WORDS, ORG_ZH)
    {
        return ("org", "inbox");
    }
    if matches!(
        kind,
        "agent_stuck" | "task_stalled" | "task_undelivered" | "controller_behind"
    ) || matches_any(&combined, STALL_WORDS, STALL_ZH)
    {
        let severe = matches_any(&combined, SEVERE_STALL_WORDS, SEVERE_STALL_ZH);
        return ("stall", if severe { "interrupt" } else { "inbox" });
    }
    ("tradeoff", "inbox")
}

fn parse_resume_mission(item: &Value) -> Option<(i64, Option<i64>)> {
    let resume = item.get("resume")?.as_object()?;
    let halt = resume.get("halt").and_then(Value::as_i64);
    let endpoint = resume.get("endpoint").and_then(Value::as_str)?;
    let rest = endpoint.strip_prefix("/api/missions/")?;
    let mission_str = rest.strip_suffix("/resume")?;
    let mission = mission_str.parse::<i64>().ok()?;
    Some((mission, halt))
}

#[derive(Clone)]
struct EntryAcc {
    id: String,
    source: &'static str,
    boundary: &'static str,
    tier: &'static str,
    title: String,
    detail: Option<String>,
    full: Option<String>,
    since_ms: Option<i64>,
    session: Option<String>,
    command: Option<String>,
    resume: Option<Value>,
    coalesced_count: u64,
    extra_details: Vec<String>,
    can_snooze: bool,
}

impl EntryAcc {
    fn to_value(&self) -> Value {
        json!({
            "id": self.id,
            "source": self.source,
            "boundary": self.boundary,
            "tier": self.tier,
            "title": self.title,
            "detail": self.detail,
            "full": self.full,
            "since_ms": self.since_ms,
            "session": self.session,
            "command": self.command,
            "resume": self.resume,
            "coalesced_count": self.coalesced_count,
            "extra_details": self.extra_details,
            "can_snooze": self.can_snooze,
        })
    }
}

fn boundary_rank(boundary: &str) -> u8 {
    match boundary {
        "risk" => 0,
        "stall" => 1,
        "verify" => 2,
        "tradeoff" => 3,
        _ => 4,
    }
}

/// Annotate interactive approvals and assemble a unified, deduplicated, noise-filtered
/// Push Triage model from `/api/approvals`, open alerts, active source holds, and
/// compute/primary resource health.
pub(super) fn build_triage(
    approvals: &mut [Value],
    alerts: &Value,
    board: &Value,
    compute: &Value,
    _primary_disk: &Value,
    _primary_memory: &Value,
) -> Value {
    let mut absorbed_count: u64 = 0;
    let mut coalesced_count: u64 = 0;
    let mut entries: Vec<EntryAcc> = Vec::new();
    let mut approval_missions = HashSet::<i64>::new();
    let mut approval_sessions = HashSet::<String>::new();

    for app in approvals.iter_mut() {
        let (boundary, tier) = classify_approval(app);
        if let Some(obj) = app.as_object_mut() {
            obj.insert("boundary".to_string(), Value::String(boundary.to_string()));
            obj.insert("tier".to_string(), Value::String(tier.to_string()));
        }

        let app_id = app.get("id").and_then(Value::as_str).unwrap_or("unknown");
        let agent_id = app.get("agent_id").and_then(Value::as_str);
        let session_id = app
            .get("session_id")
            .and_then(Value::as_str)
            .map(str::to_string);
        if let Some(ref sid) = session_id {
            approval_sessions.insert(sid.clone());
        }

        let resume_json = if let Some((mission, halt)) = parse_resume_mission(app) {
            approval_missions.insert(mission);
            halt.map(|h| json!({ "mission": mission, "halt": h }))
        } else {
            None
        };

        let label = app
            .get("label")
            .and_then(Value::as_str)
            .unwrap_or("Approval required");
        let title = match agent_id {
            Some(agent) if !agent.is_empty() => format!("{agent} · {label}"),
            _ => label.to_string(),
        };
        let summary = app
            .get("summary")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let excerpt = app
            .get("excerpt")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string);

        entries.push(EntryAcc {
            id: format!("approval:{app_id}"),
            source: "approval",
            boundary,
            tier,
            title,
            detail: summary.or_else(|| excerpt.clone()),
            full: excerpt,
            since_ms: app.get("detected_at_ms").and_then(Value::as_i64),
            session: session_id,
            command: None,
            resume: resume_json,
            coalesced_count: 1,
            extra_details: Vec::new(),
            can_snooze: boundary != "risk",
        });
    }

    let mut need_groups: HashMap<String, usize> = HashMap::new();
    let mut need_list: Vec<EntryAcc> = Vec::new();

    for alert in alerts.as_array().into_iter().flatten() {
        let state = alert.get("state").and_then(Value::as_str).unwrap_or("");
        let superseded = alert.get("superseded_by").is_some_and(|v| !v.is_null());
        if state != "open" || superseded {
            continue;
        }
        let kind = alert.get("kind").and_then(Value::as_str).unwrap_or("");
        if NOISY_ALERT_KINDS.contains(&kind) {
            absorbed_count += 1;
            continue;
        }

        let key = alert.get("key").and_then(Value::as_str).unwrap_or("");
        let subject = alert.get("subject").and_then(Value::as_str).unwrap_or("");
        let text = alert.get("text").and_then(Value::as_str).unwrap_or("");

        if kind == "mission_halted" {
            let mission_id = alert
                .get("evidence")
                .and_then(|e| e.get("mission"))
                .and_then(Value::as_i64);
            if mission_id.is_some_and(|id| approval_missions.contains(&id)) {
                absorbed_count += 1;
                continue;
            }
        }
        if kind == "agent_stuck" && !subject.is_empty() && approval_sessions.contains(subject) {
            absorbed_count += 1;
            continue;
        }

        let title = if !text.is_empty() {
            text.to_string()
        } else if !subject.is_empty() {
            format!("{kind} · {subject}")
        } else {
            kind.to_string()
        };
        let detail = if !subject.is_empty() && !text.contains(subject) {
            Some(subject.to_string())
        } else {
            None
        };
        let (boundary, tier) = classify_alert(kind, key, &title, detail.as_deref());

        let session = if subject.starts_with("session_") {
            Some(subject.to_string())
        } else {
            None
        };
        let group_key = if let Some(ref sid) = session {
            format!("{boundary}:session:{sid}")
        } else {
            format!("{boundary}:alert:{kind}:{key}")
        };
        let command = if !key.is_empty() {
            Some(format!("spawn alert judge {key} false|stale|duplicate"))
        } else {
            None
        };
        let since_ms = alert.get("fired_at_ms").and_then(Value::as_i64);

        if let Some(&idx) = need_groups.get(&group_key) {
            let existing = &mut need_list[idx];
            existing.coalesced_count += 1;
            coalesced_count += 1;
            if tier == "interrupt" {
                existing.tier = "interrupt";
            }
            if let Some(ts) = since_ms
                && existing.since_ms.is_none_or(|prev| ts < prev)
            {
                existing.since_ms = Some(ts);
            }
            if existing.command.is_none() {
                existing.command = command;
            }
            let snippet = match &detail {
                Some(d) => format!("{title}: {d}"),
                None => title,
            };
            if !existing.extra_details.contains(&snippet) {
                existing.extra_details.push(snippet);
            }
            continue;
        }

        let idx = need_list.len();
        need_groups.insert(group_key.clone(), idx);
        need_list.push(EntryAcc {
            id: format!("need:{group_key}"),
            source: "need",
            boundary,
            tier,
            title,
            detail,
            full: if text.is_empty() {
                None
            } else {
                Some(text.to_string())
            },
            since_ms,
            session,
            command,
            resume: None,
            coalesced_count: 1,
            extra_details: Vec::new(),
            can_snooze: boundary != "risk",
        });
    }

    for hold in board
        .get("holds")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let waiting = hold
            .get("waiting")
            .and_then(Value::as_array)
            .map(Vec::len)
            .unwrap_or(0);
        if waiting == 0 {
            continue;
        }
        let source = hold
            .get("source")
            .and_then(Value::as_str)
            .unwrap_or("source");
        let reason = hold.get("reason").and_then(Value::as_str).unwrap_or("");
        let title = format!("Source hold blocking {waiting} task(s) · {source}");
        entries.push(EntryAcc {
            id: format!("need:org:hold:{source}"),
            source: "need",
            boundary: "org",
            tier: "inbox",
            title,
            detail: (!reason.is_empty()).then(|| reason.to_string()),
            full: (!reason.is_empty()).then(|| reason.to_string()),
            since_ms: hold.get("held_at_ms").and_then(Value::as_i64),
            session: None,
            command: Some(format!("spawn mission hold {source} --release")),
            resume: None,
            coalesced_count: 1,
            extra_details: Vec::new(),
            can_snooze: true,
        });
    }

    let nodes_total = compute
        .get("nodes_total")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    if compute.get("disk_low").and_then(Value::as_bool) == Some(true) {
        let node = compute
            .get("tightest_disk_node")
            .and_then(Value::as_str)
            .unwrap_or("compute node");
        entries.push(EntryAcc {
            id: "need:stall:compute:disk".to_string(),
            source: "need",
            boundary: "stall",
            tier: "interrupt",
            title: format!("Compute disk space low on {node}"),
            detail: None,
            full: None,
            since_ms: None,
            session: None,
            command: None,
            resume: None,
            coalesced_count: 1,
            extra_details: Vec::new(),
            can_snooze: true,
        });
    }
    if compute.get("memory_low").and_then(Value::as_bool) == Some(true) {
        entries.push(EntryAcc {
            id: "need:stall:compute:memory".to_string(),
            source: "need",
            boundary: "stall",
            tier: "interrupt",
            title: "Compute node available memory is low".to_string(),
            detail: None,
            full: None,
            since_ms: None,
            session: None,
            command: None,
            resume: None,
            coalesced_count: 1,
            extra_details: Vec::new(),
            can_snooze: true,
        });
    }
    if compute.get("primary_disk_low").and_then(Value::as_bool) == Some(true) {
        entries.push(EntryAcc {
            id: "need:stall:primary:disk".to_string(),
            source: "need",
            boundary: "stall",
            tier: if nodes_total > 0 {
                "inbox"
            } else {
                "interrupt"
            },
            title: "Primary controller disk space is low".to_string(),
            detail: None,
            full: None,
            since_ms: None,
            session: None,
            command: None,
            resume: None,
            coalesced_count: 1,
            extra_details: Vec::new(),
            can_snooze: true,
        });
    }
    if compute.get("primary_memory_low").and_then(Value::as_bool) == Some(true) {
        entries.push(EntryAcc {
            id: "need:stall:primary:memory".to_string(),
            source: "need",
            boundary: "stall",
            tier: if nodes_total > 0 {
                "inbox"
            } else {
                "interrupt"
            },
            title: "Primary controller available memory is low".to_string(),
            detail: None,
            full: None,
            since_ms: None,
            session: None,
            command: None,
            resume: None,
            coalesced_count: 1,
            extra_details: Vec::new(),
            can_snooze: true,
        });
    }

    entries.extend(need_list);
    entries.sort_by(|left, right| {
        let lt = u8::from(left.tier != "interrupt");
        let rt = u8::from(right.tier != "interrupt");
        lt.cmp(&rt)
            .then_with(|| boundary_rank(left.boundary).cmp(&boundary_rank(right.boundary)))
            .then_with(|| {
                left.since_ms
                    .unwrap_or(i64::MAX)
                    .cmp(&right.since_ms.unwrap_or(i64::MAX))
            })
            .then_with(|| left.id.cmp(&right.id))
    });

    let mut risk: u64 = 0;
    let mut stall: u64 = 0;
    let mut verify: u64 = 0;
    let mut tradeoff: u64 = 0;
    let mut org: u64 = 0;
    let mut interrupt_count: u64 = 0;
    for entry in &entries {
        if entry.tier == "interrupt" {
            interrupt_count += 1;
        }
        match entry.boundary {
            "risk" => risk += 1,
            "stall" => stall += 1,
            "verify" => verify += 1,
            "tradeoff" => tradeoff += 1,
            _ => org += 1,
        }
    }

    let items_json: Vec<Value> = entries.iter().map(EntryAcc::to_value).collect();
    json!({
        "items": items_json,
        "total_count": entries.len(),
        "interrupt_count": interrupt_count,
        "absorbed_count": absorbed_count,
        "coalesced_count": coalesced_count,
        "by_boundary": {
            "risk": risk,
            "stall": stall,
            "verify": verify,
            "tradeoff": tradeoff,
            "org": org,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::{
        CADENCE_QUIET_LONG_MS, GIB, MIB, agent_cadence, build_triage, classify_approval,
        compute_resources_summary,
    };
    use serde_json::{Value, json};

    #[test]
    fn classify_approval_covers_five_boundaries_and_legal_signoff_is_org() {
        let risk = json!({
            "kind": "permission",
            "label": "Run shell command",
            "summary": "rm -rf target",
            "excerpt": "",
            "options": [{ "id": "1", "label": "Yes", "danger": true, "action": "allow" }],
        });
        assert_eq!(classify_approval(&risk), ("risk", "interrupt"));

        let halted = json!({
            "kind": "mission_halted",
            "label": "mission 7 is halted",
            "summary": "gate failed",
            "excerpt": "",
            "options": [],
        });
        assert_eq!(classify_approval(&halted), ("stall", "interrupt"));

        let gaming = json!({
            "kind": "attention",
            "label": "validator_defect check",
            "summary": "assertion skipped on gate",
            "excerpt": "",
            "options": [],
        });
        assert_eq!(classify_approval(&gaming), ("verify", "interrupt"));

        let legal = json!({
            "kind": "attention",
            "label": "Waiting external legal sign-off for release",
            "summary": "Cross-team legal sign-off pending",
            "excerpt": "",
            "options": [],
        });
        assert_eq!(classify_approval(&legal), ("org", "inbox"));

        let choice = json!({
            "kind": "choice",
            "label": "Pick pagination strategy",
            "summary": "Cursor vs offset tradeoff",
            "excerpt": "",
            "options": [{ "id": "1", "label": "Cursor", "danger": false, "action": "keys" }],
        });
        assert_eq!(classify_approval(&choice), ("tradeoff", "inbox"));
    }

    #[test]
    fn build_triage_absorbs_noise_dedups_and_coalesces_bursts() {
        let mut approvals = vec![
            json!({
                "id": "m7",
                "kind": "mission_halted",
                "session_id": null,
                "agent_id": null,
                "label": "mission 7 is halted",
                "summary": "gate halted",
                "excerpt": "",
                "options": [],
                "resume": { "endpoint": "/api/missions/7/resume", "halt": 91 },
                "detected_at_ms": 500,
            }),
            json!({
                "id": "s1:p1",
                "kind": "permission",
                "session_id": "session_worker_1",
                "agent_id": "worker_1",
                "label": "Delete production volume?",
                "summary": "rm -rf /var/prod",
                "excerpt": "",
                "options": [{ "id": "1", "label": "Confirm", "danger": true, "action": "allow" }],
                "detected_at_ms": 900,
            }),
        ];
        let alerts = json!([
            { "key": "idle:1", "kind": "mission_idle", "subject": "m1", "state": "open", "text": "idle", "fired_at_ms": 100 },
            { "key": "mh:7", "kind": "mission_halted", "subject": "m7", "state": "open", "evidence": { "mission": 7 }, "text": "halted", "fired_at_ms": 200 },
            { "key": "stuck:1", "kind": "agent_stuck", "subject": "session_worker_1", "state": "open", "text": "stuck", "fired_at_ms": 300 },
            { "key": "ts:1", "kind": "task_stalled", "subject": "session_worker_2", "state": "open", "text": "worker_2 stalled on build", "fired_at_ms": 400 },
            { "key": "ts:2", "kind": "task_stalled", "subject": "session_worker_2", "state": "open", "text": "worker_2 stalled again", "fired_at_ms": 450 },
        ]);
        let board = json!({
            "holds": [{ "source": "repo-main", "reason": "freeze", "held_at_ms": 350, "waiting": [12] }]
        });
        let compute = json!({ "nodes_total": 1, "disk_low": false, "memory_low": false, "primary_disk_low": false, "primary_memory_low": false });

        let out = build_triage(
            &mut approvals,
            &alerts,
            &board,
            &compute,
            &Value::Array(vec![]),
            &Value::Null,
        );

        assert_eq!(approvals[0]["boundary"], "stall");
        assert_eq!(approvals[0]["tier"], "interrupt");
        assert_eq!(approvals[1]["boundary"], "risk");
        assert_eq!(approvals[1]["tier"], "interrupt");

        assert_eq!(
            out["absorbed_count"], 3,
            "noisy + halted dedup + session dedup"
        );
        assert_eq!(
            out["coalesced_count"], 1,
            "two session_worker_2 stalls merged"
        );
        assert_eq!(out["total_count"], 4);
        assert_eq!(out["interrupt_count"], 3);
        let items = out["items"].as_array().expect("items array");
        assert_eq!(items[0]["boundary"], "risk");
        assert_eq!(items[0]["can_snooze"], false);
        assert_eq!(items[1]["id"], "need:stall:session:session_worker_2");
        assert_eq!(items[2]["id"], "approval:m7");
        let stalled = &items[1];
        assert_eq!(stalled["coalesced_count"], 2);
        assert_eq!(stalled["extra_details"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn compute_resources_summary_keeps_compute_separate_and_uses_paired_pct() {
        let nodes = json!([
            {
                "name": "n252",
                "state": "active",
                "schedulable": true,
                "cores": 192,
                "mem_total": 2000 * GIB,
                "disk_total": 3400 * GIB,
                "heartbeat": { "mem_available": 1500 * GIB, "tmpfs_free": 200 * GIB, "tmpfs_total": 256 * GIB }
            },
            {
                "name": "runner-2",
                "state": "live",
                "schedulable": true,
                "cores": 32,
                "mem_total": 128 * GIB,
                "disk_free": 300 * GIB,
                "disk_total": 500 * GIB
            },
            {
                "name": "offline",
                "state": "lost",
                "cores": 64,
                "mem_total": 512 * GIB,
                "heartbeat": { "mem_available": 400 * GIB, "disk_free": 400 * GIB }
            }
        ]);
        let primary_mem =
            json!({ "available_bytes": 64 * GIB, "total_bytes": 128 * GIB, "warn_bytes": 4 * GIB });
        let primary_disk =
            json!([{ "label": "workspace", "free_bytes": 500 * GIB, "warn_bytes": 20 * GIB }]);

        let summary = compute_resources_summary(&nodes, &primary_mem, &primary_disk);
        assert_eq!(summary["nodes_total"], 3);
        assert_eq!(summary["nodes_online"], 2);
        assert_eq!(summary["nodes_lost"], true);
        assert_eq!(summary["cores_total"], 224);
        assert_eq!(summary["mem_available_bytes"], 1500 * GIB);
        assert_eq!(summary["mem_total_bytes"], 2128 * GIB);
        assert_eq!(
            summary["mem_used_pct"], 25,
            "paired percentage ignores unpaired runner-2"
        );
        assert_eq!(summary["disk_free_bytes"], 300 * GIB);
        assert_eq!(summary["disk_total_bytes"], 3900 * GIB);
        assert_eq!(summary["tmpfs_free_bytes"], 200 * GIB);
        assert_eq!(summary["disk_low"], false);
        assert_eq!(summary["memory_low"], false);
        assert_eq!(summary["primary_disk_low"], false);
        assert_eq!(summary["primary_memory_low"], false);
        assert_eq!(summary["breakdown"].as_array().unwrap().len(), 2);

        let single = compute_resources_summary(
            &json!([]),
            &json!({ "available_bytes": 128 * MIB, "total_bytes": 64 * GIB, "warn_bytes": 4 * GIB }),
            &primary_disk,
        );
        assert_eq!(single["nodes_total"], 0);
        assert_eq!(single["mem_available_bytes"], Value::Null);
        assert_eq!(single["primary_memory_low"], true);
    }

    #[test]
    fn agent_cadence_separates_flowing_quiet_long_and_idle() {
        assert_eq!(
            agent_cadence(true, "WORKING", "active_heartbeat", Some(5_000), false),
            "flowing"
        );
        assert_eq!(
            agent_cadence(
                true,
                "WORKING",
                "quiet_working",
                Some(CADENCE_QUIET_LONG_MS + 1),
                true
            ),
            "quiet_long"
        );
        assert_eq!(
            agent_cadence(true, "WORKING", "loop_stalled", Some(1_000), false),
            "quiet_long"
        );
        assert_eq!(
            agent_cadence(true, "WAITING", "waiting_idle", Some(999_999), false),
            "idle"
        );
        assert_eq!(
            agent_cadence(false, "WORKING", "offline", Some(10), true),
            "idle"
        );
    }
}

//! Gate outcome payload construction (host faults, room/budget shortfalls, rejections, aborts).

use std::fmt::Write as _;
use std::time::Duration;

use serde_json::{Value, json};

use super::{
    BASE_DISAGREES_ALERT_AT, HOST_FAULT_ESCALATE_AT, Mission, NOTE_LOG_CHARS, ROOM_ESCALATE_AFTER,
    Task, cut, extend_json, failure_digest, git_in, git_is_ancestor, host, retained::tail,
    short_commit, spoken,
};
use crate::gate::{self, GateFailure, Shortfall};

pub(crate) const BASE_DISAGREES: &str = "base_disagrees";
pub(crate) const CANNOT_JUDGE: &str = "cannot_judge";
pub(crate) const LOAD_SENSITIVE: &str = "load_sensitive";
pub(crate) const LOAD_SENSITIVE_PARKED: &str = "load_sensitive_parked";
pub(crate) const MAIN_RED: &str = "main_red";
pub(super) const NOTE_COMMITS: usize = 40;
const NAMED_FAILURES: usize = 5;
const HEADLINE_COMMITS: usize = 5;
const HEADLINE_FAILURE_CHARS: usize = 600;

fn fault_base(
    reason: &str,
    log: &str,
    evidence: &str,
    faults: u32,
    backoff: Duration,
    escalate: bool,
) -> Value {
    json!({
        "reason": reason,
        "log": log,
        "evidence": evidence,
        "host_faults": faults,
        "backoff_ms": u64::try_from(backoff.as_millis()).unwrap_or(u64::MAX),
        "escalate": escalate,
    })
}

pub(crate) fn host_fault_fields(
    fault: &host::HostFault,
    faults: u32,
    backoff: Duration,
    log: &str,
) -> Value {
    let count = fault.failures.len();
    let evidence = if fault.crash.is_empty() {
        format!(
            "every failure check-tests.sh printed ({count}) is a connection error to the test \
             database"
        )
    } else {
        format!(
            "the test database's log shows a crash during the gate ({}), and every failure \
             check-tests.sh printed ({count}) is a database error",
            fault.crash[0]
        )
    };
    let mut fields = fault_base(
        &format!(
            "host fault: {evidence}; not a verdict on the work, judged again in {}",
            spoken(backoff)
        ),
        log,
        fault.evidence(),
        faults,
        backoff,
        faults == HOST_FAULT_ESCALATE_AT,
    );
    fields["failures"] = fault.failures_value();
    if !fault.crash.is_empty() {
        fields["crash"] = json!(fault.crash);
    }
    fields
}

pub(crate) fn base_disagrees_fields(
    scenario: &str,
    exits: [u8; 2],
    setup_s: Option<u64>,
    faults: u32,
    disagreements: u32,
    backoff: Duration,
    log: &str,
) -> Value {
    let setup = setup_s.map_or_else(String::new, |s| format!(", after a setup of {s} s"));
    let mut fields = fault_base(
        &format!(
            "host fault: the base disagrees with itself: {scenario} exited {}, then {} on the \
             base{setup}; not a verdict, judged again later",
            exits[0], exits[1]
        ),
        log,
        BASE_DISAGREES,
        faults,
        backoff,
        false,
    );
    extend_json(
        &mut fields,
        &json!({
            "scenario": scenario,
            "exits": exits,
            "base_disagrees": disagreements,
            "alert": disagreements == BASE_DISAGREES_ALERT_AT,
        }),
    );
    if let Some(seconds) = setup_s {
        fields["setup_s"] = json!(seconds);
    }
    fields
}

fn memory_limit_fault_fields(
    scope: &str,
    (memory_high, memory_max, oom_kills, memory_peak): (u64, u64, u64, Option<u64>),
    log: &str,
    faults: u32,
    backoff: Duration,
    escalate: bool,
) -> Value {
    let peak = memory_peak.map_or_else(|| "unknown".to_string(), crate::envelope::format_bytes);
    let reason = format!(
        "host fault: the gate was killed by its memory limit (MemoryMax {}, peak {peak}), \
         not a verdict, judged again later",
        crate::envelope::format_bytes(memory_max)
    );
    let mut f = fault_base(&reason, log, "memory_limit", faults, backoff, escalate);
    extend_json(
        &mut f,
        &json!({"scope": scope, "memory_high": memory_high, "memory_max": memory_max, "oom_kills": oom_kills}),
    );
    if let Some(p) = memory_peak {
        f["memory_peak"] = json!(p);
    }
    f
}

fn remote_required_fault_fields(
    reason: &str,
    log: &str,
    faults: u32,
    backoff: Duration,
    escalate: bool,
) -> Value {
    let mut f = fault_base(
        &format!(
            "host fault: {reason}; not a verdict on the work, judged again in {}",
            spoken(backoff)
        ),
        log,
        CANNOT_JUDGE,
        faults,
        backoff,
        escalate,
    );
    f["scenario"] = json!("remote-required");
    f
}

pub(crate) fn gate_host_fault_fields(
    failure: &GateFailure,
    faults: u32,
    backoff: Duration,
) -> Value {
    let escalate = faults == HOST_FAULT_ESCALATE_AT;
    if let GateFailure::MemoryLimit {
        scope,
        memory_high,
        memory_max,
        oom_kills,
        memory_peak,
        log,
    } = failure
    {
        return memory_limit_fault_fields(
            scope,
            (*memory_high, *memory_max, *oom_kills, *memory_peak),
            log,
            faults,
            backoff,
            escalate,
        );
    }
    if let GateFailure::ValidatorDefect {
        scenario,
        runs,
        reason,
        defects,
        log,
    } = failure
    {
        let mut fields = fault_base(
            &format!(
                "validator defect: {} fails on the candidate and on the base, run again now \
                 ({runs}): the scenario's, not the work's and not the host's; never a \
                 rejection; fix it or put it on the owner's `quarantined` list; not a verdict \
                 on the work, judged again in {}",
                defects.join(", "),
                spoken(backoff)
            ),
            log,
            gate::VALIDATOR_DEFECT,
            faults,
            backoff,
            escalate,
        );
        fields["validator_defects"] = json!(defects);
        fields["fact"] = json!({"scenario": scenario, "on": "candidate and base", "runs": runs, "reason": reason});
        return fields;
    }
    if let GateFailure::Aborted { reason, log } = failure
        && is_remote_required_reason(reason)
    {
        return remote_required_fault_fields(reason, log, faults, backoff, escalate);
    }
    let GateFailure::HostFault {
        scenario,
        on,
        runs,
        reason,
        tree,
        log,
    } = failure
    else {
        return aborted(failure);
    };
    let (place, evidence) = match on.as_str() {
        "base" => (
            format!("{scenario} exited {runs} on the base, before any candidate code ran"),
            "gate",
        ),
        "sandbox" => (
            format!("the gate's sandbox never started {scenario} ({reason})"),
            gate::SANDBOX_NEVER_STARTED,
        ),
        "test server" => (
            format!("the gate's own test server never started ({reason})"),
            gate::TEST_SERVER_NEVER_STARTED,
        ),
        "runner" => (format!("the gate was abandoned: {reason}"), gate::ABANDONED),
        _ => (
            format!("{scenario} failed on the candidate and on the base ({runs})"),
            "gate",
        ),
    };
    let mut fact = json!({"scenario": scenario, "on": on, "runs": runs, "reason": reason});
    if let Some(tree) = tree {
        fact["tree"] = json!(tree.as_str());
    }
    let mut fields = fault_base(
        &format!(
            "host fault: {place}; not a verdict on the work, judged again in {}",
            spoken(backoff)
        ),
        log,
        evidence,
        faults,
        backoff,
        escalate,
    );
    fields["fact"] = fact;
    fields
}

pub(crate) fn cannot_judge_fields(
    scenario: &str,
    faults: u32,
    backoff: Duration,
    log: &str,
) -> Value {
    let cause = cannot_judge_cause(scenario, log);
    let said = cause.as_deref().map_or_else(
        || "the gate's log gives no cause".to_string(),
        |cause| format!("it says: {cause}"),
    );
    let mut fields = fault_base(
        &format!(
            "host fault: this host cannot judge {scenario} ({said}); not a verdict on the work, \
             judged again in {}",
            spoken(backoff)
        ),
        log,
        CANNOT_JUDGE,
        faults,
        backoff,
        faults == HOST_FAULT_ESCALATE_AT,
    );
    fields["cause"] = json!(cause);
    fields["scenario"] = json!(scenario);
    fields
}

pub(crate) fn cannot_judge_cause(scenario: &str, log: &str) -> Option<String> {
    let stem = scenario.split('.').next().unwrap_or(scenario);
    let prefix = format!("{stem}:");
    let (mut in_block, mut in_own_block, mut by_name) = (false, None, None);
    for line in log.lines() {
        if let Some(header) = line.strip_prefix("| == ") {
            in_block = header.split([' ', ':']).any(|w| w == scenario);
            continue;
        }
        let text = line
            .strip_prefix('|')
            .or_else(|| line.strip_prefix('!'))
            .unwrap_or(line)
            .trim();
        if !(text.contains("cannot judge") || text.contains("cannot be judged"))
            || text.starts_with("stage ")
        {
            continue;
        }
        if in_block {
            in_own_block = Some(text);
        }
        if text.starts_with(&prefix) {
            by_name = Some(text);
        }
    }
    in_own_block
        .or(by_name)
        .map(|text| crate::text_util::one_line(text, 400))
}

pub(crate) fn load_sensitive_parked_fields(
    pushed: &str,
    scenarios: &[String],
    owners: &[(String, Option<String>)],
    log: &str,
) -> Value {
    let named = scenarios.join(", ");
    let fixers = owners
        .iter()
        .map(|(s, o)| match o {
            Some(owner) => format!("{s}: {owner}"),
            None => format!("{s}: no owner named (scenario-owners)"),
        })
        .collect::<Vec<_>>()
        .join("; ");
    json!({
        "reason": format!(
            "host fault: the pushed commit {} was load-sensitive twice ({named}): parked, not \
             judged again until a new commit or a person's release (spawn task release); a root \
             fix is wanted ({fixers}); not a verdict on the work",
            short_commit(pushed)
        ),
        "evidence": LOAD_SENSITIVE_PARKED,
        "scenario": scenarios.first().map_or("", String::as_str),
        "sensitive": scenarios,
        "owners": owners.iter().map(|(s, o)| json!({"scenario": s, "owner": o})).collect::<Vec<_>>(),
        "pushed": pushed,
        "parked": true,
        "escalate": true,
        "backoff_ms": 0,
        "log": log,
    })
}

pub(crate) fn short_of_room(
    mission: &Mission,
    task: i64,
    short: &Shortfall,
    log: &str,
    now_ms: i64,
) -> Value {
    let after = i64::try_from(ROOM_ESCALATE_AFTER.as_millis()).unwrap_or(i64::MAX);
    let escalate = mission.gate_room_task == Some(task)
        && !mission.gate_room_escalated
        && mission
            .gate_room_since_ms
            .is_some_and(|since| now_ms.saturating_sub(since) > after);
    let (detail, extra) = match short {
        Shortfall::Disk {
            free_kb,
            min_gb,
            tmpdir,
        } => {
            #[allow(clippy::cast_precision_loss)]
            let free_gib = *free_kb as f64 / 1_048_576.0;
            (
                format!(
                    "{free_gib:.1} GiB free in {tmpdir} (TMPDIR), under SPAWN_GATE_MIN_FREE_GB={min_gb}"
                ),
                json!({"free_kb": free_kb, "min_gb": min_gb, "tmpdir": tmpdir}),
            )
        }
        Shortfall::Memory {
            available_mb,
            min_mb,
        } => (
            format!(
                "the host's memory has {available_mb} MiB available (MemAvailable), under \
                 SPAWN_GATE_MIN_FREE_MEMORY_MB={min_mb}"
            ),
            json!({}),
        ),
        Shortfall::Database {
            server,
            probe,
            error,
        } => (
            format!("the test database ({server}) failed the probe \"{probe}\": {error}"),
            json!({ "server": server }),
        ),
        Shortfall::Slot { waited_ms, budget } => (
            format!(
                "a scenario run waited {} for a host scenario slot \
                 (SPAWN_GATE_HOST_JOBS={budget} in all, shared by every gate on this host)",
                gate::spoken_ms(*waited_ms)
            ),
            json!({}),
        ),
    };
    let mut record = json!({
        "reason": format!("no room to judge now: {detail}; not a verdict, judged again later"),
        "check": short.check(),
        "measured": short.measured(),
        "threshold": short.threshold(),
        "log": log,
        "escalate": escalate,
    });
    extend_json(&mut record, &extra);
    record
}

pub(crate) fn over_budget(budget: &Value, active_ms: i64, tool_calls: i64) -> Option<String> {
    if let Some(minutes) = budget.get("minutes").and_then(Value::as_i64)
        && active_ms > minutes.saturating_mul(60_000)
    {
        return Some(format!(
            "the task worked past its {minutes}-minute budget ({} minutes active)",
            active_ms / 60_000
        ));
    }
    if let Some(limit) = budget.get("tool_calls").and_then(Value::as_i64)
        && tool_calls > limit
    {
        return Some(format!("the task made more than {limit} tool calls"));
    }
    None
}

pub(super) fn base_only_fault(fields: &Value) -> bool {
    matches!(
        fields.get("evidence").and_then(Value::as_str),
        Some(BASE_DISAGREES | CANNOT_JUDGE | MAIN_RED | LOAD_SENSITIVE | LOAD_SENSITIVE_PARKED)
    ) || matches!(
        fields
            .get("fact")
            .and_then(|f| f.get("on"))
            .and_then(Value::as_str),
        Some("base" | "candidate and base" | "main" | "test server")
    ) || fields.get("fact").is_some_and(|f| {
        f.get("on").and_then(Value::as_str) == Some("sandbox")
            && f.get("tree").and_then(Value::as_str) != Some("candidate")
    })
}

pub(super) fn capped_host_fault(
    task: &Task,
    main: &str,
    faults: i64,
    cap: u32,
    mut fault: Value,
) -> Value {
    let log = fault
        .as_object_mut()
        .and_then(|f| f.remove("log"))
        .unwrap_or(Value::Null);
    let said = fault["reason"]
        .as_str()
        .unwrap_or_default()
        .split("; not a verdict on the work")
        .next()
        .unwrap_or_default()
        .to_string();
    json!({
        "reason": format!(
            "a host fault again: task {} has had {faults} at report revision {} on main {}, the \
             most SPAWN_GATE_HOST_FAULT_CAP allows is {cap}, so this one counts as an abort \
             ({said})",
            task.id, task.revisions, short_commit(main)
        ),
        "log": log,
        "host_fault": fault,
    })
}

pub(super) fn markers_note(pending: bool, marked: &[String]) -> Option<String> {
    if !pending && marked.is_empty() {
        return None;
    }
    let files = if marked.is_empty() {
        "the files the merge listed".to_string()
    } else {
        marked.join(", ")
    };
    Some(format!(
        "Your work still carries conflict markers from merging the source's main ({files}). \
         Resolve them first: edit the marked regions (<<<<<<< / ======= / >>>>>>>), keeping \
         both sides' intent; do not rewrite the files from memory. Then report again."
    ))
}

#[derive(Debug)]
pub(super) enum Rejection {
    Record(&'static str, Value),
    HeadFailure { failure: GateFailure, head: Value },
}

pub(super) fn on_the_head(mut extra: Value, head: &Value, main: &str, merged: &str) -> Value {
    let head_base = head["head_base"].as_str().map_or("its base", short_commit);
    let said = extra["reason"].as_str().unwrap_or_default().to_string();
    extra["reason"] = json!(format!(
        "the merge with main {} was rejected ({merged}); judging the work alone against the \
         base it was built on, {head_base}, gave no verdict: {said}",
        short_commit(main)
    ));
    extend_json(&mut extra, head);
    extra
}

fn unjudged_head(
    mut record: Value,
    named: &Value,
    head_base: &str,
    scenario: &str,
    runs: &str,
) -> Rejection {
    let short = short_commit(head_base);
    extend_json(&mut record, named);
    let note = record["note"].as_str().unwrap_or_default().to_string();
    record["note"] = json!(format!(
        "{note}\n\nThe work alone could not be judged against the base it was built on \
         ({short}): {scenario} fails there too, so the gate's rejection of the merge with main \
         stands. Fix what fails on the merge."
    ));
    record["head_verdict"] = json!("unjudged");
    record["head_reason"] = json!(format!(
        "the work alone could not be judged against the base it was built on, {short}: \
         {scenario} fails there too ({runs})"
    ));
    Rejection::Record("rejected", record)
}

fn rejection_reason(reason: &str, log: &str) -> String {
    if !reason.trim().starts_with(host::CHECK_TESTS_REGRESSION) {
        return reason.to_string();
    }
    let failures = host::check_tests_failures(log);
    if failures.is_empty() {
        return reason.to_string();
    }
    let mut named: Vec<String> = failures
        .iter()
        .take(NAMED_FAILURES)
        .map(|f| format!("check-tests.sh failed: {}", f.test))
        .collect();
    if failures.len() > NAMED_FAILURES {
        named.push(format!("and {} more", failures.len() - NAMED_FAILURES));
    }
    format!("{} ({})", named.join("; "), reason.trim())
}

pub(super) fn rejected_fields(reason: &str, log: &str) -> Value {
    let checks = host::rejected_checks(log);
    let reason = match &checks {
        Some(c)
            if c.scenario != host::CHECK_TESTS
                && !reason.trim().starts_with(host::CHECK_TESTS_REGRESSION) =>
        {
            let more = match c.count {
                0 | 1 => String::new(),
                count => format!("; and {} more", count - 1),
            };
            format!(
                "{} failed: {}{more} ({})",
                c.scenario,
                c.first,
                reason.trim()
            )
        }
        _ => rejection_reason(reason, log),
    };
    let digest = failure_digest::build(&reason, log, "rejected", None);
    let rendered_digest = digest.render();
    let mut record = json!({
        "log": log,
        "reason": reason,
        "failure_digest": digest.to_json(),
        "note": format!(
            "The gate rejected this work: {reason}.\n\nFailure Digest:\n{rendered_digest}\n\n\
             Gate output (tail):\n{}",
            tail(log, NOTE_LOG_CHARS)
        ),
    });
    if let Some(c) = checks {
        record["failed"] = json!({"scenario": c.scenario, "first": c.first, "count": c.count});
    }
    record
}

fn head_base(mirror_path: &str, main: &str, head: &str) -> Option<String> {
    if git_is_ancestor(mirror_path, main, head) {
        return None;
    }
    git_in(mirror_path, &["merge-base", head, main])
        .ok()
        .filter(|b| !b.is_empty())
}

fn main_commits(
    mirror_path: &str,
    head_base: &str,
    main: &str,
) -> Result<Vec<(String, String)>, String> {
    let listing = git_in(
        mirror_path,
        &[
            "log",
            "--first-parent",
            "--reverse",
            "--format=%H %s",
            &format!("{head_base}..{main}"),
        ],
    )?;
    Ok(listing
        .lines()
        .filter_map(|line| {
            let (hash, subject) = line.split_once(' ').unwrap_or((line, ""));
            (!hash.is_empty()).then(|| (hash.to_string(), subject.to_string()))
        })
        .collect())
}

fn failure_lines(log: &str) -> String {
    let lines: Vec<&str> = log
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('{'))
        .collect();
    let failing: Vec<&str> = lines
        .iter()
        .copied()
        .filter(|l| {
            let lower = l.to_ascii_lowercase();
            lower.contains("error") || lower.contains("fail") || lower.contains("panicked")
        })
        .take(3)
        .collect();
    let quoted = if failing.is_empty() {
        lines.last().copied().unwrap_or_default().to_string()
    } else {
        failing.join(" / ")
    };
    cut(&quoted, HEADLINE_FAILURE_CHARS).to_string()
}

pub(super) fn incompatible_note(
    reason: &str,
    log: &str,
    head_base: &str,
    main: &str,
    commits: &[(String, String)],
) -> String {
    let short = |hash: &str| hash.chars().take(12).collect::<String>();
    let mut named: Vec<String> = commits
        .iter()
        .take(HEADLINE_COMMITS)
        .map(|(h, _)| short(h))
        .collect();
    if commits.len() > HEADLINE_COMMITS {
        named.push(format!("{} more", commits.len() - HEADLINE_COMMITS));
    }
    let failure = failure_lines(log);
    let mut note = format!(
        "Main moved under this work: it passes the gate on its own base {} but not merged with \
         main {}, which took in {} since: {reason}{}",
        short(head_base),
        short(main),
        if named.is_empty() {
            "nothing".to_string()
        } else {
            named.join(", ")
        },
        if failure.is_empty() {
            String::new()
        } else {
            format!(": {failure}")
        },
    );
    note.push_str(
        "\n\nThe merge was clean as text; what main's commits changed breaks it. Main's \
         commits since your work's base, oldest first (adapt the work to them):\n",
    );
    for (hash, subject) in commits.iter().take(NOTE_COMMITS) {
        let _ = writeln!(note, "- {} {subject}", short(hash));
    }
    if commits.len() > NOTE_COMMITS {
        let _ = writeln!(
            note,
            "- and {} more (`git log --first-parent {}..{}`)",
            commits.len() - NOTE_COMMITS,
            short(head_base),
            short(main)
        );
    }
    let digest = failure_digest::build(reason, log, "incompatible", None).render();
    let _ = write!(
        note,
        "\nMain is merged into your workspace with this revision. Adapt the work to those \
         commits (the digest and gate output below name what fails), check it, then report \
         again. This is not counted as a rejection of your work.\n\nFailure Digest:\n{digest}\n\n\
         Gate output on the merge (tail):\n{}",
        tail(log, NOTE_LOG_CHARS)
    );
    note
}

fn diff_paths(mirror_path: &str, from: &str, to: &str) -> Option<Vec<String>> {
    let out = git_in(
        mirror_path,
        &[
            "diff",
            "--name-only",
            "--no-renames",
            &format!("{from}..{to}"),
        ],
    )
    .ok()?;
    Some(
        out.lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(str::to_string)
            .collect(),
    )
}

fn normalize_failure_path(raw: &str) -> Option<String> {
    let mut path = raw.trim();
    if let Some((head, tail)) = path.rsplit_once(':')
        && !tail.is_empty()
        && tail.bytes().all(|b| b.is_ascii_digit())
    {
        path = head;
    }
    if let Some((head, tail)) = path.rsplit_once(':')
        && !tail.is_empty()
        && tail.bytes().all(|b| b.is_ascii_digit())
    {
        path = head;
    }
    let path = path.strip_prefix("./").unwrap_or(path);
    if path.is_empty()
        || path.starts_with('/')
        || path.bytes().any(|b| b < 0x20 || b == 0x7f || b == b'\\')
        || path
            .split('/')
            .any(|seg| seg.is_empty() || seg == "." || seg == "..")
    {
        return None;
    }
    Some(path.to_string())
}

fn path_in_set(file_loc: &str, set: &std::collections::HashSet<&str>) -> bool {
    if set.contains(file_loc) {
        return true;
    }
    if file_loc.starts_with("src/") || file_loc.starts_with("test/") {
        let web_rel = format!("web/{file_loc}");
        return set.contains(web_rel.as_str());
    }
    false
}

fn test_symbol_matches_path(symbol: &str, path: &str) -> bool {
    if !std::path::Path::new(path)
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("rs"))
    {
        return false;
    }
    let segs: Vec<&str> = symbol.split("::").filter(|s| !s.is_empty()).collect();
    if segs.len() < 2 {
        return false;
    }
    let mod_segs = &segs[..segs.len() - 1];
    let joined = mod_segs.join("/");
    let candidates = [
        format!("/{joined}.rs"),
        format!("/{joined}/mod.rs"),
        format!("/{joined}/tests.rs"),
    ];
    if candidates.iter().any(|suffix| path.ends_with(suffix)) {
        return true;
    }
    if mod_segs.last() == Some(&"tests") && mod_segs.len() >= 2 {
        let parent = mod_segs[..mod_segs.len() - 1].join("/");
        return [
            format!("/{parent}.rs"),
            format!("/{parent}/mod.rs"),
            format!("/{parent}/tests.rs"),
        ]
        .iter()
        .any(|suffix| path.ends_with(suffix));
    }
    false
}

/// Returns a concise skip reason when every parsed failure in the merged-tree
/// gate output is strictly localized to files/tests modified by the candidate
/// diff (`head_base..head`) and untouched by `main` (`head_base..main`).
/// Fails closed (`None`) on any ambiguity, unparsed tail, blackbox failure,
/// merge conflict, empty candidate diff, or overlap with `main`'s touched files.
pub(super) fn is_candidate_local_failure(
    candidate_paths: &[String],
    main_paths: &[String],
    reason: &str,
    log: &str,
) -> Option<String> {
    if candidate_paths.is_empty() {
        return None;
    }
    let (items, fallback_tail) = failure_digest::all_items(reason, log, "rejected");
    if items.is_empty() || !fallback_tail.is_empty() {
        return None;
    }
    let cand_set: std::collections::HashSet<&str> =
        candidate_paths.iter().map(String::as_str).collect();
    let main_set: std::collections::HashSet<&str> = main_paths.iter().map(String::as_str).collect();

    let mut located_tests: std::collections::HashMap<&str, Vec<String>> =
        std::collections::HashMap::new();
    for item in &items {
        if item.kind == failure_digest::ItemKind::TestFailure
            && let (Some(sym), Some(loc)) = (item.symbol.as_deref(), item.location.as_deref())
        {
            let norm = normalize_failure_path(loc)?;
            located_tests.entry(sym).or_default().push(norm);
        }
    }

    let mut matched_files: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    for item in &items {
        match item.kind {
            failure_digest::ItemKind::MergeConflict | failure_digest::ItemKind::CheckFailure => {
                return None;
            }
            failure_digest::ItemKind::FmtDrift
            | failure_digest::ItemKind::ClippyLint
            | failure_digest::ItemKind::RustError
            | failure_digest::ItemKind::TypeScriptError => {
                let norm = normalize_failure_path(item.location.as_deref()?)?;
                if !path_in_set(&norm, &cand_set) || path_in_set(&norm, &main_set) {
                    return None;
                }
                matched_files.insert(norm);
            }
            failure_digest::ItemKind::TestFailure => {
                if let Some(loc) = item.location.as_deref() {
                    let norm = normalize_failure_path(loc)?;
                    if !path_in_set(&norm, &cand_set) || path_in_set(&norm, &main_set) {
                        return None;
                    }
                    matched_files.insert(norm);
                } else {
                    let sym = item.symbol.as_deref()?;
                    if let Some(locs) = located_tests.get(sym) {
                        for norm in locs {
                            if !path_in_set(norm, &cand_set) || path_in_set(norm, &main_set) {
                                return None;
                            }
                            matched_files.insert(norm.clone());
                        }
                    } else {
                        if main_paths.iter().any(|p| test_symbol_matches_path(sym, p)) {
                            return None;
                        }
                        let mut matches = candidate_paths
                            .iter()
                            .filter(|p| test_symbol_matches_path(sym, p));
                        let first = matches.next()?;
                        if matches.next().is_some() {
                            return None;
                        }
                        matched_files.insert(first.clone());
                    }
                }
            }
        }
    }
    if matched_files.is_empty() {
        return None;
    }
    let files: Vec<&str> = matched_files.iter().map(String::as_str).take(4).collect();
    let more = matched_files.len().saturating_sub(files.len());
    let suffix = if more > 0 {
        format!(" (+{more} more)")
    } else {
        String::new()
    };
    Some(format!(
        "all {} failure(s) localized to candidate-only diff: {}{suffix}",
        items.len(),
        files.join(", ")
    ))
}

fn candidate_local_skip_reason(
    mirror_path: &str,
    head_base: &str,
    main: &str,
    head: &str,
    merged: &gate::Verdict,
) -> Option<String> {
    let candidate_paths = diff_paths(mirror_path, head_base, head)?;
    let main_paths = diff_paths(mirror_path, head_base, main)?;
    is_candidate_local_failure(
        &candidate_paths,
        &main_paths,
        &merged.reason,
        &merged.output,
    )
}

pub(super) fn rejection(
    mirror_path: &str,
    main: &str,
    candidate: &str,
    head: &str,
    merged: &gate::Verdict,
    run_gate: &dyn Fn(&str, &str) -> Result<gate::Verdict, GateFailure>,
) -> Result<Rejection, String> {
    let mut fields = rejected_fields(&merged.reason, &merged.output);
    fields["stage_progress"] = json!(merged.stage_progress);
    let Some(head_base) = head_base(mirror_path, main, head) else {
        return Ok(Rejection::Record("rejected", fields));
    };
    let named = json!({"candidate": candidate, "head": head, "head_base": head_base});
    if let Some(skip_reason) =
        candidate_local_skip_reason(mirror_path, &head_base, main, head, merged)
    {
        extend_json(&mut fields, &named);
        extend_json(
            &mut fields,
            &json!({
                "head_verdict": "skipped_candidate_local",
                "head_skip_reason": skip_reason,
            }),
        );
        return Ok(Rejection::Record("rejected", fields));
    }
    Ok(match run_gate(&head_base, head) {
        Ok(alone) if alone.accepted => {
            let commits = main_commits(mirror_path, &head_base, main)?;
            let note =
                incompatible_note(&merged.reason, &merged.output, &head_base, main, &commits);
            let hashes: Vec<&str> = commits.iter().map(|(h, _)| h.as_str()).collect();
            let mut rec = named;
            extend_json(
                &mut rec,
                &json!({"head_verdict": "accepted", "main_commits": hashes,
                        "reason": merged.reason, "log": merged.output, "note": note,
                        "stage_progress": merged.stage_progress}),
            );
            Rejection::Record("incompatible", rec)
        }
        Ok(alone) => {
            extend_json(&mut fields, &named);
            extend_json(
                &mut fields,
                &json!({"head_verdict": "rejected", "head_reason": alone.reason}),
            );
            Rejection::Record("rejected", fields)
        }
        Err(GateFailure::HostFault {
            scenario, on, runs, ..
        }) if on == "candidate and base" => {
            unjudged_head(fields, &named, &head_base, &scenario, &runs)
        }
        Err(GateFailure::MainRed { scenario, runs, .. }) => {
            unjudged_head(fields, &named, &head_base, &scenario, &runs)
        }
        Err(
            failure @ (GateFailure::NoRoom { .. }
            | GateFailure::BaseDisagrees { .. }
            | GateFailure::HostFault { .. }
            | GateFailure::MemoryLimit { .. }
            | GateFailure::CannotJudge { .. }),
        ) => Rejection::HeadFailure {
            failure,
            head: named,
        },
        Err(failure) => {
            let mut record = aborted(&failure);
            if let Some(reason) = record["reason"].as_str() {
                record["reason"] = json!(format!(
                    "judging the head {head} alone against {head_base}, after the gate \
                     rejected the merge with main ({}): {reason}",
                    merged.reason
                ));
            }
            extend_json(&mut record, &named);
            Rejection::Record("aborted", record)
        }
    })
}

pub(super) fn is_remote_required_reason(r: &str) -> bool {
    r.contains(super::remote::REMOTE_REQUIRED)
}

pub(super) fn is_remote_required_fields(fields: &Value) -> bool {
    fields
        .get("reason")
        .and_then(Value::as_str)
        .is_some_and(is_remote_required_reason)
}

pub(super) fn aborted(failure: &GateFailure) -> Value {
    match failure {
        GateFailure::Timeout => json!({"reason": "the gate exceeded its wall clock"}),
        GateFailure::Reaped => json!({"reason": "the integrator that started the gate reaped it"}),
        GateFailure::Failed(error) => json!({"reason": format!("the gate failed: {error}")}),
        GateFailure::Parameter(error) => {
            json!({"reason": format!("the gate failed: {error}"), "evidence": "parameter_error"})
        }
        GateFailure::Aborted { reason, log } => {
            json!({"reason": format!("the gate failed: {reason}"), "log": log})
        }
        GateFailure::NoRoom { short, log } => {
            json!({"reason": format!("the gate had no room: {}", short.line()), "log": log})
        }
        GateFailure::BaseDisagrees { scenario, log, .. } => json!({
            "reason": format!(
                "host fault: the base disagrees with itself: {scenario} exited 1, then 0 on the \
                 base; not a verdict, judged again later"
            ),
            "evidence": BASE_DISAGREES,
            "scenario": scenario,
            "log": log,
        }),
        GateFailure::HostFault {
            scenario, on, log, ..
        } => {
            json!({"reason": format!("the gate found {scenario} failing on the {on}"), "log": log})
        }
        GateFailure::MemoryLimit {
            scope,
            memory_max,
            oom_kills,
            log,
            ..
        } => json!({
            "reason": format!("host fault: the gate was killed by its memory limit ({scope})"),
            "evidence": "memory_limit",
            "scope": scope,
            "memory_max": memory_max,
            "oom_kills": oom_kills,
            "log": log,
        }),
        GateFailure::ValidatorDefect { defects, log, .. } => json!({
            "reason": format!(
                "validator defect: {} fails on the base too; not a verdict on the work",
                defects.join(", ")
            ),
            "evidence": gate::VALIDATOR_DEFECT,
            "validator_defects": defects,
            "log": log,
        }),
        GateFailure::MainRed { scenario, log, .. } => {
            json!({"reason": format!("the gate found main red on {scenario}"), "log": log})
        }
        GateFailure::CannotJudge { scenario, log, .. } => json!({
            "reason": format!(
                "host fault: this host cannot judge {scenario}; the objective is judged outside \
                 the gate, by the owner; not a verdict on the work"
            ),
            "evidence": CANNOT_JUDGE,
            "scenario": scenario,
            "log": log,
        }),
    }
}

pub(super) fn red_as_host_fault(
    scenario: String,
    runs: String,
    crash: &[String],
    log: String,
) -> GateFailure {
    let why = crash.first().map_or_else(
        || {
            "not every shared failure is the work's (a connection or database error is the host's)"
                .to_string()
        },
        |line| format!("the test database's log shows a crash during the gate ({line})"),
    );
    let (failed, on) = if before_the_candidate(&runs) {
        ("twice on the base, before the candidate", "base")
    } else {
        (
            "twice on the candidate and twice on the base",
            "candidate and base",
        )
    };
    GateFailure::HostFault {
        reason: format!(
            "{scenario} failed {failed} with the same tests, but {why}: a host or harness \
             fault, not a verdict on the candidate"
        ),
        scenario,
        on: on.to_string(),
        runs,
        tree: None,
        log,
    }
}

pub(super) fn red_believed(classes: &[host::Class]) -> bool {
    classes.contains(&host::Class::Work)
        && !classes
            .iter()
            .any(|c| matches!(c, host::Class::Connection | host::Class::Database))
}

pub(super) fn before_the_candidate(runs: &str) -> bool {
    runs.ends_with("on the base, before the candidate")
}

pub(crate) fn main_red_fields(
    mission: &Mission,
    source: &str,
    main: &str,
    scenario: &str,
    runs: &str,
    failures: &[Value],
    log: &str,
) -> Value {
    json!({
        "reason": format!(
            "main of {source} ({}) is red on {scenario}: it failed twice on the base ({runs}) \
             with the same failing tests; not a verdict on the work, judged again when main \
             moves",
            short_commit(main)
        ),
        "log": log,
        "evidence": MAIN_RED,
        "fact": {"scenario": scenario, "on": "main", "runs": runs, "source": source,
                 "main": main, "failures": failures},
        "host_faults": mission.gate_host_faults,
        "backoff_ms": 0,
        "escalate": false,
    })
}

#[cfg(test)]
mod rejection_progress_tests {
    use super::*;
    use spawn_core::stage_progress::{GateStage, GateStageProgress, ProgressDelta};

    fn verdict_at(stage: GateStage, failed: usize) -> gate::Verdict {
        gate::Verdict {
            stage_progress: GateStageProgress {
                reached: stage,
                failed_checks: failed,
            },
            ..gate::Verdict::default()
        }
    }

    #[test]
    fn rejection_carries_stage_progress_and_compare_gradient() {
        let merged = verdict_at(GateStage::Build {}, 2);
        let out = rejection(
            "__no_such_mirror__",
            "main",
            "c",
            "h",
            &merged,
            &|_, _| -> Result<gate::Verdict, GateFailure> { unreachable!() },
        )
        .unwrap();
        let Rejection::Record(said, rec) = out else {
            panic!("Record expected")
        };
        assert_eq!(said, "rejected");
        assert_eq!(
            rec["stage_progress"],
            json!({"reached":{"stage":"build"},"failed_checks":2})
        );
        let p = |s: GateStage, n: usize| GateStageProgress {
            reached: s,
            failed_checks: n,
        };
        assert_eq!(
            p(GateStage::Build {}, 1).compare(p(GateStage::Build {}, 2)),
            ProgressDelta::Advanced {}
        );
        assert_eq!(
            p(GateStage::Build {}, 2).compare(p(GateStage::Build {}, 2)),
            ProgressDelta::Stalled {}
        );
        assert_eq!(
            p(GateStage::ContractHygiene {}, 3).compare(p(GateStage::Build {}, 2)),
            ProgressDelta::Regressed {}
        );
    }

    fn strs(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn candidate_local_failure_skip_paths() {
        let local_test_log = "| test alpha::tests::adds_up ... FAILED\n\
                              | thread 'alpha::tests::adds_up' panicked at crates/spawn-cli/src/alpha.rs:42:9:\n\
                              | assertion failed\n";
        let skip = is_candidate_local_failure(
            &strs(&["crates/spawn-cli/src/alpha.rs"]),
            &strs(&["docs/notes.md"]),
            "regression: check-tests.sh fails on the candidate",
            local_test_log,
        );
        assert!(
            skip.as_deref()
                .is_some_and(|s| s.contains("crates/spawn-cli/src/alpha.rs")),
            "expected skip for candidate-local test failure, got {skip:?}"
        );
        assert!(
            is_candidate_local_failure(
                &strs(&["crates/spawn-cli/src/alpha.rs"]),
                &strs(&["crates/spawn-cli/src/beta.rs"]),
                "regression: check-tests.sh fails on the candidate",
                "| test alpha::tests::adds_up ... FAILED\n",
            )
            .is_some()
        );
        assert!(
            is_candidate_local_failure(
                &strs(&["crates/spawn-cli/src/alpha.rs"]),
                &strs(&["crates/spawn-cli/src/beta.rs"]),
                "fmt failed",
                "Diff in crates/spawn-cli/src/alpha.rs at line 10:\n",
            )
            .is_some()
        );
        assert!(
            is_candidate_local_failure(
                &strs(&["web/src/view.tsx"]),
                &strs(&["docs/notes.md"]),
                "check-web.sh failed",
                "src/view.tsx(12,4): error TS2322: Type 'string' is not assignable to type 'number'.\n",
            )
            .is_some()
        );
    }

    #[test]
    fn candidate_local_failure_non_skip_paths() {
        let local_test_log = "| test alpha::tests::adds_up ... FAILED\n\
                              | thread 'alpha::tests::adds_up' panicked at crates/spawn-cli/src/alpha.rs:42:9:\n\
                              | assertion failed\n";
        assert_eq!(
            is_candidate_local_failure(
                &strs(&["crates/spawn-cli/src/alpha.rs"]),
                &strs(&["docs/notes.md"]),
                "regression: check-tests.sh fails on the candidate",
                "| thread 'beta::tests::keeps_order' panicked at crates/spawn-cli/src/beta.rs:9:1:\n",
            ),
            None
        );
        assert_eq!(
            is_candidate_local_failure(
                &strs(&["crates/spawn-cli/src/alpha.rs"]),
                &strs(&["crates/spawn-cli/src/alpha.rs"]),
                "regression: check-tests.sh fails on the candidate",
                local_test_log,
            ),
            None
        );
        assert_eq!(
            is_candidate_local_failure(
                &strs(&["crates/spawn-cli/src/alpha.rs"]),
                &[],
                "blackbox failed",
                "| blackbox: expected 200 got 500\n",
            ),
            None
        );
        assert_eq!(
            is_candidate_local_failure(
                &strs(&["crates/spawn-cli/src/alpha.rs"]),
                &[],
                "conflict",
                "CONFLICT (content): Merge conflict in crates/spawn-cli/src/alpha.rs\n",
            ),
            None
        );
        assert_eq!(
            is_candidate_local_failure(&[], &[], "fmt failed", local_test_log),
            None
        );
        assert_eq!(
            is_candidate_local_failure(
                &strs(&["crates/spawn-cli/src/alpha.rs"]),
                &[],
                "unknown failure",
                "something unexpected happened\n",
            ),
            None
        );
        let mut many_log = String::new();
        for i in 0..8 {
            let _ = writeln!(
                many_log,
                "| thread 'alpha::tests::t{i}' panicked at crates/spawn-cli/src/alpha.rs:{}:1:",
                i + 1
            );
        }
        many_log.push_str(
            "| thread 'other::tests::boom' panicked at crates/spawn-cli/src/other.rs:5:1:\n",
        );
        assert_eq!(
            is_candidate_local_failure(
                &strs(&["crates/spawn-cli/src/alpha.rs"]),
                &[],
                "regression: check-tests.sh fails on the candidate",
                &many_log,
            ),
            None
        );
        assert_eq!(
            is_candidate_local_failure(
                &strs(&["crates/a/src/shared.rs", "crates/b/src/shared.rs"]),
                &[],
                "regression: check-tests.sh fails on the candidate",
                "| test shared::tests::case_1 ... FAILED\n",
            ),
            None
        );
        assert_eq!(
            is_candidate_local_failure(
                &strs(&["crates/a/src/shared.rs"]),
                &strs(&["crates/b/src/shared.rs"]),
                "regression: check-tests.sh fails on the candidate",
                "| test shared::tests::case_1 ... FAILED\n",
            ),
            None
        );
    }

    fn run_test_git(repo: &str, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .args(["-C", repo])
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .output()
            .expect("git");
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn init_skip_test_repo(root: &std::path::Path) -> (String, String, String, String) {
        let repo = root.to_str().unwrap();
        run_test_git(repo, &["init", "-q", "-b", "main"]);
        std::fs::create_dir_all(root.join("crates/x/src")).unwrap();
        std::fs::create_dir_all(root.join("docs")).unwrap();
        std::fs::write(root.join("crates/x/src/a.rs"), "pub fn a() {}\n").unwrap();
        std::fs::write(root.join("crates/x/src/b.rs"), "pub fn b() {}\n").unwrap();
        std::fs::write(root.join("docs/notes.md"), "base\n").unwrap();
        run_test_git(repo, &["add", "-A"]);
        run_test_git(repo, &["commit", "--no-gpg-sign", "-qm", "base"]);
        let base_sha = run_test_git(repo, &["rev-parse", "HEAD"]);

        run_test_git(repo, &["checkout", "-q", "-b", "cand"]);
        std::fs::write(root.join("crates/x/src/a.rs"), "pub fn a() { panic!(); }\n").unwrap();
        run_test_git(repo, &["add", "-A"]);
        run_test_git(repo, &["commit", "--no-gpg-sign", "-qm", "cand"]);
        let head_sha = run_test_git(repo, &["rev-parse", "HEAD"]);

        run_test_git(repo, &["checkout", "-q", "main"]);
        std::fs::write(root.join("docs/notes.md"), "moved\n").unwrap();
        run_test_git(repo, &["add", "-A"]);
        run_test_git(repo, &["commit", "--no-gpg-sign", "-qm", "main moved"]);
        let main_sha = run_test_git(repo, &["rev-parse", "HEAD"]);

        run_test_git(repo, &["checkout", "-q", "main"]);
        std::fs::write(
            root.join("crates/x/src/a.rs"),
            "pub fn a() { /* main */ }\n",
        )
        .unwrap();
        run_test_git(repo, &["add", "-A"]);
        run_test_git(
            repo,
            &["commit", "--no-gpg-sign", "-qm", "main touches a.rs"],
        );
        let main_overlap_sha = run_test_git(repo, &["rev-parse", "HEAD"]);
        (base_sha, head_sha, main_sha, main_overlap_sha)
    }

    #[test]
    fn rejection_skips_second_gate_only_for_candidate_local_failure() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let scratch = crate::test_scratch::TestScratch::new("verdicts-skip", "git");
        let (base_sha, head_sha, main_sha, main_overlap_sha) = init_skip_test_repo(&scratch.0);
        let git_dir_owned = scratch.0.join(".git");
        let git_dir = git_dir_owned.to_str().unwrap();

        let calls = AtomicUsize::new(0);
        let run_gate = |_: &str, _: &str| -> Result<gate::Verdict, GateFailure> {
            calls.fetch_add(1, Ordering::SeqCst);
            Ok(gate::Verdict {
                accepted: true,
                ..gate::Verdict::default()
            })
        };

        let local_verdict = gate::Verdict {
            reason: "regression: check-tests.sh fails on the candidate".to_string(),
            output: "| thread 'a::tests::fails' panicked at crates/x/src/a.rs:1:14:\n".to_string(),
            ..gate::Verdict::default()
        };
        let out = rejection(
            git_dir,
            &main_sha,
            "c",
            &head_sha,
            &local_verdict,
            &run_gate,
        )
        .expect("rejection local");
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        let Rejection::Record(said, rec) = out else {
            panic!("Record expected");
        };
        assert_eq!(said, "rejected");
        assert_eq!(rec["head_verdict"], json!("skipped_candidate_local"));
        assert_eq!(rec["head_base"], json!(base_sha));
        assert!(
            rec["head_skip_reason"]
                .as_str()
                .is_some_and(|s| s.contains("crates/x/src/a.rs"))
        );

        let outside_verdict = gate::Verdict {
            reason: "regression: check-tests.sh fails on the candidate".to_string(),
            output: "| thread 'b::tests::fails' panicked at crates/x/src/b.rs:1:1:\n".to_string(),
            ..gate::Verdict::default()
        };
        let out = rejection(
            git_dir,
            &main_sha,
            "c",
            &head_sha,
            &outside_verdict,
            &run_gate,
        )
        .expect("rejection outside");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(
            matches!(out, Rejection::Record("incompatible", ref r) if r["head_verdict"] == "accepted")
        );

        let out = rejection(
            git_dir,
            &main_overlap_sha,
            "c",
            &head_sha,
            &local_verdict,
            &run_gate,
        )
        .expect("rejection overlap");
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert!(
            matches!(out, Rejection::Record("incompatible", ref r) if r["head_verdict"] == "accepted")
        );
    }
}

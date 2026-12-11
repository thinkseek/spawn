//! `spawn friction analyze`: the deterministic friction analyst
//! (objective 680, slice C).
//!
//! One pass reads the system's friction book from the record for a window
//! (the same `grading_frictions`/`grading_judged_tasks` reads `spawn grade
//! status` and `spawn scorecard` use), reads the issues labelled
//! `friction-analyst` from GitHub, and asks
//! [`spawn_core::grading::plan_friction_actions`] what to do. The rules are
//! the core's: a threshold gate, fingerprint dedupe, a cooldown, and
//! auto-close of a bucket that stopped. This module only parses flags, reads
//! the record and GitHub, and prints or applies the plan; without `--apply`
//! it runs no mutating command.
//!
//! GitHub is reached through `gh` (its `issue list` JSON is parsed here, so
//! the parse is tested without the network). `--wake-supervisor` submits one
//! concise message to `session_supervisor` through `spawn submit`, and only
//! when an issue was opened or updated.

use std::path::PathBuf;
use std::process::Command as ProcessCommand;

use serde_json::{Value, json};
use spawn_core::grading::friction_analyst::{
    FrictionAnalystAction, FrictionAnalystConfig, FrictionSkipReason, IssueLifecycle,
    TrackedFrictionIssue, extract_friction_fingerprint, plan_friction_actions,
};
use spawn_core::grading::{FrictionBucket, FrictionSummary};
use spawn_postgres::PostgresStore;

use crate::{Flags, env_value, open_store};

/// The usage of `spawn friction`, the only copy (main's help reads it).
pub(crate) const USAGE: &str = "usage: spawn friction analyze [--window-hours N] [--repo owner/name] [--apply] [--wake-supervisor] [--json]
      (one deterministic pass of the friction analyst over the system friction
       book: the buckets that crossed the threshold open one issue each, a
       recurring bucket comments on its open issue, a resolved bucket closes
       it, and the threshold, fingerprint dedupe and cooldown guardrails keep
       it from spamming. Without --apply it prints the plan and changes
       nothing. --repo, or SPAWN_GITHUB_REPO, names the repository;
       --wake-supervisor (with --apply) sends one submit to session_supervisor
       only when an issue was opened or updated)";

/// The label every issue the analyst files and reads carries.
const LABEL: &str = "friction-analyst";

/// The supervisor the wake names, as the fleet records it.
const SUPERVISOR_AGENT: &str = "agent_supervisor";

/// The supervisor's session.
const SUPERVISOR_SESSION: &str = "session_supervisor";

/// The principal the wake is submitted under.
const PRINCIPAL: &str = "spawn-friction-analyst";

/// The most hours one pass reads; the scorecard's own bound, so one request
/// stays bounded.
const MAX_WINDOW_HOURS: u64 = 24 * 400;

/// The most issues one `gh issue list` reads: the analyst files at most one
/// issue per bucket, so this is far more than the label can hold.
const ISSUE_LIMIT: usize = 200;

/// `spawn friction <verb> ...`
pub(crate) fn command(rest: &[String]) -> Result<i32, String> {
    let Some((verb, rest)) = rest.split_first() else {
        return Err(USAGE.to_string());
    };
    match verb.as_str() {
        "analyze" => analyze(rest),
        other => Err(format!("unknown friction verb {other:?}\n{USAGE}")),
    }
}

/// `--window-hours` as a whole number of hours in `1..=MAX_WINDOW_HOURS`.
fn parse_window_hours(text: &str) -> Result<u64, String> {
    match text.trim().parse::<u64>() {
        Ok(hours) if (1..=MAX_WINDOW_HOURS).contains(&hours) => Ok(hours),
        _ => Err(format!(
            "--window-hours must be a whole number from 1 to {MAX_WINDOW_HOURS}, not {text:?}\n{USAGE}"
        )),
    }
}

/// Whether `repo` has the `owner/name` shape GitHub takes: one slash, two
/// non-empty parts of letters, digits, `.`, `-` and `_`.
fn is_repo_slug(repo: &str) -> bool {
    let mut parts = repo.split('/');
    let (Some(owner), Some(name), None) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    [owner, name].iter().all(|part| {
        !part.is_empty()
            && part
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_'))
    })
}

/// `spawn friction analyze`: read the book and GitHub, plan, and print or
/// apply the plan.
fn analyze(rest: &[String]) -> Result<i32, String> {
    let flags = Flags::parse_with_switches(rest, &["apply", "wake-supervisor", "json"])?;
    if let Some(other) = flags
        .names()
        .find(|name| !["window-hours", "repo"].contains(name))
    {
        return Err(format!("unknown flag --{other}\n{USAGE}"));
    }
    let apply = flags.switch("apply");
    let wake = flags.switch("wake-supervisor");
    if wake && !apply {
        return Err(format!("--wake-supervisor requires --apply\n{USAGE}"));
    }
    let config = match flags.get("window-hours") {
        Some(text) => FrictionAnalystConfig {
            window_hours: parse_window_hours(&text)?,
            ..FrictionAnalystConfig::default()
        },
        None => FrictionAnalystConfig::default(),
    };
    let repo = resolve_repo(flags.get("repo"))?;
    let json = flags.switch("json");

    let store = open_store()?;
    let now_ms = crate::grading::now_ms();
    let summary = friction_summary(&store, now_ms, config.window_hours)?;
    let existing = gh_issue_list(&repo)?;
    let now_epoch_secs = now_ms.div_euclid(1000);
    let actions = plan_friction_actions(&summary, &repo, &existing, now_epoch_secs, &config);

    let applied = if apply {
        Some(apply_actions(&repo, &actions, run_gh)?)
    } else {
        None
    };
    let notified = match (&applied, wake) {
        (Some(applied), true) if applied.opened + applied.updated > 0 => {
            wake_supervisor(&repo, applied, now_epoch_secs)?;
            true
        }
        _ => false,
    };

    if json {
        print_json(&report_json(
            &repo,
            &config,
            &summary,
            &actions,
            applied.as_ref(),
            notified,
            apply,
        ));
    } else {
        println!(
            "{}",
            report_text(
                &repo,
                &config,
                &summary,
                &actions,
                applied.as_ref(),
                notified,
                apply
            )
        );
    }
    Ok(0)
}

/// The repository the pass names: `--repo`, else `SPAWN_GITHUB_REPO`.
fn resolve_repo(flag: Option<String>) -> Result<String, String> {
    let repo = flag
        .or_else(|| env_value("SPAWN_GITHUB_REPO"))
        .map(|repo| repo.trim().to_string())
        .filter(|repo| !repo.is_empty())
        .ok_or_else(|| format!("--repo owner/name (or SPAWN_GITHUB_REPO) is required\n{USAGE}"))?;
    if !is_repo_slug(&repo) {
        return Err(format!(
            "--repo {repo:?} is not an owner/name repository\n{USAGE}"
        ));
    }
    Ok(repo)
}

/// The system friction book over the last `window_hours`, from the same
/// reads `spawn grade status` and `spawn scorecard` use. `top_n` is every
/// bucket: the plan auto-closes an open issue whose bucket is absent, so a
/// truncated list must never stand in for a resolved bucket.
fn friction_summary(
    store: &PostgresStore,
    now_ms: i64,
    window_hours: u64,
) -> Result<FrictionSummary, String> {
    let window_ms = i64::try_from(window_hours.saturating_mul(3_600_000)).unwrap_or(i64::MAX);
    let since_ms = now_ms.saturating_sub(window_ms);
    let frictions = store
        .grading_frictions(since_ms)
        .map_err(|error| error.to_string())?;
    let judged = store
        .grading_judged_tasks(since_ms)
        .map_err(|error| error.to_string())?;
    Ok(FrictionSummary::from_incidents(
        frictions
            .iter()
            .map(|row| (row.task_id, row.incident, row.judged)),
        judged,
        FrictionBucket::ALL.len(),
    ))
}

/// The issues labelled `friction-analyst`, open and closed, as GitHub holds
/// them. `gh` is the only network call, and its answer is parsed by the
/// tested [`parse_gh_issue_list`].
fn gh_issue_list(repo: &str) -> Result<Vec<TrackedFrictionIssue>, String> {
    let limit = ISSUE_LIMIT.to_string();
    let args = [
        "issue",
        "list",
        "--repo",
        repo,
        "--state",
        "all",
        "--label",
        LABEL,
        "--limit",
        &limit,
        "--json",
        "number,title,body,state,updatedAt",
    ];
    let output = gh_command()
        .args(args)
        .output()
        .map_err(|error| format!("could not run gh: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "gh issue list failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    parse_gh_issue_list(&String::from_utf8_lossy(&output.stdout))
}

/// Parse `gh issue list --json number,title,body,state,updatedAt`. An issue
/// whose body carries no fingerprint is not the analyst's, so it is skipped;
/// an issue whose shape GitHub documents but this parse cannot read is an
/// error, never a silent skip.
fn parse_gh_issue_list(json: &str) -> Result<Vec<TrackedFrictionIssue>, String> {
    let rows: Vec<Value> =
        serde_json::from_str(json).map_err(|error| format!("gh issue list JSON: {error}"))?;
    rows.iter().filter_map(parse_gh_issue).collect()
}

/// One `gh issue list` row, or `None` when its body carries no fingerprint.
fn parse_gh_issue(row: &Value) -> Option<Result<TrackedFrictionIssue, String>> {
    let body = row.get("body").and_then(Value::as_str).unwrap_or_default();
    let fingerprint = extract_friction_fingerprint(body)?;
    Some(parse_gh_issue_fields(row, fingerprint))
}

/// The fields of one analyst issue, with its fingerprint already read.
fn parse_gh_issue_fields(row: &Value, fingerprint: String) -> Result<TrackedFrictionIssue, String> {
    let number = row
        .get("number")
        .and_then(Value::as_u64)
        .ok_or_else(|| "gh issue list: an issue without a number".to_string())?;
    let title = row
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let state = match row.get("state").and_then(Value::as_str) {
        Some(state) if state.eq_ignore_ascii_case("open") => IssueLifecycle::Open {},
        Some(state) if state.eq_ignore_ascii_case("closed") => IssueLifecycle::Closed {},
        other => return Err(format!("gh issue list: issue {number} has state {other:?}")),
    };
    let updated_at_epoch_secs = row
        .get("updatedAt")
        .and_then(Value::as_str)
        .and_then(parse_epoch_secs)
        .ok_or_else(|| format!("gh issue list: issue {number} has no readable updatedAt"))?;
    Ok(TrackedFrictionIssue {
        number,
        title,
        fingerprint,
        state,
        updated_at_epoch_secs,
    })
}

/// The epoch seconds of an RFC 3339 instant (`2026-12-11T00:00:00Z`, with a
/// fraction and a `+HH:MM` offset accepted). `gh` emits UTC `Z`, and the
/// issue's `updatedAt` is the only time this module reads; a malformed time
/// is `None`, never a guess.
fn parse_epoch_secs(text: &str) -> Option<i64> {
    let text = text.trim();
    let bytes = text.as_bytes();
    if bytes.len() < 20
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || !matches!(bytes[10], b'T' | b't' | b' ')
        || bytes[13] != b':'
        || bytes[16] != b':'
    {
        return None;
    }
    let part = |start: usize, end: usize| text.get(start..end)?.parse::<i64>().ok();
    let year = part(0, 4)?;
    let month = part(5, 7)?;
    let day = part(8, 10)?;
    let hour = part(11, 13)?;
    let minute = part(14, 16)?;
    let second = part(17, 19)?;
    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || hour > 23
        || minute > 59
        || second > 60
    {
        return None;
    }
    let mut rest = &text[19..];
    if let Some(fraction) = rest.strip_prefix('.') {
        let digits = fraction.bytes().take_while(u8::is_ascii_digit).count();
        if digits == 0 {
            return None;
        }
        rest = &fraction[digits..];
    }
    let offset_secs = match rest {
        "Z" | "z" => 0,
        _ => {
            let sign = match rest.as_bytes().first()? {
                b'+' => 1,
                b'-' => -1,
                _ => return None,
            };
            if rest.len() != 6 || rest.as_bytes()[3] != b':' {
                return None;
            }
            let offset_hour = rest.get(1..3)?.parse::<i64>().ok()?;
            let offset_minute = rest.get(4..6)?.parse::<i64>().ok()?;
            if offset_hour > 23 || offset_minute > 59 {
                return None;
            }
            sign * (offset_hour * 3_600 + offset_minute * 60)
        }
    };
    let days = days_from_civil(year, month, day);
    Some(days * 86_400 + hour * 3_600 + minute * 60 + second.min(59) - offset_secs)
}

/// Days from 1970-01-01 to a civil date (Howard Hinnant's algorithm), integer
/// only.
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let year_of_era = year - era * 400;
    let month_prime = if month > 2 { month - 3 } else { month + 9 };
    let day_of_year = (153 * month_prime + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

/// What one applied pass changed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Applied {
    opened: u64,
    updated: u64,
    closed: u64,
}

/// The `gh` words that carry out one action; `None` for a skip.
fn gh_argv(repo: &str, action: &FrictionAnalystAction) -> Option<Vec<String>> {
    let words: &[&str] = match action {
        FrictionAnalystAction::CreateIssue { title, body, .. } => &[
            "issue", "create", "--repo", repo, "--title", title, "--body", body, "--label", LABEL,
        ],
        FrictionAnalystAction::CommentIssue { number, body, .. } => {
            let number = number.to_string();
            return Some(vec![
                "issue".to_string(),
                "comment".to_string(),
                number,
                "--repo".to_string(),
                repo.to_string(),
                "--body".to_string(),
                body.clone(),
            ]);
        }
        FrictionAnalystAction::CloseResolved {
            number, comment, ..
        } => {
            let number = number.to_string();
            return Some(vec![
                "issue".to_string(),
                "close".to_string(),
                number,
                "--repo".to_string(),
                repo.to_string(),
                "--comment".to_string(),
                comment.clone(),
            ]);
        }
        FrictionAnalystAction::Skip { .. } => return None,
    };
    Some(words.iter().map(|word| (*word).to_string()).collect())
}

/// Run one `gh` command through the injected runner.
fn apply_actions<F>(
    repo: &str,
    actions: &[FrictionAnalystAction],
    mut run: F,
) -> Result<Applied, String>
where
    F: FnMut(&[String]) -> Result<(), String>,
{
    let mut applied = Applied::default();
    for action in actions {
        let Some(argv) = gh_argv(repo, action) else {
            continue;
        };
        run(&argv)?;
        match action {
            FrictionAnalystAction::CreateIssue { .. } => applied.opened += 1,
            FrictionAnalystAction::CommentIssue { .. } => applied.updated += 1,
            FrictionAnalystAction::CloseResolved { .. } => applied.closed += 1,
            FrictionAnalystAction::Skip { .. } => {}
        }
    }
    Ok(applied)
}

/// The default runner: `gh` itself, one command, its stderr on failure.
fn run_gh(argv: &[String]) -> Result<(), String> {
    let output = gh_command()
        .args(argv)
        .output()
        .map_err(|error| format!("could not run gh: {error}"))?;
    if output.status.success() {
        return Ok(());
    }
    Err(format!(
        "gh {} failed: {}",
        argv.first().map_or("", String::as_str),
        String::from_utf8_lossy(&output.stderr).trim()
    ))
}

/// `gh`, with the Keep-issued token as `GH_TOKEN` when the caller set none.
/// The token rides only the child's environment: never argv, a log or an error.
fn gh_command() -> ProcessCommand {
    let mut gh = ProcessCommand::new("gh");
    if let Some(token) = resolve_keep_github_token() {
        gh.env("GH_TOKEN", token);
    }
    gh
}

/// The Keep token this process should hand `gh`, read from its environment.
fn resolve_keep_github_token() -> Option<String> {
    keep_github_token(env_value, &keep_github_token_paths(env_value))
}

/// The Keep `github.token` files, in the order they are read: the systemd
/// credential, the host's keep dir, the user's runtime keep dir, then the
/// dev fallback.
fn keep_github_token_paths(env: impl Fn(&str) -> Option<String>) -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = env("CREDENTIALS_DIRECTORY")
        .map(|dir| PathBuf::from(dir).join("github.token"))
        .into_iter()
        .collect();
    paths.push(PathBuf::from("/run/keep/github.token"));
    paths.extend(env("XDG_RUNTIME_DIR").map(|dir| PathBuf::from(dir).join("keep/github.token")));
    paths.push(PathBuf::from("/tmp/kt-keep/github.token"));
    paths
}

/// The first non-blank token among `paths`, trimmed; `None` when the caller
/// already holds `GH_TOKEN` or `GITHUB_TOKEN`, so its own token wins.
fn keep_github_token(env: impl Fn(&str) -> Option<String>, paths: &[PathBuf]) -> Option<String> {
    if env("GH_TOKEN").or_else(|| env("GITHUB_TOKEN")).is_some() {
        return None;
    }
    paths.iter().find_map(|path| {
        let text = std::fs::read_to_string(path).ok()?;
        Some(text.trim().to_string()).filter(|token| !token.is_empty())
    })
}

/// The `spawn submit` words that wake the supervisor, or `None` when nothing
/// was opened or updated. The message names the count and the label; no
/// secret is ever in the argv.
fn wake_argv(
    spawn: &str,
    repo: &str,
    applied: &Applied,
    now_epoch_secs: i64,
) -> Option<Vec<String>> {
    if applied.opened + applied.updated == 0 {
        return None;
    }
    let text = format!(
        "[friction-analyst] {} issue(s) opened and {} updated for {repo}; see `gh issue list --repo {repo} --label {LABEL} --state open`.",
        applied.opened, applied.updated
    );
    let action = json!({"type": "input", "text": text}).to_string();
    Some(vec![
        spawn.to_string(),
        "submit".to_string(),
        "--agent".to_string(),
        SUPERVISOR_AGENT.to_string(),
        "--session".to_string(),
        SUPERVISOR_SESSION.to_string(),
        "--principal".to_string(),
        PRINCIPAL.to_string(),
        "--key".to_string(),
        format!("friction-analyst-{now_epoch_secs}"),
        "--action".to_string(),
        action,
    ])
}

/// Submit the wake through this binary, as `ops-patrol.sh` submits its own.
fn wake_supervisor(repo: &str, applied: &Applied, now_epoch_secs: i64) -> Result<(), String> {
    let spawn = std::env::current_exe()
        .map_or_else(|_| "spawn".to_string(), |exe| exe.display().to_string());
    let Some(argv) = wake_argv(&spawn, repo, applied, now_epoch_secs) else {
        return Ok(());
    };
    let output = ProcessCommand::new(&argv[0])
        .args(&argv[1..])
        .output()
        .map_err(|error| format!("could not run spawn submit: {error}"))?;
    if output.status.success() {
        return Ok(());
    }
    Err(format!(
        "spawn submit failed: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    ))
}

/// The deterministic `--json` report.
fn report_json(
    repo: &str,
    config: &FrictionAnalystConfig,
    summary: &FrictionSummary,
    actions: &[FrictionAnalystAction],
    applied: Option<&Applied>,
    notified: bool,
    apply: bool,
) -> Value {
    json!({
        "repo": repo,
        "window_hours": config.window_hours,
        "cooldown_hours": config.cooldown_hours,
        "min_incidents": config.min_incidents,
        "min_wasted_secs": config.min_wasted_secs,
        "apply": apply,
        "judged_tasks": summary.judged_tasks,
        "incidents": summary.incidents,
        "wasted_secs": summary.wasted_secs,
        "tax_milli": summary.tax_milli(),
        "actions": actions,
        "applied": applied.map(|applied| json!({
            "opened": applied.opened,
            "updated": applied.updated,
            "closed": applied.closed,
        })),
        "woke_supervisor": notified,
    })
}

/// The human report: the book, then each action with its numbers.
fn report_text(
    repo: &str,
    config: &FrictionAnalystConfig,
    summary: &FrictionSummary,
    actions: &[FrictionAnalystAction],
    applied: Option<&Applied>,
    notified: bool,
    apply: bool,
) -> String {
    use std::fmt::Write as _;
    let mut text = String::new();
    let tax = summary.tax_milli().map_or_else(
        || "n/a".to_string(),
        |tax| format!("{}.{}%", tax / 10, tax % 10),
    );
    let _ = writeln!(
        text,
        "friction analyst {repo} window={}h judged={} incidents={} wasted={}s tax={tax}",
        config.window_hours, summary.judged_tasks, summary.incidents, summary.wasted_secs
    );
    if actions.is_empty() {
        text.push_str("  (no bucket crossed the threshold)\n");
    }
    for action in actions {
        let _ = writeln!(text, "  {}", action_line(action));
    }
    match applied {
        Some(applied) => {
            let _ = writeln!(
                text,
                "applied: opened={} updated={} closed={}",
                applied.opened, applied.updated, applied.closed
            );
        }
        None => text.push_str("dry run: nothing changed (pass --apply to act)\n"),
    }
    if apply {
        let _ = writeln!(text, "woke supervisor: {notified}");
    }
    text
}

/// One action as a report line.
fn action_line(action: &FrictionAnalystAction) -> String {
    match action {
        FrictionAnalystAction::CreateIssue {
            bucket,
            incidents,
            wasted_secs,
            ..
        } => format!(
            "create {}: {incidents} incidents, {wasted_secs}s wasted",
            bucket.as_str()
        ),
        FrictionAnalystAction::CommentIssue {
            number,
            bucket,
            incidents,
            wasted_secs,
            ..
        } => format!(
            "comment #{number} {}: {incidents} incidents, {wasted_secs}s wasted",
            bucket.as_str()
        ),
        FrictionAnalystAction::CloseResolved { number, bucket, .. } => format!(
            "close #{number} {}: resolved in the window",
            bucket.as_str()
        ),
        FrictionAnalystAction::Skip { bucket, reason, .. } => format!(
            "skip {}: {}",
            bucket.as_str(),
            match reason {
                FrictionSkipReason::BelowThreshold {} => "below threshold",
                FrictionSkipReason::InCooldown {} => "in cooldown",
            }
        ),
    }
}

fn print_json(value: &Value) {
    println!(
        "{}",
        serde_json::to_string_pretty(value).unwrap_or_else(|_| "{}".to_string())
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use spawn_core::grading::FrictionBucketTotal;

    fn bucket_total(
        bucket: FrictionBucket,
        incidents: u64,
        affected_tasks: u64,
        wasted_secs: u64,
    ) -> FrictionBucketTotal {
        FrictionBucketTotal {
            bucket,
            incidents,
            affected_tasks,
            wasted_secs,
        }
    }

    fn summary(top: Vec<FrictionBucketTotal>, judged_tasks: u64) -> FrictionSummary {
        let affected: u64 = top.iter().map(|total| total.affected_tasks).sum();
        FrictionSummary {
            incidents: top.iter().map(|total| total.incidents).sum(),
            affected_tasks: affected,
            judged_affected_tasks: affected,
            wasted_secs: top.iter().map(|total| total.wasted_secs).sum(),
            judged_tasks,
            top,
        }
    }

    #[test]
    fn window_hours_is_a_bounded_whole_number() {
        assert_eq!(parse_window_hours("24"), Ok(24));
        assert_eq!(parse_window_hours(" 1 "), Ok(1));
        assert!(parse_window_hours("0").is_err());
        assert!(parse_window_hours("forever").is_err());
        assert!(parse_window_hours(&(MAX_WINDOW_HOURS + 1).to_string()).is_err());
    }

    #[test]
    fn a_repo_is_owner_slash_name() {
        assert!(is_repo_slug("thinkseek/spawn"));
        assert!(is_repo_slug("a.b/c-d_e"));
        assert!(!is_repo_slug("spawn"));
        assert!(!is_repo_slug("a/b/c"));
        assert!(!is_repo_slug("/b"));
        assert!(!is_repo_slug("a/"));
        assert!(!is_repo_slug("a b/c"));
    }

    #[test]
    fn gh_updated_at_times_parse_to_epoch_seconds() {
        assert_eq!(parse_epoch_secs("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(
            parse_epoch_secs("2026-12-11T00:00:00Z"),
            Some(1_796_947_200)
        );
        // A fraction is cut; an offset moves the instant.
        assert_eq!(
            parse_epoch_secs("2026-12-11T00:00:00.987Z"),
            Some(1_796_947_200)
        );
        assert_eq!(
            parse_epoch_secs("2026-12-11T08:00:00+08:00"),
            Some(1_796_947_200)
        );
        assert_eq!(
            parse_epoch_secs("2026-12-10T19:00:00-05:00"),
            Some(1_796_947_200)
        );
        assert_eq!(parse_epoch_secs("2026-12-11T00:00:00"), None);
        assert_eq!(parse_epoch_secs("not a time"), None);
        assert_eq!(parse_epoch_secs("2026-13-01T00:00:00Z"), None);
        assert_eq!(parse_epoch_secs("2026-12-11T00:00:00+8"), None);
    }

    #[test]
    fn keep_token_paths_run_credentials_host_runtime_then_dev() {
        let env = |name: &str| match name {
            "CREDENTIALS_DIRECTORY" => Some("/creds".to_string()),
            "XDG_RUNTIME_DIR" => Some("/run/user/7".to_string()),
            _ => None,
        };
        assert_eq!(
            keep_github_token_paths(env),
            [
                "/creds/github.token",
                "/run/keep/github.token",
                "/run/user/7/keep/github.token",
                "/tmp/kt-keep/github.token",
            ]
            .map(PathBuf::from)
        );
        assert_eq!(
            keep_github_token_paths(|_| None),
            ["/run/keep/github.token", "/tmp/kt-keep/github.token"].map(PathBuf::from)
        );
    }

    #[test]
    fn keep_token_is_the_first_non_blank_file_unless_the_caller_has_one() {
        let dir = crate::missions::TempDirGuard::create("spawn-keep-token").unwrap();
        let (missing, blank, first, second) = (
            dir.path.join("missing"),
            dir.path.join("blank"),
            dir.path.join("first"),
            dir.path.join("second"),
        );
        std::fs::write(&blank, " \n\t\n").unwrap();
        std::fs::write(&first, "  gho_first \n").unwrap();
        std::fs::write(&second, "gho_second").unwrap();
        let none = |_: &str| None;
        let paths = [missing.clone(), blank.clone(), first, second.clone()];
        assert_eq!(
            keep_github_token(none, &paths).as_deref(),
            Some("gho_first")
        );
        let tail = [blank.clone(), second];
        assert_eq!(
            keep_github_token(none, &tail).as_deref(),
            Some("gho_second")
        );
        assert_eq!(keep_github_token(none, &[missing, blank]), None);
        assert_eq!(keep_github_token(none, &[]), None);
        for held in ["GH_TOKEN", "GITHUB_TOKEN"] {
            let env = |name: &str| (name == held).then(|| "own".to_string());
            assert_eq!(keep_github_token(env, &paths), None, "{held}");
        }
    }

    #[test]
    fn gh_issue_list_parses_labelled_issues_and_skips_unmarked_ones() {
        let json = r#"[
            {"number": 41, "title": "spawn-friction controller_host_fault",
             "body": "<!-- spawn-friction:spawn-friction:me/repo:controller_host_fault -->\nrest",
             "state": "OPEN", "updatedAt": "2026-12-10T00:00:00Z"},
            {"number": 42, "title": "a hand-filed issue", "body": "no marker",
             "state": "CLOSED", "updatedAt": "2026-12-09T00:00:00Z"},
            {"number": 43, "title": "spawn-friction lease_or_patch_cap",
             "body": "<!-- spawn-friction:spawn-friction:me/repo:lease_or_patch_cap -->",
             "state": "CLOSED", "updatedAt": "2026-12-08T00:00:00Z"}
        ]"#;
        let issues = parse_gh_issue_list(json).unwrap();
        assert_eq!(issues.len(), 2);
        assert_eq!(issues[0].number, 41);
        assert_eq!(issues[0].state, IssueLifecycle::Open {});
        assert_eq!(
            issues[0].fingerprint,
            "spawn-friction:me/repo:controller_host_fault"
        );
        assert_eq!(issues[0].updated_at_epoch_secs, 1_796_860_800);
        assert_eq!(issues[1].number, 43);
        assert_eq!(issues[1].state, IssueLifecycle::Closed {});
    }

    #[test]
    fn a_malformed_gh_answer_is_an_error() {
        assert!(parse_gh_issue_list("not json").is_err());
        assert!(
            parse_gh_issue_list(
                r#"[{"title": "t", "body": "<!-- spawn-friction:f -->", "state": "OPEN",
                     "updatedAt": "2026-12-10T00:00:00Z"}]"#
            )
            .is_err()
        );
        assert!(
            parse_gh_issue_list(
                r#"[{"number": 1, "title": "t", "body": "<!-- spawn-friction:f -->",
                     "state": "OPEN", "updatedAt": "later"}]"#
            )
            .is_err()
        );
        assert!(
            parse_gh_issue_list(
                r#"[{"number": 1, "title": "t", "body": "<!-- spawn-friction:f -->",
                     "state": "MERGED", "updatedAt": "2026-12-10T00:00:00Z"}]"#
            )
            .is_err()
        );
    }

    #[test]
    fn gh_argv_carries_each_action_and_no_argv_for_a_skip() {
        let bucket = FrictionBucket::PromptSafetyTrip {};
        let fingerprint = "spawn-friction:me/repo:prompt_safety_trip".to_string();
        let create = FrictionAnalystAction::CreateIssue {
            bucket,
            fingerprint: fingerprint.clone(),
            title: "t".to_string(),
            body: "b".to_string(),
            incidents: 3,
            wasted_secs: 700,
            tax_milli: 200,
        };
        assert_eq!(
            gh_argv("me/repo", &create).unwrap(),
            vec![
                "issue",
                "create",
                "--repo",
                "me/repo",
                "--title",
                "t",
                "--body",
                "b",
                "--label",
                "friction-analyst"
            ]
        );
        let comment = FrictionAnalystAction::CommentIssue {
            number: 41,
            bucket,
            fingerprint: fingerprint.clone(),
            body: "c".to_string(),
            incidents: 3,
            wasted_secs: 700,
            tax_milli: 200,
        };
        assert_eq!(
            gh_argv("me/repo", &comment).unwrap(),
            vec!["issue", "comment", "41", "--repo", "me/repo", "--body", "c"]
        );
        let close = FrictionAnalystAction::CloseResolved {
            number: 9,
            bucket,
            fingerprint: fingerprint.clone(),
            comment: "done".to_string(),
        };
        assert_eq!(
            gh_argv("me/repo", &close).unwrap(),
            vec![
                "issue",
                "close",
                "9",
                "--repo",
                "me/repo",
                "--comment",
                "done"
            ]
        );
        let skip = FrictionAnalystAction::Skip {
            bucket,
            fingerprint,
            reason: FrictionSkipReason::InCooldown {},
        };
        assert_eq!(gh_argv("me/repo", &skip), None);
    }

    #[test]
    fn apply_runs_every_mutating_action_and_counts_them() {
        let bucket = FrictionBucket::ControllerHostFault {};
        let actions = vec![
            FrictionAnalystAction::CreateIssue {
                bucket,
                fingerprint: "f1".to_string(),
                title: "t".to_string(),
                body: "b".to_string(),
                incidents: 3,
                wasted_secs: 600,
                tax_milli: 100,
            },
            FrictionAnalystAction::Skip {
                bucket,
                fingerprint: "f2".to_string(),
                reason: FrictionSkipReason::BelowThreshold {},
            },
            FrictionAnalystAction::CommentIssue {
                number: 4,
                bucket,
                fingerprint: "f3".to_string(),
                body: "c".to_string(),
                incidents: 4,
                wasted_secs: 700,
                tax_milli: 200,
            },
            FrictionAnalystAction::CloseResolved {
                number: 5,
                bucket,
                fingerprint: "f4".to_string(),
                comment: "resolved".to_string(),
            },
        ];
        let mut ran: Vec<Vec<String>> = Vec::new();
        let applied = apply_actions("me/repo", &actions, |argv| {
            ran.push(argv.to_vec());
            Ok(())
        })
        .unwrap();
        assert_eq!(
            applied,
            Applied {
                opened: 1,
                updated: 1,
                closed: 1,
            }
        );
        assert_eq!(ran.len(), 3);
        assert_eq!(ran[0][1], "create");
        assert_eq!(ran[1][1], "comment");
        assert_eq!(ran[2][1], "close");
        // A failure stops the pass: the caller learns, never the issue.
        let error = apply_actions("me/repo", &actions, |_| Err("gh down".to_string()));
        assert_eq!(error, Err("gh down".to_string()));
    }

    #[test]
    fn the_wake_is_one_submit_and_only_when_something_changed() {
        let quiet = Applied::default();
        assert_eq!(wake_argv("spawn", "me/repo", &quiet, 10), None);
        let applied = Applied {
            opened: 1,
            updated: 2,
            closed: 3,
        };
        let argv = wake_argv("/usr/bin/spawn", "me/repo", &applied, 1_800_000_000).unwrap();
        assert_eq!(argv[0], "/usr/bin/spawn");
        assert_eq!(argv[1], "submit");
        assert_eq!(argv[2], "--agent");
        assert_eq!(argv[3], "agent_supervisor");
        assert_eq!(argv[4], "--session");
        assert_eq!(argv[5], "session_supervisor");
        assert_eq!(argv[7], "spawn-friction-analyst");
        assert_eq!(argv[9], "friction-analyst-1800000000");
        assert_eq!(argv[10], "--action");
        let action: Value = serde_json::from_str(&argv[11]).unwrap();
        assert_eq!(action["type"], "input");
        assert_eq!(
            action["text"],
            "[friction-analyst] 1 issue(s) opened and 2 updated for me/repo; see `gh issue list --repo me/repo --label friction-analyst --state open`."
        );
        assert!(!argv.iter().any(|word| word.contains("TOKEN")));
    }

    #[test]
    fn the_reports_are_deterministic_and_name_the_numbers() {
        let config = FrictionAnalystConfig::default();
        let summary = summary(
            vec![bucket_total(
                FrictionBucket::ControllerHostFault {},
                4,
                2,
                900,
            )],
            8,
        );
        let actions = vec![FrictionAnalystAction::CreateIssue {
            bucket: FrictionBucket::ControllerHostFault {},
            fingerprint: "spawn-friction:me/repo:controller_host_fault".to_string(),
            title: "t".to_string(),
            body: "b".to_string(),
            incidents: 4,
            wasted_secs: 900,
            tax_milli: 250,
        }];
        let text = report_text("me/repo", &config, &summary, &actions, None, false, false);
        assert!(text.contains("friction analyst me/repo window=24h judged=8 incidents=4"));
        assert!(text.contains("tax=25.0%"));
        assert!(text.contains("create controller_host_fault: 4 incidents, 900s wasted"));
        assert!(text.contains("dry run: nothing changed"));
        let json = report_json("me/repo", &config, &summary, &actions, None, false, false);
        assert_eq!(json["repo"], "me/repo");
        assert_eq!(json["window_hours"], 24);
        assert_eq!(json["tax_milli"], 250);
        assert_eq!(json["apply"], false);
        assert_eq!(json["actions"][0]["action"], "create_issue");
        assert_eq!(json["applied"], Value::Null);
        assert_eq!(json["woke_supervisor"], false);
        let applied = Applied {
            opened: 1,
            updated: 0,
            closed: 0,
        };
        let applied_json = report_json(
            "me/repo",
            &config,
            &summary,
            &actions,
            Some(&applied),
            true,
            true,
        );
        assert_eq!(applied_json["applied"]["opened"], 1);
        assert_eq!(applied_json["woke_supervisor"], true);
    }

    #[test]
    fn the_report_says_when_no_bucket_crossed_the_threshold() {
        let config = FrictionAnalystConfig::default();
        let text = report_text(
            "me/repo",
            &config,
            &summary(Vec::new(), 0),
            &[],
            None,
            false,
            false,
        );
        assert!(text.contains("(no bucket crossed the threshold)"));
    }
}

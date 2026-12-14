//! `spawn friction analyze`: deterministic friction analyst (objective 680).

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

pub(crate) const USAGE: &str = "usage: spawn friction analyze [--window-hours N] [--repo owner/name] [--apply] [--wake-supervisor] [--json]
      (one deterministic pass of the friction analyst over the system friction
       book: the buckets that crossed the threshold open one issue each, a
       recurring bucket comments on its open issue, a resolved bucket closes
       it, and the threshold, fingerprint dedupe and cooldown guardrails keep
       it from spamming. Without --apply it prints the plan and changes
       nothing. --repo, or SPAWN_GITHUB_REPO, names the repository;
       --wake-supervisor (with --apply) sends one submit to session_supervisor
       only when an issue was opened or updated)";

const LABEL: &str = "friction-analyst";
const SUPERVISOR_AGENT: &str = "agent_supervisor";
const SUPERVISOR_SESSION: &str = "session_supervisor";
const PRINCIPAL: &str = "spawn-friction-analyst";
const MAX_WINDOW_HOURS: u64 = 24 * 400;
const ISSUE_LIMIT: usize = 200;

pub(crate) fn command(rest: &[String]) -> Result<i32, String> {
    match rest.split_first() {
        Some((verb, tail)) if verb == "analyze" => analyze(tail),
        Some((other, _)) => Err(format!("unknown friction verb {other:?}\n{USAGE}")),
        None => Err(USAGE.to_string()),
    }
}

fn parse_window_hours(text: &str) -> Result<u64, String> {
    match text.trim().parse::<u64>() {
        Ok(h) if (1..=MAX_WINDOW_HOURS).contains(&h) => Ok(h),
        _ => Err(format!(
            "--window-hours must be a whole number from 1 to {MAX_WINDOW_HOURS}, not {text:?}\n{USAGE}"
        )),
    }
}

fn is_repo_slug(repo: &str) -> bool {
    let mut parts = repo.split('/');
    let (Some(owner), Some(name), None) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    [owner, name].iter().all(|p| {
        !p.is_empty()
            && p.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
    })
}

fn analyze(rest: &[String]) -> Result<i32, String> {
    let flags = Flags::parse_with_switches(rest, &["apply", "wake-supervisor", "json"])?;
    if let Some(other) = flags
        .names()
        .find(|n| !["window-hours", "repo"].contains(n))
    {
        return Err(format!("unknown flag --{other}\n{USAGE}"));
    }
    let (apply, wake) = (flags.switch("apply"), flags.switch("wake-supervisor"));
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
    let store = open_store()?;
    let now_ms = crate::grading::now_ms();
    let summary = friction_summary(&store, now_ms, config.window_hours)?;
    let existing = gh_issue_list(&repo)?;
    let now_epoch_secs = now_ms.div_euclid(1000);
    let actions = plan_friction_actions(&summary, &repo, &existing, now_epoch_secs, &config);
    let applied = apply
        .then(|| apply_actions(&repo, &actions, run_gh))
        .transpose()?;
    let notified = match (&applied, wake) {
        (Some(a), true) if a.opened + a.updated > 0 => {
            wake_supervisor(&repo, a, now_epoch_secs)?;
            true
        }
        _ => false,
    };
    let ctx = ReportCtx {
        repo: &repo,
        config: &config,
        summary: &summary,
        actions: &actions,
        applied: applied.as_ref(),
        notified,
        apply,
    };
    if flags.switch("json") {
        println!(
            "{}",
            serde_json::to_string_pretty(&report_json(&ctx)).unwrap_or_else(|_| "{}".into())
        );
    } else {
        println!("{}", report_text(&ctx));
    }
    Ok(0)
}

fn resolve_repo(flag: Option<String>) -> Result<String, String> {
    let repo = flag
        .or_else(|| env_value("SPAWN_GITHUB_REPO"))
        .map(|r| r.trim().to_string())
        .filter(|r| !r.is_empty())
        .ok_or_else(|| format!("--repo owner/name (or SPAWN_GITHUB_REPO) is required\n{USAGE}"))?;
    if !is_repo_slug(&repo) {
        return Err(format!(
            "--repo {repo:?} is not an owner/name repository\n{USAGE}"
        ));
    }
    Ok(repo)
}

fn friction_summary(
    store: &PostgresStore,
    now_ms: i64,
    window_hours: u64,
) -> Result<FrictionSummary, String> {
    let since_ms = now_ms
        .saturating_sub(i64::try_from(window_hours.saturating_mul(3_600_000)).unwrap_or(i64::MAX));
    let frictions = store
        .grading_frictions(since_ms)
        .map_err(|e| e.to_string())?;
    let judged = store
        .grading_judged_tasks(since_ms)
        .map_err(|e| e.to_string())?;
    Ok(FrictionSummary::from_incidents(
        frictions.iter().map(|r| (r.task_id, r.incident, r.judged)),
        judged,
        FrictionBucket::ALL.len(),
    ))
}

fn gh_issue_list(repo: &str) -> Result<Vec<TrackedFrictionIssue>, String> {
    let limit = ISSUE_LIMIT.to_string();
    let out = gh_command()
        .args([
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
        ])
        .output()
        .map_err(|e| format!("could not run gh: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "gh issue list failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    parse_gh_issue_list(&String::from_utf8_lossy(&out.stdout))
}

fn parse_gh_issue_list(json: &str) -> Result<Vec<TrackedFrictionIssue>, String> {
    let rows: Vec<Value> =
        serde_json::from_str(json).map_err(|e| format!("gh issue list JSON: {e}"))?;
    rows.iter()
        .filter_map(|row| {
            let body = row.get("body").and_then(Value::as_str).unwrap_or_default();
            let fp = extract_friction_fingerprint(body)?;
            Some(parse_gh_issue_fields(row, fp))
        })
        .collect()
}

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
        Some(s) if s.eq_ignore_ascii_case("open") => IssueLifecycle::Open {},
        Some(s) if s.eq_ignore_ascii_case("closed") => IssueLifecycle::Closed {},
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

fn parse_epoch_secs(text: &str) -> Option<i64> {
    let text = text.trim();
    let b = text.as_bytes();
    if b.len() < 20
        || b[4] != b'-'
        || b[7] != b'-'
        || !matches!(b[10], b'T' | b't' | b' ')
        || b[13] != b':'
        || b[16] != b':'
    {
        return None;
    }
    let part = |s: usize, e: usize| text.get(s..e)?.parse::<i64>().ok();
    let (year, month, day, hour, minute, second) = (
        part(0, 4)?,
        part(5, 7)?,
        part(8, 10)?,
        part(11, 13)?,
        part(14, 16)?,
        part(17, 19)?,
    );
    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || hour > 23
        || minute > 59
        || second > 60
    {
        return None;
    }
    let mut rest = &text[19..];
    if let Some(frac) = rest.strip_prefix('.') {
        let digits = frac.bytes().take_while(u8::is_ascii_digit).count();
        if digits == 0 {
            return None;
        }
        rest = &frac[digits..];
    }
    let offset_secs = match rest {
        "Z" | "z" => 0,
        _ => {
            let sign = match *rest.as_bytes().first()? {
                b'+' => 1,
                b'-' => -1,
                _ => return None,
            };
            if rest.len() != 6 || rest.as_bytes()[3] != b':' {
                return None;
            }
            let (oh, om) = (
                rest.get(1..3)?.parse::<i64>().ok()?,
                rest.get(4..6)?.parse::<i64>().ok()?,
            );
            if oh > 23 || om > 59 {
                return None;
            }
            sign * (oh * 3_600 + om * 60)
        }
    };
    Some(
        days_from_civil(year, month, day) * 86_400 + hour * 3_600 + minute * 60 + second.min(59)
            - offset_secs,
    )
}

fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = if month > 2 { month - 3 } else { month + 9 };
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Applied {
    opened: u64,
    updated: u64,
    closed: u64,
}

fn gh_argv(repo: &str, action: &FrictionAnalystAction) -> Option<Vec<String>> {
    let num;
    let slice: &[&str] = match action {
        FrictionAnalystAction::CreateIssue { title, body, .. } => &[
            "issue", "create", "--repo", repo, "--title", title, "--body", body, "--label", LABEL,
        ],
        FrictionAnalystAction::CommentIssue { number, body, .. } => {
            num = number.to_string();
            &["issue", "comment", &num, "--repo", repo, "--body", body]
        }
        FrictionAnalystAction::CloseResolved {
            number, comment, ..
        } => {
            num = number.to_string();
            &["issue", "close", &num, "--repo", repo, "--comment", comment]
        }
        FrictionAnalystAction::Skip { .. } => return None,
    };
    Some(slice.iter().map(|s| (*s).to_string()).collect())
}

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

fn run_gh(argv: &[String]) -> Result<(), String> {
    let out = gh_command()
        .args(argv)
        .output()
        .map_err(|e| format!("could not run gh: {e}"))?;
    if out.status.success() {
        return Ok(());
    }
    Err(format!(
        "gh {} failed: {}",
        argv.first().map_or("", String::as_str),
        String::from_utf8_lossy(&out.stderr).trim()
    ))
}

fn gh_command() -> ProcessCommand {
    let mut gh = ProcessCommand::new("gh");
    if let Some(token) = keep_github_token(env_value, &keep_github_token_paths(env_value)) {
        gh.env("GH_TOKEN", token);
    }
    gh
}

fn keep_github_token_paths(env: impl Fn(&str) -> Option<String>) -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = env("CREDENTIALS_DIRECTORY")
        .map(|d| PathBuf::from(d).join("github.token"))
        .into_iter()
        .collect();
    paths.push(PathBuf::from("/run/keep/github.token"));
    paths.extend(env("XDG_RUNTIME_DIR").map(|d| PathBuf::from(d).join("keep/github.token")));
    paths.push(PathBuf::from("/tmp/kt-keep/github.token"));
    paths
}

fn keep_github_token(env: impl Fn(&str) -> Option<String>, paths: &[PathBuf]) -> Option<String> {
    if env("GH_TOKEN").or_else(|| env("GITHUB_TOKEN")).is_some() {
        return None;
    }
    paths.iter().find_map(|p| {
        Some(std::fs::read_to_string(p).ok()?.trim().to_string()).filter(|t| !t.is_empty())
    })
}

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
    Some(
        [
            spawn,
            "submit",
            "--agent",
            SUPERVISOR_AGENT,
            "--session",
            SUPERVISOR_SESSION,
            "--principal",
            PRINCIPAL,
            "--key",
            &format!("friction-analyst-{now_epoch_secs}"),
            "--action",
            &action,
        ]
        .into_iter()
        .map(str::to_string)
        .collect(),
    )
}

fn wake_supervisor(repo: &str, applied: &Applied, now_epoch_secs: i64) -> Result<(), String> {
    let spawn =
        std::env::current_exe().map_or_else(|_| "spawn".to_string(), |e| e.display().to_string());
    let Some(argv) = wake_argv(&spawn, repo, applied, now_epoch_secs) else {
        return Ok(());
    };
    let out = ProcessCommand::new(&argv[0])
        .args(&argv[1..])
        .output()
        .map_err(|e| format!("could not run spawn submit: {e}"))?;
    if out.status.success() {
        return Ok(());
    }
    Err(format!(
        "spawn submit failed: {}",
        String::from_utf8_lossy(&out.stderr).trim()
    ))
}

struct ReportCtx<'a> {
    repo: &'a str,
    config: &'a FrictionAnalystConfig,
    summary: &'a FrictionSummary,
    actions: &'a [FrictionAnalystAction],
    applied: Option<&'a Applied>,
    notified: bool,
    apply: bool,
}

fn report_json(ctx: &ReportCtx<'_>) -> Value {
    json!({
        "repo": ctx.repo,
        "window_hours": ctx.config.window_hours,
        "cooldown_hours": ctx.config.cooldown_hours,
        "min_incidents": ctx.config.min_incidents,
        "min_wasted_secs": ctx.config.min_wasted_secs,
        "apply": ctx.apply,
        "judged_tasks": ctx.summary.judged_tasks,
        "incidents": ctx.summary.incidents,
        "wasted_secs": ctx.summary.wasted_secs,
        "tax_milli": ctx.summary.tax_milli(),
        "actions": ctx.actions,
        "applied": ctx.applied.map(|a| json!({"opened": a.opened, "updated": a.updated, "closed": a.closed})),
        "woke_supervisor": ctx.notified,
    })
}

fn report_text(ctx: &ReportCtx<'_>) -> String {
    use std::fmt::Write as _;
    let mut text = String::new();
    let tax = ctx
        .summary
        .tax_milli()
        .map_or_else(|| "n/a".to_string(), |t| format!("{}.{}%", t / 10, t % 10));
    let _ = writeln!(
        text,
        "friction analyst {} window={}h judged={} incidents={} wasted={}s tax={tax}",
        ctx.repo,
        ctx.config.window_hours,
        ctx.summary.judged_tasks,
        ctx.summary.incidents,
        ctx.summary.wasted_secs
    );
    if ctx.actions.is_empty() {
        text.push_str("  (no bucket crossed the threshold)\n");
    }
    for action in ctx.actions {
        let _ = writeln!(text, "  {}", action_line(action));
    }
    match ctx.applied {
        Some(a) => {
            let _ = writeln!(
                text,
                "applied: opened={} updated={} closed={}",
                a.opened, a.updated, a.closed
            );
        }
        None => text.push_str("dry run: nothing changed (pass --apply to act)\n"),
    }
    if ctx.apply {
        let _ = writeln!(text, "woke supervisor: {}", ctx.notified);
    }
    text
}

fn action_line(action: &FrictionAnalystAction) -> String {
    match action {
        FrictionAnalystAction::CreateIssue {
            bucket,
            incidents,
            wasted_secs,
            ..
        } => {
            format!(
                "create {}: {incidents} incidents, {wasted_secs}s wasted",
                bucket.as_str()
            )
        }
        FrictionAnalystAction::CommentIssue {
            number,
            bucket,
            incidents,
            wasted_secs,
            ..
        } => {
            format!(
                "comment #{number} {}: {incidents} incidents, {wasted_secs}s wasted",
                bucket.as_str()
            )
        }
        FrictionAnalystAction::CloseResolved { number, bucket, .. } => {
            format!(
                "close #{number} {}: resolved in the window",
                bucket.as_str()
            )
        }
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

#[cfg(test)]
mod tests {
    use super::*;
    use spawn_core::grading::FrictionBucketTotal;

    fn mk_summary(top: Vec<FrictionBucketTotal>, judged_tasks: u64) -> FrictionSummary {
        let affected: u64 = top.iter().map(|t| t.affected_tasks).sum();
        FrictionSummary {
            incidents: top.iter().map(|t| t.incidents).sum(),
            affected_tasks: affected,
            judged_affected_tasks: affected,
            wasted_secs: top.iter().map(|t| t.wasted_secs).sum(),
            judged_tasks,
            top,
        }
    }

    #[test]
    fn parsers_and_keep_token_resolution_contract() {
        assert_eq!(parse_window_hours("24"), Ok(24));
        assert_eq!(parse_window_hours(" 1 "), Ok(1));
        for bad in ["0", "forever", &(MAX_WINDOW_HOURS + 1).to_string()] {
            assert!(parse_window_hours(bad).is_err());
        }
        for (slug, ok) in [
            ("thinkseek/spawn", true),
            ("a.b/c-d_e", true),
            ("spawn", false),
            ("a/b/c", false),
            ("/b", false),
            ("a/", false),
            ("a b/c", false),
        ] {
            assert_eq!(is_repo_slug(slug), ok, "{slug}");
        }
        for (ts, want) in [
            ("1970-01-01T00:00:00Z", Some(0)),
            ("2026-12-11T00:00:00Z", Some(1_796_947_200)),
            ("2026-12-11T00:00:00.987Z", Some(1_796_947_200)),
            ("2026-12-11T08:00:00+08:00", Some(1_796_947_200)),
            ("2026-12-10T19:00:00-05:00", Some(1_796_947_200)),
            ("2026-12-11T00:00:00", None),
            ("not a time", None),
            ("2026-13-01T00:00:00Z", None),
            ("2026-12-11T00:00:00+8", None),
        ] {
            assert_eq!(parse_epoch_secs(ts), want, "{ts}");
        }

        let env = |n: &str| match n {
            "CREDENTIALS_DIRECTORY" => Some("/creds".into()),
            "XDG_RUNTIME_DIR" => Some("/run/user/7".into()),
            _ => None,
        };
        assert_eq!(
            keep_github_token_paths(env),
            [
                "/creds/github.token",
                "/run/keep/github.token",
                "/run/user/7/keep/github.token",
                "/tmp/kt-keep/github.token"
            ]
            .map(PathBuf::from)
        );
        assert_eq!(
            keep_github_token_paths(|_| None),
            ["/run/keep/github.token", "/tmp/kt-keep/github.token"].map(PathBuf::from)
        );

        let dir = crate::missions::TempDirGuard::create("spawn-keep-token").unwrap();
        let (missing, blank, first, second) = (
            dir.path.join("m"),
            dir.path.join("b"),
            dir.path.join("1"),
            dir.path.join("2"),
        );
        std::fs::write(&blank, " \n\t\n").unwrap();
        std::fs::write(&first, "  gho_first \n").unwrap();
        std::fs::write(&second, "gho_second").unwrap();
        let paths = [missing.clone(), blank.clone(), first, second.clone()];
        assert_eq!(
            keep_github_token(|_| None, &paths).as_deref(),
            Some("gho_first")
        );
        assert_eq!(
            keep_github_token(|_| None, &[blank.clone(), second]).as_deref(),
            Some("gho_second")
        );
        assert_eq!(keep_github_token(|_| None, &[missing, blank]), None);
        assert_eq!(keep_github_token(|_| None, &[]), None);
        for held in ["GH_TOKEN", "GITHUB_TOKEN"] {
            assert_eq!(
                keep_github_token(|n| (n == held).then(|| "own".into()), &paths),
                None
            );
        }
    }

    #[test]
    fn gh_issue_parsing_actions_apply_and_wake_contract() {
        let json = r#"[
            {"number": 41, "title": "t1", "body": "<!-- spawn-friction:spawn-friction:me/repo:controller_host_fault -->\nrest", "state": "OPEN", "updatedAt": "2026-12-10T00:00:00Z"},
            {"number": 42, "title": "hand", "body": "no marker", "state": "CLOSED", "updatedAt": "2026-12-09T00:00:00Z"},
            {"number": 43, "title": "t2", "body": "<!-- spawn-friction:spawn-friction:me/repo:lease_or_patch_cap -->", "state": "CLOSED", "updatedAt": "2026-12-08T00:00:00Z"}
        ]"#;
        let issues = parse_gh_issue_list(json).unwrap();
        assert_eq!(issues.len(), 2);
        assert_eq!(
            (
                issues[0].number,
                issues[0].state,
                issues[0].updated_at_epoch_secs
            ),
            (41, IssueLifecycle::Open {}, 1_796_860_800)
        );
        assert_eq!(
            (issues[1].number, issues[1].state),
            (43, IssueLifecycle::Closed {})
        );
        for bad in [
            "not json",
            r#"[{"title":"t","body":"<!-- spawn-friction:f -->","state":"OPEN","updatedAt":"2026-12-10T00:00:00Z"}]"#,
            r#"[{"number":1,"title":"t","body":"<!-- spawn-friction:f -->","state":"OPEN","updatedAt":"later"}]"#,
            r#"[{"number":1,"title":"t","body":"<!-- spawn-friction:f -->","state":"MERGED","updatedAt":"2026-12-10T00:00:00Z"}]"#,
        ] {
            assert!(parse_gh_issue_list(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn actions_apply_and_wake_argv_contract() {
        let bucket = FrictionBucket::PromptSafetyTrip {};
        let actions = vec![
            FrictionAnalystAction::CreateIssue {
                bucket,
                fingerprint: "f1".into(),
                title: "t".into(),
                body: "b".into(),
                incidents: 3,
                wasted_secs: 700,
                tax_milli: 200,
            },
            FrictionAnalystAction::Skip {
                bucket,
                fingerprint: "f2".into(),
                reason: FrictionSkipReason::InCooldown {},
            },
            FrictionAnalystAction::CommentIssue {
                number: 41,
                bucket,
                fingerprint: "f3".into(),
                body: "c".into(),
                incidents: 3,
                wasted_secs: 700,
                tax_milli: 200,
            },
            FrictionAnalystAction::CloseResolved {
                number: 9,
                bucket,
                fingerprint: "f4".into(),
                comment: "done".into(),
            },
        ];
        assert_eq!(
            gh_argv("me/repo", &actions[0]).unwrap(),
            [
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
        assert_eq!(gh_argv("me/repo", &actions[1]), None);
        assert_eq!(
            gh_argv("me/repo", &actions[2]).unwrap(),
            ["issue", "comment", "41", "--repo", "me/repo", "--body", "c"]
        );
        assert_eq!(
            gh_argv("me/repo", &actions[3]).unwrap(),
            [
                "issue",
                "close",
                "9",
                "--repo",
                "me/repo",
                "--comment",
                "done"
            ]
        );

        let mut ran = Vec::new();
        let applied = apply_actions("me/repo", &actions, |a| {
            ran.push(a.to_vec());
            Ok(())
        })
        .unwrap();
        assert_eq!(
            applied,
            Applied {
                opened: 1,
                updated: 1,
                closed: 1
            }
        );
        assert_eq!(
            ran.iter().map(|v| v[1].as_str()).collect::<Vec<_>>(),
            ["create", "comment", "close"]
        );
        assert_eq!(
            apply_actions("me/repo", &actions, |_| Err("gh down".into())),
            Err("gh down".into())
        );
    }

    #[test]
    fn wake_argv_contract() {
        assert_eq!(wake_argv("spawn", "me/repo", &Applied::default(), 10), None);
        let argv = wake_argv(
            "/usr/bin/spawn",
            "me/repo",
            &Applied {
                opened: 1,
                updated: 2,
                closed: 3,
            },
            1_800_000_000,
        )
        .unwrap();
        let picked = [&argv[0], &argv[1], &argv[3], &argv[5], &argv[7], &argv[9]];
        assert_eq!(
            picked,
            [
                "/usr/bin/spawn",
                "submit",
                "agent_supervisor",
                "session_supervisor",
                "spawn-friction-analyst",
                "friction-analyst-1800000000"
            ]
        );
        let action: Value = serde_json::from_str(&argv[11]).unwrap();
        assert_eq!(action["type"], "input");
        assert_eq!(
            action["text"],
            "[friction-analyst] 1 issue(s) opened and 2 updated for me/repo; see `gh issue list --repo me/repo --label friction-analyst --state open`."
        );
        assert!(!argv.iter().any(|w| w.contains("TOKEN")));
    }

    #[test]
    fn reports_are_deterministic_for_active_and_empty_windows() {
        let config = FrictionAnalystConfig::default();
        let sum = mk_summary(
            vec![FrictionBucketTotal {
                bucket: FrictionBucket::ControllerHostFault {},
                incidents: 4,
                affected_tasks: 2,
                wasted_secs: 900,
            }],
            8,
        );
        let actions = vec![FrictionAnalystAction::CreateIssue {
            bucket: FrictionBucket::ControllerHostFault {},
            fingerprint: "spawn-friction:me/repo:controller_host_fault".into(),
            title: "t".into(),
            body: "b".into(),
            incidents: 4,
            wasted_secs: 900,
            tax_milli: 250,
        }];
        let dry = ReportCtx {
            repo: "me/repo",
            config: &config,
            summary: &sum,
            actions: &actions,
            applied: None,
            notified: false,
            apply: false,
        };
        let text = report_text(&dry);
        for needle in [
            "friction analyst me/repo window=24h judged=8 incidents=4",
            "tax=25.0%",
            "create controller_host_fault: 4 incidents, 900s wasted",
            "dry run: nothing changed",
        ] {
            assert!(text.contains(needle), "{text}");
        }
        let j = report_json(&dry);
        assert_eq!(j["repo"], "me/repo");
        assert_eq!(j["window_hours"], 24);
        assert_eq!(j["tax_milli"], 250);
        assert!(j["apply"] == false && j["applied"].is_null() && j["woke_supervisor"] == false);

        let applied = Applied {
            opened: 1,
            updated: 0,
            closed: 0,
        };
        let live = ReportCtx {
            applied: Some(&applied),
            notified: true,
            apply: true,
            ..dry
        };
        let lj = report_json(&live);
        assert!(lj["applied"]["opened"] == 1 && lj["woke_supervisor"] == true);

        let empty_sum = mk_summary(Vec::new(), 0);
        let empty = ReportCtx {
            summary: &empty_sum,
            actions: &[],
            ..dry
        };
        assert!(report_text(&empty).contains("(no bucket crossed the threshold)"));
    }
}

//! `spawn ack <command id> done|declined [<why>]` and dispatcher ack/report collection.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use spawn_host::agent_files;
use spawn_host::tree_path::TreePath;
use spawn_postgres::{AckRecord, PostgresStore};

use crate::dispatch::Facts;

pub(crate) const ACKS: &str = ".spawn/acks";
const ACK_LIMIT: u64 = 64 * 1024;
const WHY_CHARS: usize = 2000;
const REPORTS_BACK_MS: i64 = 86_400_000;
pub(crate) const USAGE: &str = "usage: spawn ack <command id> done|declined [<why>]";

static REPORTS_ANSWERED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Ack {
    pub(crate) command_id: i64,
    pub(crate) outcome: String,
    pub(crate) why: Option<String>,
}

pub(crate) fn parse(words: &[String]) -> Result<Ack, String> {
    let (text, rest) = words
        .split_first()
        .ok_or_else(|| format!("no message id; {USAGE}"))?;
    let command_id = text
        .parse::<i64>()
        .ok()
        .filter(|id| *id > 0 && id.to_string() == *text)
        .ok_or_else(|| format!("{text}: not a message id (a command id, a number); {USAGE}"))?;
    let (outcome, why) = rest
        .split_first()
        .ok_or_else(|| format!("no outcome (done or declined); {USAGE}"))?;
    if outcome != "done" && outcome != "declined" {
        return Err(format!(
            "{outcome}: the outcome is done or declined; {USAGE}"
        ));
    }
    let joined = why.join(" ");
    let trimmed = joined.trim();
    let why = (!trimmed.is_empty()).then(|| trimmed.chars().take(WHY_CHARS).collect::<String>());
    if outcome == "declined" && why.is_none() {
        return Err(format!(
            "a decline says why: spawn ack {command_id} declined <why>"
        ));
    }
    Ok(Ack {
        command_id,
        outcome: outcome.clone(),
        why,
    })
}

fn pane_workspace(env: &dyn Fn(&str) -> Option<String>) -> Result<PathBuf, String> {
    let outside =
        |what: &str| format!("spawn ack runs in an agent's own pane: {what}; nothing was recorded");
    let agent = env("SPAWN_AGENT_ID")
        .filter(|a| !a.is_empty())
        .ok_or_else(|| outside("SPAWN_AGENT_ID is not set"))?;
    env("SPAWN_EXECUTION_ID")
        .filter(|e| !e.is_empty())
        .ok_or_else(|| outside("SPAWN_EXECUTION_ID is not set"))?;
    let workspace = env("SPAWN_WORKSPACE")
        .filter(|w| !w.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| {
            outside("SPAWN_WORKSPACE is not set (an engine started before `spawn ack` existed)")
        })?;
    if !workspace.is_absolute() || !workspace.is_dir() {
        return Err(outside(&format!(
            "SPAWN_WORKSPACE {} is not a directory",
            workspace.display()
        )));
    }
    let canonical_match = env("SPAWN_SANDBOX_CANONICAL_WORKSPACE")
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty() && !v.eq_ignore_ascii_case("off"))
        .is_some_and(|canonical| workspace == Path::new(canonical));
    if !canonical_match && workspace.file_name().and_then(|n| n.to_str()) != Some(agent.as_str()) {
        return Err(outside(&format!(
            "SPAWN_WORKSPACE {} is not {agent}'s workspace",
            workspace.display()
        )));
    }
    Ok(workspace)
}

fn write(workspace: &Path, ack: &Ack) -> Result<PathBuf, String> {
    let dir = workspace.join(ACKS);
    std::fs::create_dir_all(&dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let name = format!("{nanos:024}-{}.json", std::process::id());
    let (hidden, path) = (dir.join(format!(".{name}")), dir.join(&name));
    let bytes = serde_json::to_vec(ack).map_err(|e| e.to_string())?;
    std::fs::write(&hidden, bytes).map_err(|e| format!("write {}: {e}", hidden.display()))?;
    std::fs::rename(&hidden, &path).map_err(|e| {
        let _ = std::fs::remove_file(&hidden);
        format!("move {} into place: {e}", hidden.display())
    })?;
    Ok(path)
}

pub(crate) fn command(words: &[String]) -> Result<i32, String> {
    let ack = parse(words)?;
    let workspace = pane_workspace(&crate::config::process_env_for_config)?;
    write(&workspace, &ack)?;
    println!(
        "spawn: ack of message #{} ({}) taken; the loop records it",
        ack.command_id, ack.outcome
    );
    Ok(0)
}

pub(crate) fn collect(store: &PostgresStore, rows: &[Facts], root: &Path) -> Vec<String> {
    let mut lines = Vec::new();
    let mut agents: Vec<&str> = rows.iter().map(|f| f.agent_id.as_str()).collect();
    agents.sort_unstable();
    agents.dedup();
    for agent in agents {
        let workspace = root.join(agent);
        let mut names = match agent_files::list(&workspace, &TreePath::from(ACKS)) {
            Ok(names) => names,
            Err(error) => {
                lines.push(format!("ack: {agent}: {error}"));
                continue;
            }
        };
        names.retain(|n| !n.starts_with(b".") && n.ends_with(b".json"));
        names.sort();
        for name in names {
            let Ok(name) = String::from_utf8(name) else {
                continue;
            };
            let path = TreePath::from(format!("{ACKS}/{name}").as_str());
            match one(store, agent, &workspace, &path) {
                Ok(line) => {
                    lines.push(line);
                    let _ = agent_files::remove(&workspace, &path);
                }
                Err(error) => lines.push(format!("ack: {agent}: {name}: {error}")),
            }
        }
    }
    lines
}

fn one(
    store: &PostgresStore,
    agent: &str,
    workspace: &Path,
    path: &TreePath,
) -> Result<String, String> {
    let bytes = match agent_files::read_regular(workspace, path, ACK_LIMIT) {
        Ok(Some((bytes, _, false))) => bytes,
        Ok(Some((_, _, true))) => return Ok(format!("ack: {agent}: {path} is too long; ignored")),
        Ok(None) => return Ok(format!("ack: {agent}: {path} is gone")),
        Err(error) => return Ok(format!("ack: {agent}: {path}: {error}; ignored")),
    };
    let ack = match serde_json::from_slice::<Ack>(&bytes) {
        Ok(ack) if ack.outcome == "done" || ack.outcome == "declined" => ack,
        Ok(ack) => {
            return Ok(format!(
                "ack: {agent}: {path}: outcome {} is not done or declined; ignored",
                ack.outcome
            ));
        }
        Err(error) => return Ok(format!("ack: {agent}: {path} is no ack ({error}); ignored")),
    };
    if ack.outcome == "declined" && ack.why.as_deref().is_none_or(|w| w.trim().is_empty()) {
        return Ok(format!(
            "ack: {agent}: message #{} declined with no why; ignored",
            ack.command_id
        ));
    }
    let why = ack
        .why
        .as_deref()
        .map(|w| w.chars().take(WHY_CHARS).collect::<String>());
    match store
        .record_ack(agent, ack.command_id, &ack.outcome, why.as_deref())
        .map_err(|e| e.to_string())?
    {
        AckRecord::Recorded { session_id } => Ok(format!(
            "ack: message #{} {} by {agent} ({session_id})",
            ack.command_id, ack.outcome
        )),
        AckRecord::Answered => Ok(format!(
            "ack: message #{} was answered before; {agent}'s {} recorded nothing",
            ack.command_id, ack.outcome
        )),
        AckRecord::Refused(why) => Ok(format!(
            "ack: {agent}'s ack of message #{} recorded nothing: {why}",
            ack.command_id
        )),
    }
}

pub(crate) fn report_outcome(report: &str) -> Option<(&'static str, Option<String>)> {
    let mut lines = report.lines();
    lines.find(|l| {
        l.trim()
            .trim_start_matches('#')
            .trim()
            .eq_ignore_ascii_case("outcome")
    })?;
    let line = lines.map(str::trim).find(|l| !l.is_empty())?;
    let word: String = line
        .trim_start_matches(['*', '_', '`', '-', ' '])
        .chars()
        .take_while(char::is_ascii_alphabetic)
        .collect::<String>()
        .to_ascii_lowercase();
    match word.as_str() {
        "done" => Some(("done", None)),
        "blocked" | "failed" => Some((
            "declined",
            Some(line.chars().take(WHY_CHARS).collect::<String>()),
        )),
        _ => None,
    }
}

pub(crate) fn report_answers(store: &PostgresStore, first: bool, now_ms: i64) -> Vec<String> {
    let since = if first { 0 } else { now_ms - REPORTS_BACK_MS };
    let pending = match store.report_answers(since) {
        Ok(p) => p,
        Err(e) => return vec![format!("ack: reports' answers: {e}")],
    };
    let mut lines = Vec::new();
    for answer in pending {
        let Some((outcome, why)) = report_outcome(&answer.report) else {
            continue;
        };
        match store.record_report_answer(answer.command_id, outcome, why.as_deref()) {
            Ok(AckRecord::Recorded { .. }) => lines.push(format!(
                "ack: task #{}'s report answers its delivery, message #{}: {outcome}",
                answer.task, answer.command_id
            )),
            Ok(_) => {}
            Err(e) => lines.push(format!(
                "ack: task #{}'s report, message #{}: {e}",
                answer.task, answer.command_id
            )),
        }
    }
    lines
}

pub(crate) fn answers(
    store: &PostgresStore,
    rows: &[Facts],
    root: Option<&Path>,
    now_ms: i64,
) -> Vec<String> {
    let mut lines = root.map_or_else(Vec::new, |r| collect(store, rows, r));
    let first = !REPORTS_ANSWERED.swap(true, std::sync::atomic::Ordering::Relaxed);
    lines.extend(report_answers(store, first, now_ms));
    lines
}

#[cfg(test)]
mod tests {
    #![allow(clippy::disallowed_methods)]
    use super::*;

    struct Scratch(PathBuf);
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn words(text: &str) -> Vec<String> {
        text.split_whitespace().map(str::to_string).collect()
    }

    fn given(pairs: &[(&'static str, String)]) -> impl Fn(&str) -> Option<String> {
        let owned = pairs.to_vec();
        move |k: &str| owned.iter().find(|(n, _)| *n == k).map(|(_, v)| v.clone())
    }

    #[test]
    fn ack_parse_workspace_write_and_report_outcome_contract() {
        assert_eq!(
            parse(&words("12 done")),
            Ok(Ack {
                command_id: 12,
                outcome: "done".into(),
                why: None
            })
        );
        assert_eq!(
            parse(&words("12 done all of it")).map(|a| a.why),
            Ok(Some("all of it".into()))
        );
        assert_eq!(
            parse(&words("7 declined busy elsewhere")),
            Ok(Ack {
                command_id: 7,
                outcome: "declined".into(),
                why: Some("busy elsewhere".into())
            })
        );
        for bad in [
            "",
            "done",
            "x1 done",
            "0 done",
            "-3 done",
            "007 done",
            "12",
            "12 maybe",
            "12 declined",
            "12 Done",
        ] {
            assert!(parse(&words(bad)).is_err(), "{bad:?}");
        }

        let root = Scratch(std::env::temp_dir().join(format!("spawn-ack-{}", std::process::id())));
        let ws = root.0.join("agent_worker_a_1");
        let canonical = root.0.join("workspace");
        std::fs::create_dir_all(ws.join("sub")).unwrap();
        std::fs::create_dir_all(&canonical).unwrap();
        let pane = [
            ("SPAWN_AGENT_ID", "agent_worker_a_1".into()),
            ("SPAWN_EXECUTION_ID", "exec_1".into()),
            ("SPAWN_WORKSPACE", ws.display().to_string()),
        ];
        assert_eq!(pane_workspace(&given(&pane)), Ok(ws.clone()));
        assert!(pane_workspace(&given(&[])).is_err());
        assert!(
            pane_workspace(&given(&[
                ("SPAWN_AGENT_ID", "agent_worker_b_2".into()),
                pane[1].clone(),
                pane[2].clone()
            ]))
            .is_err()
        );
        assert!(pane_workspace(&given(&pane[..2])).is_err());
        assert!(
            pane_workspace(&given(&[
                pane[0].clone(),
                pane[1].clone(),
                ("SPAWN_WORKSPACE", root.0.join("gone").display().to_string())
            ]))
            .is_err()
        );
        assert_eq!(
            pane_workspace(&given(&[
                pane[0].clone(),
                pane[1].clone(),
                ("SPAWN_WORKSPACE", canonical.display().to_string()),
                (
                    "SPAWN_SANDBOX_CANONICAL_WORKSPACE",
                    canonical.display().to_string()
                )
            ])),
            Ok(canonical.clone())
        );
        assert!(
            pane_workspace(&given(&[
                pane[0].clone(),
                pane[1].clone(),
                ("SPAWN_WORKSPACE", canonical.display().to_string()),
                (
                    "SPAWN_SANDBOX_CANONICAL_WORKSPACE",
                    root.0.join("other").display().to_string()
                )
            ]))
            .is_err()
        );

        let ack = parse(&words("5 declined not now")).unwrap();
        let written = write(&ws, &ack).unwrap();
        assert_eq!(
            agent_files::list(&ws, &TreePath::from(ACKS)).unwrap().len(),
            1
        );
        assert_eq!(written.parent(), Some(ws.join(ACKS).as_path()));
        assert_eq!(
            serde_json::from_slice::<Ack>(&std::fs::read(&written).unwrap()).unwrap(),
            ack
        );
    }

    #[test]
    fn ack_report_outcome_contract() {
        assert_eq!(
            report_outcome("## Outcome\ndone: all of it\n## What changed\n"),
            Some(("done", None))
        );
        assert_eq!(
            report_outcome("## Outcome\n\n**Done** in one line\n"),
            Some(("done", None))
        );
        assert_eq!(
            report_outcome("## Outcome\nblocked: bb has no access\n"),
            Some(("declined", Some("blocked: bb has no access".into())))
        );
        assert_eq!(
            report_outcome("## Outcome\nfailed — the build broke\n").map(|(o, _)| o),
            Some("declined")
        );
        assert_eq!(report_outcome("## Outcome\npartly\n"), None);
        assert_eq!(report_outcome("no outcome at all"), None);
    }

    #[test]
    fn the_loop_records_an_ack_from_the_workspace_that_holds_it() {
        let url = std::env::var("SPAWN_TEST_DATABASE_URL").expect("SPAWN_TEST_DATABASE_URL");
        let schema = spawn_postgres::testing::TestSchema::new("acks");
        let store = PostgresStore::connect_in_schema_with_options(
            &url,
            &schema,
            &spawn_postgres::testing::test_connect_options(),
        )
        .unwrap();
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.subsec_nanos());
        let root = Scratch(
            std::env::temp_dir().join(format!("spawn-acks-{}-{nanos:x}", std::process::id())),
        );
        let sep = if url.contains('?') { '&' } else { '?' };
        let mut client = postgres::Client::connect(
            &format!("{url}{sep}options=-csearch_path%3D{schema}"),
            postgres::NoTls,
        )
        .unwrap();
        let mut submit = |agent: &str, key: &str| -> i64 {
            client
                .query_one(
                    "insert into spawn_commands (principal, idempotency_key, agent_id, session_id, action, state, succeeded, created_at_ms, finished_at_ms) \
                     values ('bb', $1, $2, replace($2, 'agent_', 'session_'), '{\"type\":\"input\",\"text\":\"x\"}', 'finished', true, spawn_now_ms(), spawn_now_ms()) returning id",
                    &[&key, &agent],
                )
                .unwrap()
                .get(0)
        };
        let (mine, theirs) = (
            submit("agent_worker_a_1", "bb-a"),
            submit("agent_worker_b_2", "bb-b"),
        );
        let a = root.0.join("agent_worker_a_1");
        std::fs::create_dir_all(&a).unwrap();
        for text in [
            format!("{mine} done"),
            format!("{theirs} done"),
            format!("{mine} declined too late"),
        ] {
            write(&a, &parse(&words(&text)).unwrap()).unwrap();
        }
        let rows: Vec<Facts> = serde_json::from_value(serde_json::json!([
            {"session_id": "session_worker_a_1", "agent_id": "agent_worker_a_1"},
            {"session_id": "session_worker_b_2", "agent_id": "agent_worker_b_2"},
        ]))
        .unwrap();
        let lines = collect(&store, &rows, &root.0);
        assert_eq!(lines.len(), 3, "{lines:?}");
        assert!(lines[0].contains(&format!("message #{mine} done by agent_worker_a_1")));
        assert!(lines[1].contains("recorded nothing") && lines[2].contains("answered before"));
        assert!(
            agent_files::list(&a, &TreePath::from(ACKS))
                .unwrap()
                .is_empty()
        );
        let acted: Vec<(String, serde_json::Value)> = client
            .query("select session_id, kind -> 'detail' from spawn_events where event_name = 'message.acted'", &[])
            .unwrap()
            .iter()
            .map(|r| (r.get(0), r.get(1)))
            .collect();
        assert_eq!(
            acted,
            vec![(
                "session_worker_a_1".into(),
                serde_json::json!({"command_id": mine, "outcome": "done", "why": null})
            )]
        );
        assert!(collect(&store, &rows, &root.0).is_empty());
    }
}

//! Transcript archive cost backfill (`<root>/.transcripts/<agent>/<native>[.<n>].jsonl`).

use std::collections::BTreeMap;
use std::io::BufRead;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use spawn_core::event::EventKind;
use spawn_core::port::StoreError;
use spawn_postgres::{ArchiveCounted, ArchiveFile, ArchiveState, ArchivedMessage, PostgresStore};

use super::{Prices, plural, spawn_worker};

pub(crate) const BATCH: usize = 200;
const RECHECKS: usize = 4;

pub(crate) fn start(root: Option<&Path>, prices: &Prices) {
    let Some(root) = root else { return };
    let archive = root.join(spawn_host::TRANSCRIPT_DIRECTORY);
    let prices = prices.clone();
    spawn_worker("cost-archive", "cost archive", false, None, move |store| {
        count(store, &archive, &prices)
    });
}

pub(crate) fn count(store: &PostgresStore, archive: &Path, prices: &Prices) -> Vec<String> {
    count_with(store, archive, prices, |names| {
        store.cost_archive_state(names)
    })
}

struct Skipped {
    agent: String,
    directory: PathBuf,
    messages: i64,
}

fn count_with(
    store: &PostgresStore,
    archive: &Path,
    prices: &Prices,
    mut state_of: impl FnMut(&[String]) -> Result<ArchiveState, StoreError>,
) -> Vec<String> {
    let mut lines = Vec::new();
    let agents = agents(archive);
    let names: Vec<String> = agents.iter().map(|(a, _)| a.clone()).collect();
    let state = match state_of(&names) {
        Ok(s) => s,
        Err(error) => {
            lines.push(format!("cost: archive: reading its marks: {error}"));
            return lines;
        }
    };
    let mut tally = Tally::default();
    let mut skipped: Vec<Skipped> = Vec::new();
    for (agent, directory) in agents {
        let marked = state.marks.get(&agent).map_or(&[][..], Vec::as_slice);
        let counted = files(&directory).and_then(|now| match plan(&now, marked, &state, &agent) {
            Plan::Unchanged => Ok(ArchiveCounted::default()),
            Plan::NoExecution => {
                let (messages, read) = unplaced(&directory, &now);
                if messages == 0 {
                    store
                        .cost_archive_mark(&agent, &read)
                        .map_err(|e| format!("marking its files: {e}"))?;
                } else {
                    skipped.push(Skipped {
                        agent: agent.clone(),
                        directory: directory.clone(),
                        messages,
                    });
                }
                Ok(ArchiveCounted::default())
            }
            Plan::Record => {
                record_agent(store, &agent, &directory, &now, prices, &mut tally.longest)
            }
        });
        tally.add(counted, &agent, &mut lines);
    }
    for _ in 0..RECHECKS {
        if skipped.is_empty() {
            break;
        }
        let names: Vec<String> = skipped.iter().map(|s| s.agent.clone()).collect();
        let again = match state_of(&names) {
            Ok(a) => a,
            Err(error) => {
                lines.push(format!("cost: archive: reading its marks again: {error}"));
                break;
            }
        };
        let (placed, still): (Vec<_>, Vec<_>) = skipped
            .into_iter()
            .partition(|s| again.executed.contains(&s.agent));
        skipped = still;
        if placed.is_empty() {
            break;
        }
        for one in placed {
            let counted = files(&one.directory).and_then(|now| {
                record_agent(
                    store,
                    &one.agent,
                    &one.directory,
                    &now,
                    prices,
                    &mut tally.longest,
                )
            });
            tally.add(counted, &one.agent, &mut lines);
        }
    }
    for one in skipped {
        tally.add(
            Ok(ArchiveCounted {
                counted: 0,
                unplaced: one.messages,
            }),
            &one.agent,
            &mut lines,
        );
    }
    tally.say(&mut lines);
    lines
}

#[derive(Default)]
struct Tally {
    total: ArchiveCounted,
    unplaced_agents: usize,
    longest: Option<Duration>,
}

impl Tally {
    fn add(
        &mut self,
        counted: Result<ArchiveCounted, String>,
        agent: &str,
        lines: &mut Vec<String>,
    ) {
        match counted {
            Ok(c) => {
                self.total.counted += c.counted;
                self.total.unplaced += c.unplaced;
                if c.unplaced > 0 {
                    self.unplaced_agents += 1;
                }
            }
            Err(error) => lines.push(format!("cost: archive of {agent}: {error}")),
        }
    }

    fn say(&self, lines: &mut Vec<String>) {
        if self.total.counted > 0 {
            lines.push(format!(
                "cost: counted {} archived model call{}",
                self.total.counted,
                plural(self.total.counted)
            ));
        }
        if self.total.unplaced > 0 {
            lines.push(format!(
                "cost: skipped {} archived model call{} of {} agent{} with no recorded execution",
                self.total.unplaced,
                plural(self.total.unplaced),
                self.unplaced_agents,
                if self.unplaced_agents == 1 { "" } else { "s" }
            ));
        }
        if let Some(longest) = self.longest {
            lines.push(format!(
                "cost: archive: the longest call to the store took {} ms",
                longest.as_millis()
            ));
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Plan {
    Unchanged,
    NoExecution,
    Record,
}

fn plan(now: &[ArchiveFile], marked: &[ArchiveFile], state: &ArchiveState, agent: &str) -> Plan {
    if now == marked {
        Plan::Unchanged
    } else if state.executed.contains(agent) {
        Plan::Record
    } else {
        Plan::NoExecution
    }
}

fn fold_agent_files(
    directory: &Path,
    files: &[ArchiveFile],
) -> (BTreeMap<String, Folded>, Vec<ArchiveFile>) {
    let mut messages = BTreeMap::new();
    let mut read = Vec::with_capacity(files.len());
    for file in files {
        if fold_file(&directory.join(&file.file), &mut messages).is_ok() {
            read.push(file.clone());
        }
    }
    (messages, read)
}

fn unplaced(directory: &Path, files: &[ArchiveFile]) -> (i64, Vec<ArchiveFile>) {
    let (messages, read) = fold_agent_files(directory, files);
    let valid = messages
        .iter()
        .filter(|(id, f)| !id.is_empty() && !f.model.is_empty())
        .count();
    (i64::try_from(valid).unwrap_or(i64::MAX), read)
}

fn record_agent(
    store: &PostgresStore,
    agent: &str,
    directory: &Path,
    now: &[ArchiveFile],
    prices: &Prices,
    longest: &mut Option<Duration>,
) -> Result<ArchiveCounted, String> {
    let (messages, read) = fold_agent_files(directory, now);
    let messages: Vec<ArchivedMessage> = messages
        .into_iter()
        .map(|(id, f)| f.message(agent, id))
        .collect();
    let mut counted = ArchiveCounted::default();
    for batch in messages.chunks(BATCH) {
        let started = Instant::now();
        let done = store
            .cost_archive_record(prices.as_value(), batch)
            .map_err(|e| format!("recording its messages: {e}"))?;
        let took = started.elapsed();
        *longest = Some(longest.map_or(took, |was| was.max(took)));
        counted.counted += done.counted;
        counted.unplaced += done.unplaced;
    }
    if counted.unplaced == 0 {
        store
            .cost_archive_mark(agent, &read)
            .map_err(|e| format!("marking its files: {e}"))?;
    }
    Ok(counted)
}

pub(crate) fn plain(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

pub(crate) fn copy_file(name: &str) -> bool {
    let Some(stem) = name.strip_suffix(".jsonl") else {
        return false;
    };
    match stem.rsplit_once('.') {
        Some((native, copy)) => {
            plain(native) && !copy.is_empty() && copy.bytes().all(|b| b.is_ascii_digit())
        }
        None => plain(stem),
    }
}

fn agents(archive: &Path) -> Vec<(String, PathBuf)> {
    let Ok(entries) = std::fs::read_dir(archive) else {
        return Vec::new();
    };
    let mut found: Vec<_> = entries
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|k| k.is_dir()))
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            plain(&name).then(|| (name, e.path()))
        })
        .collect();
    found.sort();
    found
}

fn files(directory: &Path) -> Result<Vec<ArchiveFile>, String> {
    let entries =
        std::fs::read_dir(directory).map_err(|e| format!("list {}: {e}", directory.display()))?;
    let mut found: Vec<_> = entries
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            if !copy_file(&name) {
                return None;
            }
            let meta = std::fs::symlink_metadata(e.path()).ok()?;
            if !meta.file_type().is_file() {
                return None;
            }
            let modified_ms = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX));
            Some(ArchiveFile {
                file: name,
                length: i64::try_from(meta.len()).unwrap_or(i64::MAX),
                modified_ms,
            })
        })
        .collect();
    found.sort_by(|l, r| l.file.cmp(&r.file));
    Ok(found)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Folded {
    at_ms: i64,
    model: String,
    usage: [u64; 4],
}

impl Folded {
    fn total(usage: &[u64; 4]) -> u64 {
        usage.iter().fold(0_u64, |sum, c| sum.saturating_add(*c))
    }

    fn fold(&mut self, other: Folded) {
        if other.at_ms < self.at_ms {
            self.at_ms = other.at_ms;
            self.model = other.model;
        }
        if Self::total(&other.usage) > Self::total(&self.usage) {
            self.usage = other.usage;
        }
    }

    fn message(self, agent: &str, id: String) -> ArchivedMessage {
        let c = |v: u64| i64::try_from(v).unwrap_or(i64::MAX);
        let [input, output, cache_write, cache_read] = self.usage;
        ArchivedMessage {
            agent_id: agent.to_string(),
            message_id: id,
            model: self.model,
            at_ms: self.at_ms,
            input: c(input),
            output: c(output),
            cache_write: c(cache_write),
            cache_read: c(cache_read),
        }
    }
}

fn line_message(line: &[u8]) -> Option<(String, Folded)> {
    let text = std::str::from_utf8(line).ok()?;
    match spawn_core::ingest::claude_usage(text.trim_end())?.kind {
        EventKind::ModelUsage {
            message_id,
            model,
            at_ms,
            input_tokens,
            output_tokens,
            cache_write_tokens,
            cache_read_tokens,
        } => Some((
            message_id,
            Folded {
                at_ms,
                model,
                usage: [
                    input_tokens,
                    output_tokens,
                    cache_write_tokens,
                    cache_read_tokens,
                ],
            },
        )),
        _ => None,
    }
}

fn line_message_with(
    line: &[u8],
    cursor: &mut spawn_core::driver::LineCursor,
    codex_model: &mut Option<String>,
) -> Option<(String, Folded)> {
    if let Some(hit) = line_message(line) {
        return Some(hit);
    }
    let text = std::str::from_utf8(line).ok()?.trim_end();
    if text.contains("\"turn_context\"")
        && let Ok(val) = serde_json::from_str::<serde_json::Value>(text)
        && let Some(m) = val
            .pointer("/payload/model")
            .and_then(serde_json::Value::as_str)
            .filter(|m| !m.trim().is_empty())
    {
        *codex_model = Some(m.trim().to_string());
        return None;
    }
    let events = if text.contains("\"PLANNER_RESPONSE\"") {
        spawn_core::ingest::agy_line(text, cursor)
    } else if text.contains("\"token_count\"") || text.contains("\"turn.completed\"") {
        spawn_core::driver::codex_line(text, cursor).events
    } else {
        return None;
    };
    events.into_iter().find_map(|n| match n.kind {
        EventKind::ModelUsage {
            message_id,
            model,
            at_ms,
            input_tokens,
            output_tokens,
            cache_write_tokens,
            cache_read_tokens,
        } => {
            let resolved_model = if model == "codex" {
                codex_model.clone().unwrap_or(model)
            } else {
                model
            };
            let normalized_input =
                if text.contains("\"token_count\"") || text.contains("\"turn.completed\"") {
                    input_tokens.saturating_sub(cache_read_tokens)
                } else {
                    input_tokens
                };
            Some((
                message_id,
                Folded {
                    at_ms,
                    model: resolved_model,
                    usage: [
                        normalized_input,
                        output_tokens,
                        cache_write_tokens,
                        cache_read_tokens,
                    ],
                },
            ))
        }
        _ => None,
    })
}

fn fold_file(path: &Path, messages: &mut BTreeMap<String, Folded>) -> Result<(), String> {
    let file = std::fs::File::open(path).map_err(|e| format!("open {}: {e}", path.display()))?;
    let mut reader = std::io::BufReader::new(file);
    let mut bytes = Vec::new();
    let native = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("archive")
        .to_string();
    let mut cursor = spawn_core::driver::LineCursor {
        native,
        ..Default::default()
    };
    let mut codex_model = None;
    loop {
        bytes.clear();
        if reader
            .read_until(b'\n', &mut bytes)
            .map_err(|e| format!("read {}: {e}", path.display()))?
            == 0
        {
            return Ok(());
        }
        if let Some((id, folded)) = line_message_with(&bytes, &mut cursor, &mut codex_model) {
            messages
                .entry(id)
                .and_modify(|h| h.fold(folded.clone()))
                .or_insert(folded);
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::disallowed_methods)]
    use super::*;
    use serde_json::json;

    use crate::test_scratch::TestScratch as Scratch;

    fn scratch(case: &str) -> Scratch {
        Scratch::new("cost-archive", case)
    }

    fn line(id: &str, model: &str, at: &str, [i, o, cw, cr]: [u64; 4]) -> String {
        format!(
            "{}\n",
            json!({
                "type": "assistant", "timestamp": at,
                "message": {"id": id, "model": model, "role": "assistant",
                    "usage": {"input_tokens": i, "output_tokens": o, "cache_creation_input_tokens": cw, "cache_read_input_tokens": cr}}
            })
        )
    }

    fn marked(name: &str, length: i64) -> ArchiveFile {
        ArchiveFile {
            file: name.into(),
            length,
            modified_ms: 7,
        }
    }

    fn owner(url: &str, schema: &str) -> postgres::Client {
        let sep = if url.contains('?') { '&' } else { '?' };
        postgres::Client::connect(
            &format!("{url}{sep}options=-csearch_path%3D{schema}"),
            postgres::NoTls,
        )
        .unwrap()
    }

    fn started(client: &mut postgres::Client, agent: &str, execution: &str, at_ms: i64) {
        client
            .execute(
                "insert into spawn_events (agent_id, session_id, execution_id, source, source_event_id, kind, session_seq, recorded_at_ms)
                 values ($1, replace($1, 'agent_', 'session_'), $2, 'bridge', 'start-' || $2,
                         jsonb_build_object('name', 'execution.started', 'detail', '{}'::jsonb),
                         (select coalesce(max(session_seq), 0) + 1 from spawn_events where session_id = replace($1, 'agent_', 'session_')), $3)",
                &[&agent, &execution, &at_ms],
            )
            .unwrap();
    }

    fn rows(client: &mut postgres::Client) -> Vec<(String, String, i64, i64, String)> {
        client
            .query("select message_id, execution_id, at_ms, input_tokens + output_tokens, model from spawn_cost_messages order by message_id", &[])
            .unwrap()
            .iter()
            .map(|r| (r.get(0), r.get(1), r.get(2), r.get(3), r.get(4)))
            .collect()
    }

    fn timed(lines: Vec<String>) -> (Vec<String>, bool) {
        let (said, rest): (Vec<_>, Vec<_>) = lines
            .into_iter()
            .partition(|l| l.starts_with("cost: archive: the longest call to the store took "));
        (rest, said.len() == 1)
    }

    fn archive_of_two(root: &Path) -> PathBuf {
        let (worker, stranger) = (root.join("agent_w_1"), root.join("agent_none_2"));
        std::fs::create_dir_all(&worker).unwrap();
        std::fs::create_dir_all(&stranger).unwrap();
        std::fs::write(
            worker.join("n1.jsonl"),
            [
                line("m-early", "x", "2026-11-10T09:00:00.000Z", [1, 0, 0, 0]),
                line("m-a", "x", "2026-11-10T10:30:00.000Z", [2, 0, 0, 0]),
                line("m-a", "x", "2026-11-10T10:30:00.000Z", [2, 0, 0, 0]),
                line("m-b", "x", "2026-11-10T11:30:00.000Z", [3, 1, 0, 0]),
            ]
            .concat(),
        )
        .unwrap();
        std::fs::write(
            stranger.join("n2.jsonl"),
            line("m-x", "x", "2026-11-10T10:30:00.000Z", [4, 0, 0, 0]),
        )
        .unwrap();
        std::fs::write(worker.join("notes.txt"), "{}").unwrap();
        worker
    }

    #[test]
    fn copy_file_folding_plan_and_unplaced_contract() {
        assert!(copy_file("abc-123.jsonl") && copy_file("abc-123.2.jsonl"));
        for bad in [
            "abc.x.jsonl",
            "abc..jsonl",
            ".jsonl",
            "abc.json",
            "a b.jsonl",
        ] {
            assert!(!copy_file(bad), "{bad}");
        }

        let dir = scratch("fold");
        let (first, copy) = (dir.0.join("n.jsonl"), dir.0.join("n.1.jsonl"));
        std::fs::write(
            &first,
            [
                line("m1", "late", "2026-11-10T10:00:05.000Z", [10, 1, 0, 0]),
                "not json\n".into(),
                line("m1", "late", "2026-11-10T10:00:06.000Z", [10, 5, 0, 0]),
                line("m2", "x", "2026-11-10T10:01:00.000Z", [0, 0, 0, 0]),
                json!({"type": "user", "message": {"id": "m3", "usage": {"input_tokens": 3}}})
                    .to_string(),
            ]
            .concat(),
        )
        .unwrap();
        std::fs::write(
            &copy,
            line("m1", "early", "2026-11-10T10:00:01.500Z", [9, 1, 0, 0]),
        )
        .unwrap();
        let mut msgs = BTreeMap::new();
        fold_file(&first, &mut msgs).unwrap();
        fold_file(&copy, &mut msgs).unwrap();
        assert!(fold_file(&dir.0.join("gone.jsonl"), &mut msgs).is_err());
        assert_eq!(
            msgs.into_iter().collect::<Vec<_>>(),
            vec![(
                "m1".into(),
                Folded {
                    at_ms: 1_794_304_801_500,
                    model: "early".into(),
                    usage: [10, 5, 0, 0]
                }
            )]
        );

        let mut state = ArchiveState::default();
        state.executed.insert("agent_w_1".into());
        let (now, before) = ([marked("n.jsonl", 10)], [marked("n.jsonl", 5)]);
        assert_eq!(plan(&now, &now, &state, "agent_w_1"), Plan::Unchanged);
        assert_eq!(plan(&now, &now, &state, "agent_none_2"), Plan::Unchanged);
        assert_eq!(plan(&now, &before, &state, "agent_w_1"), Plan::Record);
        assert_eq!(plan(&now, &[], &state, "agent_w_1"), Plan::Record);
        assert_eq!(
            plan(&now, &before, &state, "agent_none_2"),
            Plan::NoExecution
        );
        assert_eq!(plan(&now, &[], &state, "agent_none_2"), Plan::NoExecution);

        let udir = scratch("unplaced");
        std::fs::write(
            udir.0.join("n.jsonl"),
            [
                line("m1", "x", "2026-11-10T10:00:05.000Z", [10, 1, 0, 0]),
                "not json\n".into(),
                line("m2", "x", "2026-11-10T10:01:00.000Z", [3, 0, 0, 0]),
                line("m0", "x", "2026-11-10T10:01:00.000Z", [0, 0, 0, 0]),
            ]
            .concat(),
        )
        .unwrap();
        std::fs::write(
            udir.0.join("n.1.jsonl"),
            [
                line("m1", "x", "2026-11-10T10:00:01.000Z", [12, 1, 0, 0]),
                line("m3", "y", "2026-11-10T10:02:00.000Z", [1, 0, 0, 0]),
            ]
            .concat(),
        )
        .unwrap();
        let fs_list = [
            marked("gone.jsonl", 1),
            marked("n.1.jsonl", 1),
            marked("n.jsonl", 1),
        ];
        assert_eq!(
            unplaced(&udir.0, &fs_list),
            (3, vec![fs_list[1].clone(), fs_list[2].clone()])
        );
        assert_eq!(unplaced(&udir.0, &[]), (0, Vec::new()));
    }

    fn pg_fixture(
        schema_tag: &str,
        scratch_tag: &str,
    ) -> (
        spawn_postgres::testing::TestSchema,
        PostgresStore,
        postgres::Client,
        Scratch,
        Prices,
    ) {
        let schema = spawn_postgres::testing::TestSchema::new(schema_tag);
        let store = schema.store();
        let client = owner(schema.url(), &schema);
        let prices =
            Prices::parse(r#"{"x":{"input":1,"output":1,"cache_write":1,"cache_read":1}}"#)
                .unwrap();
        (schema, store, client, scratch(scratch_tag), prices)
    }

    #[test]
    fn the_archive_counts_once_per_message_for_the_agents_execution_at_its_time() {
        let (_schema, store, mut client, root, prices) = pg_fixture("cost_archive", "count");
        let ten = 1_794_304_800_000_i64;
        started(&mut client, "agent_w_1", "exec_a", ten);
        started(&mut client, "agent_w_1", "exec_b", ten + 3_600_000);
        let worker = archive_of_two(&root.0);

        let (lines, longest) = timed(count(&store, &root.0, &prices));
        assert!(longest);
        assert_eq!(
            lines,
            [
                "cost: counted 3 archived model calls",
                "cost: skipped 1 archived model call of 1 agent with no recorded execution",
            ]
        );
        let first = rows(&mut client);
        assert_eq!(
            first,
            vec![
                (
                    "m-a".into(),
                    "exec_a".into(),
                    ten + 1_800_000,
                    2,
                    "x".into()
                ),
                (
                    "m-b".into(),
                    "exec_b".into(),
                    ten + 5_400_000,
                    4,
                    "x".into()
                ),
                (
                    "m-early".into(),
                    "exec_a".into(),
                    ten - 3_600_000,
                    1,
                    "x".into()
                ),
            ]
        );
        assert_eq!(
            timed(count(&store, &root.0, &prices)).0,
            ["cost: skipped 1 archived model call of 1 agent with no recorded execution",]
        );

        std::fs::write(
            worker.join("n1.1.jsonl"),
            [
                line("m-a", "x", "2026-11-10T10:20:00.000Z", [20, 0, 0, 0]),
                line("m-c", "x", "2026-11-10T11:40:00.000Z", [5, 0, 0, 0]),
            ]
            .concat(),
        )
        .unwrap();
        assert_eq!(
            count(&store, &root.0, &prices)[0],
            "cost: counted 1 archived model call"
        );
        let after = rows(&mut client);
        assert_eq!((after.len(), &after[0]), (4, &first[0]));

        client
            .execute(
                "delete from spawn_cost_messages where message_id = 'm-c'",
                &[],
            )
            .unwrap();
        let _ = count(&store, &root.0, &prices);
        assert_eq!(rows(&mut client).len(), 3);
        std::fs::write(
            worker.join("n1.1.jsonl"),
            [
                line("m-a", "x", "2026-11-10T10:20:00.000Z", [20, 0, 0, 0]),
                line("m-c", "x", "2026-11-10T11:40:00.000Z", [5, 0, 0, 0]),
                line("m-d", "y", "2026-11-10T11:50:00.000Z", [6, 0, 0, 0]),
            ]
            .concat(),
        )
        .unwrap();
        let _ = count(&store, &root.0, &prices);
        assert_eq!(rows(&mut client).len(), 5);
        let usd_known: Vec<(String, bool)> = client
            .query("select message_id, usd is not null from spawn_cost_messages where message_id in ('m-b', 'm-d') order by message_id", &[])
            .unwrap()
            .iter()
            .map(|r| (r.get(0), r.get(1)))
            .collect();
        assert_eq!(usd_known, vec![("m-b".into(), true), ("m-d".into(), false)]);
    }

    #[test]
    fn an_execution_started_during_the_count_is_counted_before_it_ends() {
        let (_schema, store, mut client, root, prices) =
            pg_fixture("cost_archive_recheck", "recheck");
        let ten = 1_794_304_800_000_i64;
        started(&mut client, "agent_w_1", "exec_a", ten);
        let _ = archive_of_two(&root.0);
        let (empty, late, stranger) = (
            root.0.join("agent_empty_3"),
            root.0.join("agent_late_4"),
            root.0.join("agent_none_2"),
        );
        std::fs::create_dir_all(&empty).unwrap();
        std::fs::write(empty.join("e.jsonl"), "not json\n").unwrap();
        std::fs::create_dir_all(&late).unwrap();
        std::fs::write(
            late.join("n4.jsonl"),
            line("m-z", "x", "2026-11-10T10:40:00.000Z", [7, 0, 0, 0]),
        )
        .unwrap();

        let mut reads = 0_usize;
        let lines = count_with(&store, &root.0, &prices, |names| {
            reads += 1;
            let state = store.cost_archive_state(names);
            match reads {
                1 => started(&mut client, "agent_none_2", "exec_x", ten),
                2 => {
                    assert_eq!(names, ["agent_late_4", "agent_none_2"]);
                    std::fs::write(
                        stranger.join("n2.1.jsonl"),
                        line("m-y", "x", "2026-11-10T10:35:00.000Z", [3, 0, 0, 0]),
                    )
                    .unwrap();
                    started(&mut client, "agent_late_4", "exec_z", ten);
                }
                3 => assert_eq!(names, ["agent_late_4"]),
                _ => panic!("unexpected round"),
            }
            state
        });
        assert_eq!(reads, 3);
        assert_eq!(timed(lines).0, ["cost: counted 6 archived model calls"]);
        let marked: Vec<_> = store
            .cost_archive_state(&["agent_empty_3".to_string()])
            .unwrap()
            .marks
            .remove("agent_empty_3")
            .unwrap_or_default()
            .into_iter()
            .map(|m| (m.file, m.length))
            .collect();
        assert_eq!(marked, vec![("e.jsonl".into(), 9)]);
        assert_eq!(timed(count(&store, &root.0, &prices)), (Vec::new(), false));
    }

    #[test]
    fn parses_agy_and_codex_lines_with_model_and_cached_input_dedup() {
        let mut cursor = spawn_core::driver::LineCursor {
            native: "conv-1".into(),
            ..Default::default()
        };
        let mut codex_model = None;
        let agy = br#"{"step_index":2,"type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-18T10:00:00Z","model":"gemini-4-neon-high","input_tokens":500,"output_tokens":40,"cache_read_tokens":100}"#;
        let (id, f) = line_message_with(agy, &mut cursor, &mut codex_model).expect("agy usage");
        assert_eq!(id, "conv-1:2");
        assert_eq!(f.model, "gemini-4-neon-high");
        assert_eq!(f.usage, [500, 40, 0, 100]);

        let ctx = br#"{"type":"turn_context","payload":{"model":"gpt-6.3-astra"}}"#;
        assert!(line_message_with(ctx, &mut cursor, &mut codex_model).is_none());
        let codex = br#"{"timestamp":"2026-12-18T10:01:00Z","type":"event_msg","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":14331,"cached_input_tokens":12701,"output_tokens":105}}}}"#;
        let (_cid, cf) =
            line_message_with(codex, &mut cursor, &mut codex_model).expect("codex usage");
        assert_eq!(cf.model, "gpt-6.3-astra");
        assert_eq!(cf.usage, [1630, 105, 0, 12701]);
    }
}

//! Cost accounting for non-engine Claude Code sessions under `$HOME/.claude/projects`.

use std::collections::BTreeMap;
use std::io::{BufRead as _, Read as _, Seek, SeekFrom};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use spawn_postgres::{PostgresStore, SessionFile, SessionMessage};

use super::archive::{Folded, line_message_with};
use super::{Prices, plural, spawn_worker};

pub(super) const EVERY: Duration = Duration::from_hours(1);
pub(super) const MOST_BYTES: u64 = 1024 * 1024 * 1024;
pub(super) const MOST_TIME: Duration = Duration::from_mins(5);
const BATCH: usize = 200;

pub(crate) fn start(home: Option<PathBuf>, root: Option<&Path>, prices: &Prices) {
    let Some(home) = home.filter(|h| !h.as_os_str().is_empty()) else {
        return;
    };
    let skip = root.map(engine_prefix);
    let prices = prices.clone();
    spawn_worker(
        "cost-sessions",
        "cost sessions",
        true,
        Some(EVERY),
        move |store| {
            let mut lines = Vec::new();
            let mut budget = Budget::pass();
            for projects in claude_project_roots(&home) {
                lines.extend(count(store, &projects, skip.as_deref(), &prices, budget));
                if Instant::now() >= budget.until {
                    break;
                }
            }
            let extra = extra_engine_transcripts(&home);
            if !extra.is_empty()
                && let Ok(marks) = store.cost_session_files().map(|m| {
                    m.into_iter()
                        .map(|f| (f.file.clone(), f))
                        .collect::<BTreeMap<_, _>>()
                })
            {
                for (project, path, name) in extra {
                    if budget.bytes == 0 || Instant::now() >= budget.until {
                        break;
                    }
                    let one =
                        count_one(store, &marks, &project, &path, &name, &prices, &mut budget);
                    lines.extend(one);
                }
            }
            lines
        },
    );
}

fn claude_project_roots(home: &Path) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    let mut push_unique = |p: PathBuf| {
        if p.is_dir() && !roots.contains(&p) {
            roots.push(p);
        }
    };
    if let Some(cfg) = crate::config::env_value("CLAUDE_CONFIG_DIR") {
        push_unique(PathBuf::from(cfg).join("projects"));
    }
    push_unique(home.join(".claude").join("projects"));
    if let Ok(entries) = std::fs::read_dir(home.join(".t3")) {
        let mut t3_dirs: Vec<PathBuf> = entries
            .flatten()
            .filter(|e| e.file_type().is_ok_and(|k| k.is_dir()))
            .map(|e| e.path().join("projects"))
            .collect();
        t3_dirs.sort();
        for dir in t3_dirs {
            push_unique(dir);
        }
    }
    roots
}

fn extra_engine_transcripts(home: &Path) -> Vec<(String, PathBuf, String)> {
    let mut found = Vec::new();
    let codex_root = home.join(".codex").join("sessions");
    walk_jsonl(&codex_root, &mut found, "codex");
    let agy_brain = home.join(".gemini").join("antigravity-cli").join("brain");
    if let Ok(entries) = std::fs::read_dir(&agy_brain) {
        for entry in entries.flatten() {
            if !entry.file_type().is_ok_and(|k| k.is_dir()) {
                continue;
            }
            let Ok(conv) = entry.file_name().into_string() else {
                continue;
            };
            let path = entry
                .path()
                .join(".system_generated")
                .join("logs")
                .join("transcript.jsonl");
            if path.is_file() {
                found.push(("agy".to_string(), path, format!("{conv}.jsonl")));
            }
        }
    }
    found.sort();
    found
}

fn walk_jsonl(dir: &Path, out: &mut Vec<(String, PathBuf, String)>, project: &str) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if entry.file_type().is_ok_and(|k| k.is_dir()) {
            walk_jsonl(&path, out, project);
        } else if entry.file_type().is_ok_and(|k| k.is_file())
            && path.extension().is_some_and(|ext| ext == "jsonl")
            && let Ok(name) = entry.file_name().into_string()
        {
            out.push((project.to_string(), path, name));
        }
    }
}

fn count_one(
    store: &PostgresStore,
    marks: &BTreeMap<String, SessionFile>,
    project: &str,
    path: &Path,
    name: &str,
    prices: &Prices,
    budget: &mut Budget,
) -> Vec<String> {
    let mut done = Pass::default();
    let key = format!("{project}/{name}");
    if let Ok(Some(read)) = read_file(path, marks.get(&key), budget.bytes) {
        budget.bytes = budget.bytes.saturating_sub(read.bytes);
        done.bytes += read.bytes;
        let session = name.strip_suffix(".jsonl").unwrap_or(name);
        let mark = SessionFile {
            file: key.clone(),
            inode: read.inode,
            offset_bytes: read.offset,
            length: read.length,
            modified_ms: read.modified_ms,
        };
        if let Err(error) = record(
            store,
            prices,
            project,
            session,
            read.messages,
            &mark,
            &mut done,
        ) {
            return vec![format!("cost: sessions: {key}: {error}")];
        }
    }
    if done.counted > 0 || done.changed > 0 {
        vec![format!(
            "cost: sessions: counted {} model call{} ({} grew) from {key}",
            done.counted,
            plural(done.counted),
            done.changed
        )]
    } else {
        Vec::new()
    }
}

pub(super) fn engine_prefix(root: &Path) -> String {
    let mut name: String = root
        .to_string_lossy()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    name.push('-');
    name
}

#[derive(Debug, Clone, Copy)]
pub(super) struct Budget {
    pub(super) bytes: u64,
    pub(super) until: Instant,
}

impl Budget {
    pub(super) fn pass() -> Self {
        Self {
            bytes: MOST_BYTES,
            until: Instant::now() + MOST_TIME,
        }
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(super) struct Pass {
    pub(super) counted: i64,
    pub(super) changed: i64,
    pub(super) invalid: i64,
    pub(super) files: usize,
    pub(super) bytes: u64,
    pub(super) restarted: Vec<String>,
    pub(super) errors: Vec<String>,
    pub(super) bounded: bool,
    pub(super) longest_call: Duration,
    pub(super) calls: usize,
}

pub(super) fn count(
    store: &PostgresStore,
    projects: &Path,
    skip: Option<&str>,
    prices: &Prices,
    budget: Budget,
) -> Vec<String> {
    let started = Instant::now();
    let pass = pass(store, projects, skip, prices, budget);
    let mut lines = Vec::new();
    if pass.counted > 0 || pass.changed > 0 || pass.bounded {
        lines.push(format!(
            "cost: sessions: counted {} model call{} ({} grew) from {} file{}, {} bytes read in {} s{}",
            pass.counted,
            plural(pass.counted),
            pass.changed,
            pass.files,
            if pass.files == 1 { "" } else { "s" },
            pass.bytes,
            started.elapsed().as_secs(),
            if pass.bounded { "; the rest next pass" } else { "" }
        ));
        lines.push(format!(
            "cost: sessions: the longest call to the store took {} ms",
            pass.longest_call.as_millis()
        ));
    }
    if pass.invalid > 0 {
        lines.push(format!(
            "cost: sessions: {} message{} not counted (no id, model, time, project or session)",
            pass.invalid,
            if pass.invalid == 1 { "" } else { "s" }
        ));
    }
    if !pass.restarted.is_empty() {
        lines.push(format!(
            "cost: sessions: read from 0 again (inode changed or shorter): {}",
            pass.restarted.join(", ")
        ));
    }
    lines.extend(pass.errors.iter().map(|e| format!("cost: sessions: {e}")));
    lines
}

pub(super) fn pass(
    store: &PostgresStore,
    projects: &Path,
    skip: Option<&str>,
    prices: &Prices,
    mut budget: Budget,
) -> Pass {
    let mut done = Pass::default();
    let marks: BTreeMap<String, SessionFile> = match store.cost_session_files() {
        Ok(m) => m.into_iter().map(|f| (f.file.clone(), f)).collect(),
        Err(error) => {
            done.errors.push(format!("the marks: {error}"));
            return done;
        }
    };
    for (project, path, name) in transcripts(projects, skip) {
        if budget.bytes == 0 || Instant::now() >= budget.until {
            done.bounded = true;
            break;
        }
        let key = format!("{project}/{name}");
        match read_file(&path, marks.get(&key), budget.bytes) {
            Ok(None) => {}
            Ok(Some(read)) => {
                budget.bytes = budget.bytes.saturating_sub(read.bytes);
                done.bytes += read.bytes;
                if read.restarted {
                    done.restarted.push(key.clone());
                }
                if read.bounded {
                    done.bounded = true;
                }
                let session = name.strip_suffix(".jsonl").unwrap_or(&name);
                let mark = SessionFile {
                    file: key.clone(),
                    inode: read.inode,
                    offset_bytes: read.offset,
                    length: read.length,
                    modified_ms: read.modified_ms,
                };
                match record(
                    store,
                    prices,
                    &project,
                    session,
                    read.messages,
                    &mark,
                    &mut done,
                ) {
                    Ok(()) => done.files += 1,
                    Err(error) => done.errors.push(format!("{key}: {error}")),
                }
            }
            Err(error) => done.errors.push(format!("{key}: {error}")),
        }
    }
    done
}

fn record(
    store: &PostgresStore,
    prices: &Prices,
    project: &str,
    session: &str,
    messages: BTreeMap<String, Folded>,
    mark: &SessionFile,
    done: &mut Pass,
) -> Result<(), String> {
    let c = |v: u64| i64::try_from(v).unwrap_or(i64::MAX);
    let messages: Vec<SessionMessage> = messages
        .into_iter()
        .map(|(id, f)| {
            let [input, output, cache_write, cache_read] = f.usage;
            SessionMessage {
                project: project.to_string(),
                session_id: session.to_string(),
                message_id: id,
                model: f.model,
                at_ms: f.at_ms,
                input: c(input),
                output: c(output),
                cache_write: c(cache_write),
                cache_read: c(cache_read),
            }
        })
        .collect();
    let mut batches: Vec<&[SessionMessage]> = messages.chunks(BATCH).collect();
    if batches.is_empty() {
        batches.push(&[]);
    }
    let last = batches.len() - 1;
    for (index, batch) in batches.into_iter().enumerate() {
        let files = if index == last {
            std::slice::from_ref(mark)
        } else {
            &[]
        };
        let started = Instant::now();
        let call = store
            .cost_session_record(prices.as_value(), batch, files)
            .map_err(|e| format!("recording: {e}"))?;
        done.longest_call = done.longest_call.max(started.elapsed());
        done.calls += 1;
        done.counted += call.counted;
        done.changed += call.changed;
        done.invalid += call.invalid;
    }
    Ok(())
}

pub(super) fn transcripts(projects: &Path, skip: Option<&str>) -> Vec<(String, PathBuf, String)> {
    let mut found = Vec::new();
    let Ok(entries) = std::fs::read_dir(projects) else {
        return found;
    };
    for entry in entries.flatten() {
        let Ok(project) = entry.file_name().into_string() else {
            continue;
        };
        if skip.is_some_and(|p| project.starts_with(p))
            || !entry.file_type().is_ok_and(|k| k.is_dir())
        {
            continue;
        }
        let Ok(files) = std::fs::read_dir(entry.path()) else {
            continue;
        };
        for file in files.flatten() {
            let Ok(name) = file.file_name().into_string() else {
                continue;
            };
            if Path::new(&name)
                .extension()
                .is_some_and(|ext| ext == "jsonl")
                && file.file_type().is_ok_and(|k| k.is_file())
            {
                found.push((project.clone(), file.path(), name));
            }
        }
    }
    found.sort();
    found
}

#[derive(Debug, Default)]
pub(super) struct Appended {
    pub(super) messages: BTreeMap<String, Folded>,
    pub(super) offset: i64,
    pub(super) bytes: u64,
    pub(super) inode: i64,
    pub(super) length: i64,
    pub(super) modified_ms: i64,
    pub(super) restarted: bool,
    pub(super) bounded: bool,
}

pub(super) fn read_file(
    path: &Path,
    mark: Option<&SessionFile>,
    most: u64,
) -> Result<Option<Appended>, String> {
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(
            (rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK)
                .bits()
                .cast_signed(),
        )
        .open(path)
        .map_err(|e| format!("open: {e}"))?;
    let meta = file.metadata().map_err(|e| format!("stat: {e}"))?;
    if !meta.file_type().is_file() {
        return Err("not a regular file".to_string());
    }
    let inode = i64::try_from(meta.ino()).unwrap_or(i64::MAX);
    let length = i64::try_from(meta.len()).unwrap_or(i64::MAX);
    let modified_ms = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX));
    let (from, restarted) = match mark {
        Some(m) if m.inode == inode && m.offset_bytes <= length => (m.offset_bytes, false),
        Some(_) => (0, true),
        None => (0, false),
    };
    if from == length && !restarted {
        return Ok(None);
    }
    let start = u64::try_from(from).unwrap_or(0);
    let available = u64::try_from(length).unwrap_or(0).saturating_sub(start);
    let take = available.min(most);
    file.seek(SeekFrom::Start(start))
        .map_err(|e| format!("seek: {e}"))?;
    let mut reader = std::io::BufReader::new(file.take(take));
    let (mut line, mut whole, mut bytes, mut messages) =
        (Vec::new(), 0_u64, 0_u64, BTreeMap::new());
    let native = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("session")
        .to_string();
    let mut cursor = spawn_core::driver::LineCursor {
        native,
        ..Default::default()
    };
    let mut codex_model = None;
    loop {
        line.clear();
        let got = reader
            .read_until(b'\n', &mut line)
            .map_err(|e| format!("read: {e}"))?;
        if got == 0 {
            break;
        }
        bytes += u64::try_from(got).unwrap_or(0);
        if line.last() != Some(&b'\n') {
            break;
        }
        whole += u64::try_from(got).unwrap_or(0);
        if let Some((id, folded)) = line_message_with(&line, &mut cursor, &mut codex_model) {
            messages
                .entry(id)
                .and_modify(|h| Folded::fold(h, folded.clone()))
                .or_insert(folded);
        }
    }
    let offset = from + i64::try_from(whole).unwrap_or(0);
    Ok((offset > from || restarted).then_some(Appended {
        messages,
        offset,
        bytes,
        inode,
        length,
        modified_ms,
        restarted,
        bounded: take < available && whole < available,
    }))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::disallowed_methods)]
    use super::*;
    use serde_json::json;
    use std::io::Write as _;

    struct FakeHome {
        _root: crate::test_scratch::TestScratch,
        projects: PathBuf,
    }

    fn fake_projects(case: &str) -> FakeHome {
        let root = crate::test_scratch::TestScratch::new("cost-sessions", case);
        if let Some(real) = std::env::var_os("HOME").filter(|h| !h.is_empty()) {
            assert!(!root.starts_with(PathBuf::from(real).join(".claude")));
        }
        let projects = root.join(".claude").join("projects");
        std::fs::create_dir_all(&projects).unwrap();
        FakeHome {
            _root: root,
            projects,
        }
    }

    fn line(id: &str, at: &str, [i, o, cw, cr]: [u64; 4]) -> String {
        format!(
            "{}\n",
            json!({
                "type": "assistant", "timestamp": at,
                "message": {"id": id, "model": "model-x", "role": "assistant",
                    "content": [{"type": "text", "text": "never stored"}],
                    "usage": {"input_tokens": i, "output_tokens": o, "cache_creation_input_tokens": cw, "cache_read_input_tokens": cr}}
            })
        )
    }

    fn append(path: &Path, text: &str) {
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .unwrap()
            .write_all(text.as_bytes())
            .unwrap();
    }

    fn budget() -> Budget {
        Budget {
            bytes: 1 << 20,
            until: Instant::now() + Duration::from_mins(1),
        }
    }

    fn prices() -> Prices {
        Prices::parse(
            r#"{"model-x": {"input": 3, "output": 15, "cache_write": 3.75, "cache_read": 0.3}}"#,
        )
        .unwrap()
    }

    fn marks(store: &PostgresStore) -> Vec<String> {
        store
            .cost_session_files()
            .unwrap()
            .into_iter()
            .map(|m| m.file)
            .collect()
    }

    #[test]
    fn discovery_prefix_skip_and_incremental_read_contract() {
        assert_eq!(
            engine_prefix(Path::new("/home/ckl/.local/share/spawn-rsi/ws")),
            "-home-ckl--local-share-spawn-rsi-ws-"
        );

        let home = fake_projects("list");
        let (rev, engine) = (
            home.projects.join("-data-tmp-ccd-rev-x"),
            home.projects.join("-ws-agent-resident-rsi"),
        );
        std::fs::create_dir_all(rev.join("sub")).unwrap();
        std::fs::create_dir_all(&engine).unwrap();
        for f in ["a.jsonl", "notes.txt", ".jsonl", "sub/deep.jsonl"] {
            append(&rev.join(f), "");
        }
        append(&engine.join("e.jsonl"), "");
        std::os::unix::fs::symlink(rev.join("a.jsonl"), rev.join("link.jsonl")).unwrap();
        std::os::unix::fs::symlink(&rev, home.projects.join("linked-project")).unwrap();
        let found: Vec<_> = transcripts(&home.projects, Some("-ws-"))
            .into_iter()
            .map(|(p, _, n)| format!("{p}/{n}"))
            .collect();
        assert_eq!(found, ["-data-tmp-ccd-rev-x/a.jsonl"]);

        let skip_home = fake_projects("skip");
        for p in [
            "-home-u--local-share-spawn-rsi-ws-agent-worker-1",
            "-home-u--local-share-spawn-rsi-ws",
            "-home-u--local-share-spawn-rsi-wsx",
            "-data-tmp-ccd-rev-x",
        ] {
            std::fs::create_dir_all(skip_home.projects.join(p)).unwrap();
            append(&skip_home.projects.join(p).join("s.jsonl"), "");
        }
        let kept: Vec<_> = transcripts(
            &skip_home.projects,
            Some(&engine_prefix(Path::new(
                "/home/u/.local/share/spawn-rsi/ws",
            ))),
        )
        .into_iter()
        .map(|(p, _, _)| p)
        .collect();
        assert_eq!(
            kept,
            [
                "-data-tmp-ccd-rev-x",
                "-home-u--local-share-spawn-rsi-ws",
                "-home-u--local-share-spawn-rsi-wsx"
            ]
        );

        // Incremental whole-line read, shrink/inode restart, byte bound, and symlink refusal.
    }

    #[test]
    fn incremental_read_restarts_bounds_and_symlink_contract() {
        let rhome = fake_projects("read");
        let path = rhome.projects.join("s.jsonl");
        let first = line("m1", "2026-11-17T08:00:00.000Z", [10, 1, 0, 0]);
        let partial = "{\"type\": \"assistant\", \"mess";
        append(&path, &first);
        append(&path, partial);
        let before = std::fs::read(&path).unwrap();
        let r = read_file(&path, None, 1 << 20).unwrap().unwrap();
        assert_eq!(
            (r.offset, r.messages.len(), r.restarted, r.bounded),
            (i64::try_from(first.len()).unwrap(), 1, false, false)
        );
        assert_eq!(std::fs::read(&path).unwrap(), before);
        let mark = SessionFile {
            file: "p/s.jsonl".into(),
            inode: r.inode,
            offset_bytes: r.offset,
            length: r.length,
            modified_ms: r.modified_ms,
        };
        assert!(read_file(&path, Some(&mark), 1 << 20).unwrap().is_none());

        let rest = format!(
            "ssage\": {{}}}}\n{}",
            line("m2", "2026-11-17T08:01:00.000Z", [5, 5, 0, 0])
        );
        append(&path, &rest);
        let next = read_file(&path, Some(&mark), 1 << 20).unwrap().unwrap();
        assert_eq!(
            next.bytes,
            u64::try_from(partial.len() + rest.len()).unwrap()
        );
        assert_eq!(next.messages.keys().collect::<Vec<_>>(), ["m2"]);
        assert!(
            read_file(
                &path,
                Some(&SessionFile {
                    offset_bytes: 1 << 30,
                    ..mark.clone()
                }),
                1 << 20
            )
            .unwrap()
            .unwrap()
            .restarted
        );
        let other = read_file(
            &path,
            Some(&SessionFile {
                inode: mark.inode + 1,
                ..mark
            }),
            1 << 20,
        )
        .unwrap()
        .unwrap();
        assert!(other.restarted && other.messages.len() == 2);
        let cut = read_file(&path, None, u64::try_from(first.len() + 3).unwrap())
            .unwrap()
            .unwrap();
        assert!(cut.bounded && cut.offset == i64::try_from(first.len()).unwrap());
        std::os::unix::fs::symlink(&path, rhome.projects.join("l.jsonl")).unwrap();
        assert!(read_file(&rhome.projects.join("l.jsonl"), None, 1 << 20).is_err());
    }

    #[test]
    fn pass_batches_invalid_bounds_and_logging_contract() {
        // 1. Incremental pass skips engines and prices correctly.
        let s1 = spawn_postgres::testing::TestSchema::new("cost_sessions_pass");
        let store1 = s1.store();
        let home = fake_projects("pass");
        let (rev, engine) = (
            home.projects.join("-data-tmp-ccd-rev-x"),
            home.projects.join("-ws-agent-worker-1"),
        );
        std::fs::create_dir_all(&rev).unwrap();
        std::fs::create_dir_all(&engine).unwrap();
        let path = rev.join("s1.jsonl");
        append(
            &path,
            &line("m1", "2026-11-17T08:00:00.000Z", [1_000_000, 0, 0, 0]),
        );
        append(
            &path,
            &line("m1", "2026-11-17T08:00:01.000Z", [1_000_000, 0, 0, 0]),
        );
        append(
            &engine.join("e.jsonl"),
            &line("e1", "2026-11-17T08:00:00.000Z", [9, 9, 9, 9]),
        );
        let p = prices();
        let r1 = pass(&store1, &home.projects, Some("-ws-"), &p, budget());
        assert_eq!((r1.counted, r1.changed, r1.files), (1, 0, 1));
        let q = pass(&store1, &home.projects, Some("-ws-"), &p, budget());
        assert_eq!((q.counted, q.files, q.bytes), (0, 0, 0));
        let more = line("m2", "2026-11-17T09:00:00.000Z", [0, 1000, 0, 0]);
        append(&path, &more);
        let r2 = pass(&store1, &home.projects, Some("-ws-"), &p, budget());
        assert_eq!(
            (r2.counted, r2.bytes),
            (1, u64::try_from(more.len()).unwrap())
        );
        let at = |t: &str| spawn_core::ingest::utc_ms(t).unwrap();
        let sessions = store1
            .cost_sessions(
                at("2026-11-17T00:00:00.000Z"),
                at("2026-11-18T00:00:00.000Z"),
            )
            .unwrap();
        assert_eq!(sessions["rows"][0]["project"], "-data-tmp-ccd-rev-x");
        assert!((sessions["total"]["usd"].as_f64().unwrap() - 3.015).abs() < 1e-9);
        assert!(!sessions.to_string().contains("never stored"));

        // 2. Invalid messages + batch rollback before last mark.
    }

    #[test]
    fn batch_invalid_messages_and_rollback_contract() {
        let p = prices();
        let s2 = spawn_postgres::testing::TestSchema::new("cost_sessions_batches");
        let store2 = s2.store();
        let folded = |at_ms| Folded {
            at_ms,
            model: "model-x".into(),
            usage: [10, 1, 0, 0],
        };
        let mk_mark = |f: &str, off: i64| SessionFile {
            file: f.into(),
            inode: 1,
            offset_bytes: off,
            length: 10,
            modified_ms: 1,
        };
        let mut done = Pass::default();
        let msgs = BTreeMap::from([("m1".into(), folded(1_000)), ("m2".into(), folded(2_000))]);
        assert_eq!(
            record(
                &store2,
                &p,
                "p",
                "",
                msgs.clone(),
                &mk_mark("p/.jsonl", 10),
                &mut done
            ),
            Ok(())
        );
        assert_eq!((done.counted, done.invalid), (0, 2));
        let mut done = Pass::default();
        assert_eq!(
            record(
                &store2,
                &p,
                "p",
                "s",
                msgs,
                &mk_mark("p/s.jsonl", 10),
                &mut done
            ),
            Ok(())
        );
        assert_eq!((done.counted, done.invalid), (2, 0));
        assert!(done.longest_call > Duration::ZERO);
        assert_eq!(marks(&store2), ["p/.jsonl", "p/s.jsonl"]);

        let s3 = spawn_postgres::testing::TestSchema::new("cost_sessions_batch_fail");
        let store3 = s3.store();
        let mk_many = || {
            let mut all: BTreeMap<_, _> = (0..BATCH)
                .map(|n| (format!("m{n:04}"), folded(1_000)))
                .collect();
            all.insert("z-last".into(), folded(1_000));
            all
        };
        let mut done = Pass::default();
        assert!(
            record(
                &store3,
                &p,
                "p",
                "s",
                mk_many(),
                &mk_mark("p/s.jsonl", -1),
                &mut done
            )
            .is_err()
        );
        assert_eq!(
            (done.calls, done.counted),
            (1, i64::try_from(BATCH).unwrap())
        );
        assert!(marks(&store3).is_empty());
        let mut done = Pass::default();
        assert_eq!(
            record(
                &store3,
                &p,
                "p",
                "s",
                mk_many(),
                &mk_mark("p/s.jsonl", 10),
                &mut done
            ),
            Ok(())
        );
        assert_eq!((done.calls, done.counted), (2, 1));

        // 3. Time/byte bounds and inode-change logging.
    }

    #[test]
    fn pass_bounds_and_inode_logging_contract() {
        let p = prices();
        let s4 = spawn_postgres::testing::TestSchema::new("cost_sessions_bounds");
        let store4 = s4.store();
        let bhome = fake_projects("bounds");
        let brev = bhome.projects.join("-data-tmp-ccd-rev-x");
        std::fs::create_dir_all(&brev).unwrap();
        let first = line("m1", "2026-11-17T08:00:00.000Z", [10, 1, 0, 0]);
        append(&brev.join("a.jsonl"), &first);
        append(
            &brev.join("b.jsonl"),
            &line("m2", "2026-11-17T08:00:00.000Z", [10, 1, 0, 0]),
        );
        assert!(
            pass(
                &store4,
                &bhome.projects,
                None,
                &p,
                Budget {
                    bytes: 1 << 20,
                    until: Instant::now()
                }
            )
            .bounded
        );
        assert!(
            pass(
                &store4,
                &bhome.projects,
                None,
                &p,
                Budget {
                    bytes: 0,
                    until: Instant::now() + Duration::from_mins(1)
                }
            )
            .bounded
        );
        let one = pass(
            &store4,
            &bhome.projects,
            None,
            &p,
            Budget {
                bytes: u64::try_from(first.len()).unwrap(),
                until: Instant::now() + Duration::from_mins(1),
            },
        );
        assert_eq!((one.files, one.counted, one.bounded), (1, 1, true));
        let lines = count(&store4, &bhome.projects, None, &p, budget());
        assert!(
            lines.len() == 2
                && lines[0]
                    .starts_with("cost: sessions: counted 1 model call (0 grew) from 1 file, ")
        );
        assert!(
            lines[1]
                .strip_prefix("cost: sessions: the longest call to the store took ")
                .and_then(|r| r.strip_suffix(" ms"))
                .is_some_and(|s| s.parse::<u64>().is_ok())
        );
        append(&brev.join("a.new"), &first);
        std::fs::rename(brev.join("a.new"), brev.join("a.jsonl")).unwrap();
        assert_eq!(
            count(&store4, &bhome.projects, None, &p, budget()),
            [
                "cost: sessions: read from 0 again (inode changed or shorter): -data-tmp-ccd-rev-x/a.jsonl"
            ]
        );
    }
}

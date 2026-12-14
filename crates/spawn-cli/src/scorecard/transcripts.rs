//! Assistant token accounting over `<root>/.transcripts/<agent>/<native>[.<n>].jsonl`.

use std::collections::BTreeMap;
use std::io::{BufRead, Read, Seek};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::SystemTime;

use serde::Deserialize;

use super::time::{DAY_MS, parse_rfc3339};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Message {
    pub(crate) agent: String,
    pub(crate) id: String,
    pub(crate) at_ms: i64,
    pub(crate) model: String,
    pub(crate) tokens: i64,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Line {
    #[serde(rename = "type")]
    kind: Option<String>,
    timestamp: Option<String>,
    message: Option<LineMessage>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct LineMessage {
    id: Option<String>,
    model: Option<String>,
    usage: Option<Usage>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Usage {
    #[serde(rename = "input_tokens")]
    input: Option<u64>,
    #[serde(rename = "cache_creation_input_tokens")]
    cache_creation: Option<u64>,
    #[serde(rename = "cache_read_input_tokens")]
    cache_read: Option<u64>,
    #[serde(rename = "output_tokens")]
    output: Option<u64>,
}

impl Usage {
    fn total(&self) -> i64 {
        let sum = [
            self.input,
            self.cache_creation,
            self.cache_read,
            self.output,
        ]
        .into_iter()
        .flatten()
        .fold(0_u64, u64::saturating_add);
        i64::try_from(sum).unwrap_or(i64::MAX)
    }
}

fn plain(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn copy_file(name: &str) -> bool {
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

fn message_of(bytes: &[u8]) -> Option<(String, i64, String, i64)> {
    if !bytes.windows(7).any(|w| w == b"\"usage\"") {
        return None;
    }
    let line: Line = serde_json::from_slice(bytes).ok()?;
    if line.kind.as_deref() != Some("assistant") {
        return None;
    }
    let msg = line.message?;
    let usage = msg.usage?;
    let id = msg.id.filter(|s| !s.is_empty())?;
    let at_ms = parse_rfc3339(line.timestamp.as_deref()?)?;
    Some((
        id,
        at_ms,
        msg.model.unwrap_or_else(|| "unknown".to_string()),
        usage.total(),
    ))
}

type Folded = BTreeMap<String, (i64, String, i64)>;

fn fold(messages: &mut Folded, id: String, at_ms: i64, model: String, tokens: i64) {
    messages
        .entry(id)
        .and_modify(|(first_ms, first_model, most)| {
            if at_ms < *first_ms {
                *first_ms = at_ms;
                first_model.clone_from(&model);
            }
            *most = (*most).max(tokens);
        })
        .or_insert((at_ms, model, tokens));
}

fn read_err(path: &Path) -> impl Fn(std::io::Error) -> String + '_ {
    move |e| format!("read {}: {e}", path.display())
}

fn read_lines(
    reader: impl Read,
    path: &Path,
    messages: &mut Folded,
    tail: &mut Folded,
) -> Result<u64, String> {
    let mut reader = std::io::BufReader::new(reader);
    let mut bytes = Vec::new();
    let mut whole = 0_u64;
    loop {
        bytes.clear();
        let read = reader
            .read_until(b'\n', &mut bytes)
            .map_err(read_err(path))?;
        if read == 0 {
            return Ok(whole);
        }
        let ended = bytes.last() == Some(&b'\n');
        if ended {
            whole += u64::try_from(read).unwrap_or(u64::MAX);
        }
        if let Some((id, at_ms, model, tokens)) = message_of(&bytes) {
            fold(
                if ended { messages } else { tail },
                id,
                at_ms,
                model,
                tokens,
            );
        }
    }
}

const HEAD_BYTES: u64 = 4096;
const MAX_KEPT_FILES_PER_ARCHIVE: usize = 4096;

#[derive(Default)]
struct Kept {
    length: u64,
    modified: Option<SystemTime>,
    head: Vec<u8>,
    whole: u64,
    messages: Folded,
}

static KEPT: Mutex<BTreeMap<PathBuf, BTreeMap<PathBuf, Kept>>> = Mutex::new(BTreeMap::new());

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Parsed {
    pub(crate) whole_files: u64,
    pub(crate) bytes: u64,
}

fn read_file(
    path: &Path,
    kept: Option<Kept>,
    messages: &mut Folded,
    parsed: &mut Parsed,
) -> Result<Kept, String> {
    let mut file =
        std::fs::File::open(path).map_err(|e| format!("open {}: {e}", path.display()))?;
    let meta = file.metadata().map_err(read_err(path))?;
    let (length, modified) = (meta.len(), meta.modified().ok());
    let mut head = Vec::new();
    (&mut file)
        .take(HEAD_BYTES)
        .read_to_end(&mut head)
        .map_err(read_err(path))?;
    let mut kept = kept
        .filter(|k| {
            head.starts_with(&k.head)
                && (length > k.length || (length == k.length && modified == k.modified))
        })
        .unwrap_or_else(|| {
            parsed.whole_files += 1;
            Kept::default()
        });
    file.seek(std::io::SeekFrom::Start(kept.whole))
        .map_err(read_err(path))?;
    let mut tail = Folded::new();
    let whole = read_lines(&mut file, path, &mut kept.messages, &mut tail)?;
    parsed.bytes += length.saturating_sub(kept.whole);
    kept.whole += whole;
    kept.length = length;
    kept.modified = modified;
    kept.head = head;
    for (id, (at_ms, model, tokens)) in kept.messages.iter().chain(&tail) {
        fold(messages, id.clone(), *at_ms, model.clone(), *tokens);
    }
    Ok(kept)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Reach {
    Before,
    From(Option<i64>),
}

pub(crate) fn read_archive(
    archive: &Path,
    not_before_ms: i64,
) -> Result<(Vec<Message>, Reach), String> {
    read_archive_parsed(archive, not_before_ms).map(|(m, r, _)| (m, r))
}

pub(crate) fn read_archive_parsed(
    archive: &Path,
    not_before_ms: i64,
) -> Result<(Vec<Message>, Reach, Parsed), String> {
    let mut all_kept = KEPT
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut kept = all_kept.remove(archive).unwrap_or_default();
    let mut now_kept = BTreeMap::new();
    let mut parsed = Parsed::default();
    let read = read_agents(
        archive,
        not_before_ms,
        &mut kept,
        &mut now_kept,
        &mut parsed,
    );
    if now_kept.len() > MAX_KEPT_FILES_PER_ARCHIVE {
        let excess = now_kept.len() - MAX_KEPT_FILES_PER_ARCHIVE;
        let mut by_age: Vec<_> = now_kept
            .iter()
            .map(|(p, e)| (e.modified, p.clone()))
            .collect();
        by_age.sort();
        for (_, path) in by_age.into_iter().take(excess) {
            now_kept.remove(&path);
        }
    }
    all_kept.insert(archive.to_path_buf(), now_kept);
    read.map(|(m, r)| (m, r, parsed))
}

fn read_agents(
    archive: &Path,
    not_before_ms: i64,
    kept: &mut BTreeMap<PathBuf, Kept>,
    now_kept: &mut BTreeMap<PathBuf, Kept>,
    parsed: &mut Parsed,
) -> Result<(Vec<Message>, Reach), String> {
    let agents = match std::fs::read_dir(archive) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok((Vec::new(), Reach::From(None)));
        }
        Err(e) => return Err(format!("read {}: {e}", archive.display())),
    };
    let mut agent_names: Vec<String> = agents
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_ok_and(|k| k.is_dir()))
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| plain(n))
        .collect();
    agent_names.sort();
    let (mut out, mut older) = (Vec::new(), false);
    for agent in agent_names {
        let dir = archive.join(&agent);
        let mut files = Vec::new();
        for entry in std::fs::read_dir(&dir)
            .map_err(read_err(&dir))?
            .filter_map(Result::ok)
            .filter(|e| e.file_type().is_ok_and(|k| k.is_file()))
        {
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            if !copy_file(&name) {
                continue;
            }
            if written_since(&entry, not_before_ms) {
                files.push(name);
            } else {
                older = true;
                let path = dir.join(&name);
                if let Some(prev) = kept.remove(&path) {
                    now_kept.insert(path, prev);
                }
            }
        }
        files.sort();
        let mut messages = Folded::new();
        for file in files {
            let path = dir.join(file);
            let k = read_file(&path, kept.remove(&path), &mut messages, parsed)?;
            now_kept.insert(path, k);
        }
        out.extend(
            messages
                .into_iter()
                .map(|(id, (at_ms, model, tokens))| Message {
                    agent: agent.clone(),
                    id,
                    at_ms,
                    model,
                    tokens,
                }),
        );
    }
    out.sort_by(|a, b| (a.at_ms, &a.agent, &a.id).cmp(&(b.at_ms, &b.agent, &b.id)));
    let reach = if older {
        Reach::Before
    } else {
        Reach::From(out.first().map(|m| m.at_ms))
    };
    Ok((out, reach))
}

fn written_since(entry: &std::fs::DirEntry, not_before_ms: i64) -> bool {
    let Some(modified) = entry.metadata().ok().and_then(|m| m.modified().ok()) else {
        return true;
    };
    let modified_ms = match modified.duration_since(std::time::UNIX_EPOCH) {
        Ok(s) => i64::try_from(s.as_millis()).unwrap_or(i64::MAX),
        Err(b) => -i64::try_from(b.duration().as_millis()).unwrap_or(i64::MAX),
    };
    modified_ms >= not_before_ms.saturating_sub(DAY_MS)
}

#[cfg(test)]
mod tests {
    use std::fs::{File, FileTimes};
    use std::io::Write;
    use std::time::{Duration, UNIX_EPOCH};

    use super::*;

    fn write_transcript(path: &Path, id: &str, ts_iso: &str, mtime_ms: u64) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("mkdir agent");
        }
        let mut file = File::create(path).expect("create jsonl");
        writeln!(
            file,
            r#"{{"type":"assistant","timestamp":"{ts_iso}","message":{{"id":"{id}","model":"claude-sonnet-4","usage":{{"input_tokens":10,"output_tokens":5}}}}}}"#
        )
        .expect("write jsonl");
        let modified = UNIX_EPOCH + Duration::from_millis(mtime_ms);
        file.set_times(FileTimes::new().set_modified(modified))
            .expect("set mtime");
    }

    #[test]
    fn narrow_window_preserves_older_existing_files_across_wide_return() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let archive = std::env::temp_dir().join(format!(
            "spawn-transcript-cache-{}-{nanos}",
            std::process::id()
        ));
        let agent_dir = archive.join("agent-a");
        let old_path = agent_dir.join("old.jsonl");
        let new_path = agent_dir.join("new.jsonl");

        let day_ms_u64 = u64::try_from(DAY_MS).expect("DAY_MS > 0");
        let new_ms = 1_760_000_000_000_u64;
        let old_ms = new_ms - 5 * day_ms_u64;
        write_transcript(&old_path, "msg-old", "2025-10-04T00:00:00Z", old_ms);
        write_transcript(&new_path, "msg-new", "2025-10-09T10:00:00Z", new_ms);

        // 1. Wide read parses both files whole.
        let wide_before = i64::try_from(old_ms - day_ms_u64).expect("i64");
        let (msgs_wide_1, reach_wide_1, parsed_wide_1) =
            read_archive_parsed(&archive, wide_before).expect("wide read 1");
        assert_eq!(msgs_wide_1.len(), 2);
        assert!(matches!(reach_wide_1, Reach::From(Some(_))));
        assert_eq!(parsed_wide_1.whole_files, 2);

        // 2. Narrow window skips `old.jsonl` (`Reach::Before`) but preserves it in cache.
        let narrow_before = i64::try_from(new_ms).expect("i64");
        let (msgs_narrow, reach_narrow, parsed_narrow) =
            read_archive_parsed(&archive, narrow_before).expect("narrow read");
        assert_eq!(msgs_narrow.len(), 1);
        assert_eq!(reach_narrow, Reach::Before);
        assert_eq!(parsed_narrow.whole_files, 0);

        // 3. Returning to wide window reuses cached `old.jsonl` without re-parsing whole file.
        let (msgs_wide_2, _, parsed_wide_2) =
            read_archive_parsed(&archive, wide_before).expect("wide read 2");
        assert_eq!(msgs_wide_2.len(), 2);
        assert_eq!(parsed_wide_2.whole_files, 0);
        assert_eq!(parsed_wide_2.bytes, 0);

        // 4. Deleted file is dropped automatically when absent on disk.
        std::fs::remove_file(&old_path).expect("remove old.jsonl");
        let (msgs_after_del, _, _) =
            read_archive_parsed(&archive, wide_before).expect("read after delete");
        assert_eq!(msgs_after_del.len(), 1);

        let _ = std::fs::remove_dir_all(&archive);
    }
}

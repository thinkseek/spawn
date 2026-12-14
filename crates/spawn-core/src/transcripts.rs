//! The transcript archive: Spawn's own copy of each native session.

use std::sync::Arc;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::event::{EventKind, NewEvent, Source};
use crate::id::{AgentId, ExecutionId, SessionId, WorkspaceId};
use crate::mask::Mask;
use crate::port::{READ_LIMIT, TerminalHost, TranscriptArchive};

/// What a value is replaced by in the archive: `[REDACTED:<name>]`.
pub const ARCHIVE_MARKER: &str = "REDACTED";

/// Why a copy stopped when the mask went stale between its build and an
pub const MASK_CHANGED: &str =
    "the credential files changed after the mask was built; copied on the next pass";

/// Where a copy stands in the transcript (objective 175), replaced whole
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CopySource {
    /// Byte length of the archived copy file when this record was written.
    pub archive_length: u64,
    /// Byte offset reached in the live engine transcript file.
    pub source_offset: u64,
    /// Hex SHA-256 of up to the trailing `OVERLAP` source bytes before `source_offset`.
    pub tail_sha256: String,
    /// Whether any copied byte in this copy passed through a credential mask.
    pub masked: bool,
}

impl CopySource {
    /// The record as one JSON line.
    pub fn to_json(&self) -> String {
        serde_json::to_string(self).unwrap_or_default()
    }

    /// A record written by [`Self::to_json`]; `None` when it is not one.
    pub fn from_json(bytes: &[u8]) -> Option<Self> {
        serde_json::from_slice(bytes).ok()
    }
}

pub(crate) struct Masking<'a> {
    pub mask: Arc<Mask>,
    pub current: &'a dyn Fn() -> bool,
}

pub(crate) fn tail_sha256(bytes: &[u8]) -> String {
    let width = usize::try_from(OVERLAP)
        .unwrap_or(usize::MAX)
        .min(bytes.len());
    let digest = Sha256::digest(&bytes[bytes.len() - width..]);
    digest.iter().fold(String::new(), |mut hex, byte| {
        use std::fmt::Write as _;
        let _ = write!(hex, "{byte:02x}");
        hex
    })
}

/// Where the archive stands with one native session's transcript, as the
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchiveProgress {
    /// Agent that owns the archived native transcript.
    pub agent: AgentId,
    /// Engine-assigned native session identifier.
    pub native: String,
    /// Spawn session associated with the transcript.
    pub session: SessionId,
    /// The execution that ran the session last.
    pub execution: ExecutionId,
    /// Its workspace: where the transcript is read from
    pub workspace: WorkspaceId,
    /// The execution had not ended when this was written.
    pub live: bool,
    /// Until when (epoch ms, the Bridge's clock, less a margin for a line
    pub known_ms: i64,
    /// How far into the transcript the archive reaches after the last copy
    pub archived: Option<u64>,
    /// The time of the first line the archive lacks (its `timestamp`;
    pub behind_ms: Option<i64>,
}

impl ArchiveProgress {
    /// Whether the archive may lack a line written before `until_ms`.
    pub fn holds_open(&self, until_ms: i64) -> bool {
        self.behind_ms.is_some_and(|at| at < until_ms) || (self.live && self.known_ms < until_ms)
    }

    /// The record as one JSON line.
    pub fn to_json(&self) -> String {
        serde_json::to_string(self).unwrap_or_default()
    }

    /// A record written by [`Self::to_json`]; `None` when it is not one.
    pub fn from_json(bytes: &[u8]) -> Option<Self> {
        serde_json::from_slice(bytes).ok()
    }
}

/// Whether a window ending at `until_ms` is still settling: some record
pub fn settling(progress: &[ArchiveProgress], until_ms: i64) -> bool {
    progress.iter().any(|record| record.holds_open(until_ms))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Archived {
    pub copied: u64,
    pub length: Option<u64>,
    pub offset: Option<u64>,
    pub gone: bool,
}

const OVERLAP: u64 = 4096;

#[cfg(test)]
fn archive(
    host: &dyn TerminalHost,
    archive: &dyn TranscriptArchive,
    workspace: &WorkspaceId,
    path: &str,
    agent: &AgentId,
    native: &str,
) -> Result<u64, String> {
    archive_to(host, archive, None, workspace, path, agent, native).map(|done| done.copied)
}

struct Standing {
    copy: usize,
    length: u64,
    offset: u64,
    sha: String,
    masked: bool,
}

impl Standing {
    fn fresh(copy: usize) -> Self {
        Self {
            copy,
            length: 0,
            offset: 0,
            sha: tail_sha256(b""),
            masked: false,
        }
    }
}

fn standing(
    archive: &dyn TranscriptArchive,
    agent: &AgentId,
    native: &str,
) -> Result<(Standing, Option<u64>), String> {
    let copies = archive
        .copies(agent, native)
        .map_err(|error| error.to_string())?;
    let Some(&length) = copies.last() else {
        return Ok((Standing::fresh(0), None));
    };
    let copy = copies.len() - 1;
    let record = archive
        .source(agent, native, copy)
        .map_err(|error| error.to_string())?;
    let standing = match record {
        Some(record) if record.archive_length == length => Standing {
            copy,
            length,
            offset: record.source_offset,
            sha: record.tail_sha256,
            masked: record.masked,
        },
        Some(_) => Standing::fresh(copy + 1),
        None => {
            let width = length.min(OVERLAP);
            let tail = archive
                .read(
                    agent,
                    native,
                    copy,
                    length - width,
                    usize::try_from(width).unwrap_or(usize::MAX),
                )
                .map_err(|error| error.to_string())?;
            Standing {
                copy,
                length,
                offset: length,
                sha: tail_sha256(&tail),
                masked: false,
            }
        }
    };
    Ok((standing, Some(length)))
}

pub(crate) fn archive_to(
    host: &dyn TerminalHost,
    archive: &dyn TranscriptArchive,
    masking: Option<&Masking<'_>>,
    workspace: &WorkspaceId,
    path: &str,
    agent: &AgentId,
    native: &str,
) -> Result<Archived, String> {
    let read = |offset: u64| {
        host.read_from(workspace, path, offset)
            .map_err(|error| format!("read {path}: {error}"))
    };
    let (mut at, latest) = standing(archive, agent, native)?;
    let start = at.offset - at.offset.min(OVERLAP);
    let width = usize::try_from(at.offset - start).unwrap_or(usize::MAX);
    let Some(mut bytes) = read(start)? else {
        return Ok(Archived {
            copied: 0,
            length: latest,
            offset: latest.map(|_| at.offset),
            gone: true,
        });
    };
    let mut full = bytes.len() >= READ_LIMIT;
    let mut tail: Vec<u8>;
    if bytes.len() >= width && tail_sha256(&bytes[..width]) == at.sha {
        tail = bytes.drain(..width).collect();
    } else {
        at = Standing::fresh(at.copy + 1);
        tail = Vec::new();
        bytes = read(0)?.unwrap_or_default();
        full = bytes.len() >= READ_LIMIT;
    }
    let mut total = 0;
    loop {
        let take = match masking {
            Some(_) => bytes
                .iter()
                .rposition(|byte| *byte == b'\n')
                .map_or(0, |newline| newline + 1),
            None => bytes.len(),
        };
        if take > 0 {
            let chunk = &bytes[..take];
            let out = match masking {
                Some(masking) => {
                    if !(masking.current)() {
                        return Err(MASK_CHANGED.to_string());
                    }
                    masking.mask.bytes(chunk)
                }
                None => chunk.to_vec(),
            };
            archive
                .append(agent, native, at.copy, at.length, &out)
                .map_err(|error| error.to_string())?;
            let grown = u64::try_from(out.len()).unwrap_or(u64::MAX);
            at.length += grown;
            total += grown;
            at.offset += u64::try_from(take).unwrap_or(u64::MAX);
            at.masked |= masking.is_some();
            tail.extend_from_slice(chunk);
            let keep = usize::try_from(OVERLAP).unwrap_or(usize::MAX);
            if tail.len() > keep {
                tail.drain(..tail.len() - keep);
            }
            let record = CopySource {
                archive_length: at.length,
                source_offset: at.offset,
                tail_sha256: tail_sha256(&tail),
                masked: at.masked,
            };
            archive
                .put_source(agent, native, at.copy, &record)
                .map_err(|error| error.to_string())?;
            bytes.drain(..take);
        }
        if !full {
            return Ok(Archived {
                copied: total,
                length: Some(at.length),
                offset: Some(at.offset),
                gone: false,
            });
        }
        let next = at.offset + u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        let more = read(next)?.unwrap_or_default();
        full = more.len() >= READ_LIMIT;
        bytes.extend_from_slice(&more);
    }
}

pub(crate) fn first_line_ms(
    host: &dyn TerminalHost,
    workspace: &WorkspaceId,
    path: &str,
    offset: u64,
) -> Result<Option<i64>, String> {
    let start = offset.saturating_sub(OVERLAP);
    let bytes = host
        .read_from(workspace, path, start)
        .map_err(|error| format!("read {path}: {error}"))?
        .unwrap_or_default();
    let cut = usize::try_from(offset - start).unwrap_or(usize::MAX);
    if bytes.len() <= cut {
        return Ok(None);
    }
    let from = match bytes[..cut].iter().rposition(|byte| *byte == b'\n') {
        Some(newline) => newline + 1,
        None if start == 0 => 0,
        None => return Ok(Some(i64::MIN)),
    };
    let at = bytes[from..].split(|byte| *byte == b'\n').find_map(|line| {
        serde_json::from_slice::<serde_json::Value>(line)
            .ok()?
            .get("timestamp")?
            .as_str()
            .and_then(parse_rfc3339_ms)
    });
    Ok(Some(at.unwrap_or(i64::MIN)))
}

use crate::time::parse_rfc3339_ms;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Restored {
    /// The file was missing, and `bytes` were put back.
    Written { bytes: u64 },
    /// The file held `had` bytes and the archive more: it was replaced by
    Replaced { bytes: u64, had: u64 },
    /// The archive holds more than the file, but the file, `had` bytes, was
    Left { had: u64 },
}

pub(crate) struct Keeper<'a> {
    pub archive: &'a dyn TranscriptArchive,
    pub mask: Result<Option<Masking<'a>>, &'a str>,
}

pub(crate) fn restore(
    host: &dyn TerminalHost,
    keeper: Option<Keeper<'_>>,
    workspace: &WorkspaceId,
    path: &str,
    agent: &AgentId,
    native: &str,
    read_before: bool,
) -> Result<Option<Restored>, String> {
    let present = host
        .read_from(workspace, path, 0)
        .map_err(|error| format!("read {path}: {error}"))?
        .is_some();
    let Some(keeper) = keeper else {
        if !present && read_before {
            return Err(gone_without_copy(native, path));
        }
        return Ok(None);
    };
    let archive = keeper.archive;
    let unarchived = present && !archived_first(host, &keeper, workspace, path, agent, native)?;
    let copies = archive
        .copies(agent, native)
        .map_err(|error| error.to_string())?;
    if copies.is_empty() {
        if !present && read_before {
            return Err(gone_without_copy(native, path));
        }
        return Ok(None);
    }
    let length_of = |bytes: &[u8]| u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    if present && unarchived {
        let current = read_file(host, workspace, path)?;
        return Ok(Some(Restored::Left {
            had: length_of(&current),
        }));
    }
    if present && copies.len() == 1 {
        return Ok(None);
    }
    let (all, masked) = read_copies(archive, agent, native, &copies)?;
    let joined = whole(&all);
    let length = length_of(&joined);
    let stands = || {
        let latest = copies.len() - 1;
        archive
            .put_source(
                agent,
                native,
                latest,
                &CopySource {
                    archive_length: copies[latest],
                    source_offset: length,
                    tail_sha256: tail_sha256(&joined),
                    masked,
                },
            )
            .map_err(|error| format!("restore {path}: its copy's record: {error}"))
    };
    if !present {
        host.write_new(workspace, path, &joined)
            .map_err(|error| format!("restore {path}: {error}"))?;
        stands()?;
        return Ok(Some(Restored::Written { bytes: length }));
    }
    let current = read_file(host, workspace, path)?;
    if joined == current {
        return Ok(None);
    }
    if masked || all.last() != Some(&current) {
        return Ok(Some(Restored::Left {
            had: length_of(&current),
        }));
    }
    let replaced = host
        .replace_grown(workspace, path, &joined, &current)
        .map_err(|error| format!("restore {path}: {error}"))?;
    if !replaced {
        return Err(format!(
            "{path} changed while it was being restored; the resume waits for the next pass"
        ));
    }
    stands()?;
    Ok(Some(Restored::Replaced {
        bytes: length,
        had: length_of(&current),
    }))
}

fn archived_first(
    host: &dyn TerminalHost,
    keeper: &Keeper<'_>,
    workspace: &WorkspaceId,
    path: &str,
    agent: &AgentId,
    native: &str,
) -> Result<bool, String> {
    let Ok(masking) = &keeper.mask else {
        return Ok(false);
    };
    match archive_to(
        host,
        keeper.archive,
        masking.as_ref(),
        workspace,
        path,
        agent,
        native,
    ) {
        Err(error) if error == MASK_CHANGED => Ok(false),
        Err(error) => Err(error),
        Ok(_) => Ok(true),
    }
}

fn read_copies(
    archive: &dyn TranscriptArchive,
    agent: &AgentId,
    native: &str,
    copies: &[u64],
) -> Result<(Vec<Vec<u8>>, bool), String> {
    let mut all = Vec::with_capacity(copies.len());
    let mut masked = false;
    for (copy, length) in copies.iter().enumerate() {
        let bytes = read_copy(archive, agent, native, copy, *length)?;
        masked |= match archive
            .source(agent, native, copy)
            .map_err(|error| error.to_string())?
        {
            Some(record) => record.masked,
            None => holds_marker(&bytes),
        };
        all.push(bytes);
    }
    Ok((all, masked))
}

fn holds_marker(bytes: &[u8]) -> bool {
    let marker = format!("[{ARCHIVE_MARKER}:");
    bytes
        .windows(marker.len())
        .any(|window| window == marker.as_bytes())
}

fn gone_without_copy(native: &str, path: &str) -> String {
    format!(
        "the transcript of native session {native} is gone from {path} and the transcript \
         archive holds no copy; resuming would start the agent blank under its old id"
    )
}

fn read_copy(
    archive: &dyn TranscriptArchive,
    agent: &AgentId,
    native: &str,
    copy: usize,
    length: u64,
) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::new();
    while u64::try_from(bytes.len()).unwrap_or(u64::MAX) < length {
        let offset = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        let chunk = archive
            .read(agent, native, copy, offset, READ_LIMIT)
            .map_err(|error| error.to_string())?;
        if chunk.is_empty() {
            return Err(format!(
                "copy {copy} of the transcript of {native} ends at {offset} bytes, not {length}"
            ));
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

fn read_file(
    host: &dyn TerminalHost,
    workspace: &WorkspaceId,
    path: &str,
) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::new();
    loop {
        let offset = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        let chunk = host
            .read_from(workspace, path, offset)
            .map_err(|error| format!("read {path}: {error}"))?
            .unwrap_or_default();
        if chunk.is_empty() {
            return Ok(bytes);
        }
        bytes.extend_from_slice(&chunk);
    }
}

fn whole(copies: &[Vec<u8>]) -> Vec<u8> {
    let mut joined: Vec<u8> = Vec::new();
    for copy in copies {
        if copy.starts_with(&joined) {
            joined.clone_from(copy);
            continue;
        }
        let shared = joined
            .iter()
            .zip(copy.iter())
            .take_while(|(a, b)| a == b)
            .count();
        let from = copy[..shared]
            .iter()
            .rposition(|byte| *byte == b'\n')
            .map_or(0, |newline| newline + 1);
        let rest = &copy[from..];
        if shared == copy.len() || rest.is_empty() {
            continue;
        }
        let known = uuids(&joined);
        if uuids(rest).iter().any(|uuid| known.contains(uuid)) {
            joined.clone_from(copy);
            continue;
        }
        if !joined.is_empty() && !joined.ends_with(b"\n") {
            joined.push(b'\n');
        }
        joined.extend_from_slice(rest);
    }
    joined
}

fn uuids(bytes: &[u8]) -> std::collections::HashSet<String> {
    bytes
        .split(|byte| *byte == b'\n')
        .filter_map(|line| serde_json::from_slice::<serde_json::Value>(line).ok())
        .filter_map(|line| {
            line.get("uuid")
                .and_then(|uuid| uuid.as_str())
                .map(str::to_string)
        })
        .collect()
}

pub(crate) fn read_from_transcript(event: &NewEvent) -> bool {
    event.source == Source::Claude
        && matches!(
            event.kind,
            EventKind::MessageReceived {}
                | EventKind::MessageTaken { .. }
                | EventKind::ToolStarted { .. }
                | EventKind::ToolCompleted { .. }
                | EventKind::ToolFailed { .. }
                | EventKind::TurnStopped { .. }
                | EventKind::TurnFailed { .. }
                | EventKind::JobStarted { .. }
                | EventKind::JobEnded { .. }
                | EventKind::NativeSessionStarted {
                    engine_version: Some(_),
                    ..
                }
        )
}

#[cfg(all(test, feature = "testing"))]
mod tests {
    use std::sync::Arc;

    use super::{
        ArchiveProgress, Keeper, Restored, archive, archive_to, first_line_ms, parse_rfc3339_ms,
        restore, settling, whole,
    };
    use crate::id::{AgentId, WorkspaceId};
    use crate::id::{ExecutionId, SessionId};
    use crate::memory::MemoryStore;
    use crate::port::{READ_LIMIT, TerminalHost, TranscriptArchive};
    use crate::time::SystemClock;

    const PATH: &str = "/projects/-w/n1.jsonl";

    fn setup() -> (MemoryStore, AgentId, WorkspaceId) {
        (
            MemoryStore::new("shop", Arc::new(SystemClock)),
            AgentId::new("agent_one").expect("valid agent"),
            WorkspaceId::new("w:/w").expect("valid workspace"),
        )
    }

    fn step(store: &MemoryStore, agent: &AgentId, workspace: &WorkspaceId) -> u64 {
        archive(store, store, workspace, PATH, agent, "n1").expect("archive")
    }

    fn copies(store: &MemoryStore, agent: &AgentId) -> Vec<Vec<u8>> {
        let lengths = store.copies(agent, "n1").expect("copies");
        (0..lengths.len())
            .map(|copy| {
                store
                    .read(agent, "n1", copy, 0, usize::MAX)
                    .expect("read copy")
            })
            .collect()
    }

    #[test]
    fn what_the_engine_appends_is_copied_once() {
        let (store, agent, workspace) = setup();
        assert_eq!(step(&store, &agent, &workspace), 0, "no file yet");
        assert!(copies(&store, &agent).is_empty());
        store.append_file(PATH, "{\"a\":1}\n");
        assert_eq!(step(&store, &agent, &workspace), 8);
        assert_eq!(step(&store, &agent, &workspace), 0, "nothing new");
        store.append_file(PATH, "{\"b\":2}\n{\"c\"");
        assert_eq!(step(&store, &agent, &workspace), 12);
        assert_eq!(
            copies(&store, &agent),
            vec![b"{\"a\":1}\n{\"b\":2}\n{\"c\"".to_vec()]
        );
    }

    #[test]
    fn a_copy_says_how_long_the_archive_is_after_it() {
        let (store, agent, workspace) = setup();
        let copy = |store: &MemoryStore| {
            archive_to(store, store, None, &workspace, PATH, &agent, "n1").expect("archive")
        };
        assert_eq!(copy(&store).length, None, "nothing archived, no file");
        store.append_file(PATH, "{\"a\":1}\n");
        assert_eq!(copy(&store).length, Some(8));
        let again = copy(&store);
        assert_eq!((again.copied, again.length), (0, Some(8)));
    }

    #[test]
    fn rfc3339_times_read_as_epoch_milliseconds() {
        assert_eq!(parse_rfc3339_ms("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_rfc3339_ms("1970-01-01T00:00:01.5Z"), Some(1_500));
        assert_eq!(
            parse_rfc3339_ms("2026-11-10T08:15:30.123Z"),
            Some(1_794_298_530_123)
        );
        assert_eq!(
            parse_rfc3339_ms("2026-11-10T09:15:30.123+01:00"),
            Some(1_794_298_530_123)
        );
        assert_eq!(
            parse_rfc3339_ms("2000-03-01T00:00:00.000Z"),
            Some(951_868_800_000)
        );
        assert_eq!(
            parse_rfc3339_ms("2024-02-29T23:59:59.999999Z"),
            Some(1_709_251_199_999)
        );
        assert_eq!(parse_rfc3339_ms("2024-02-29"), None);
        assert_eq!(parse_rfc3339_ms("2024-13-01T00:00:00Z"), None);
        assert_eq!(parse_rfc3339_ms("not a time at all, no"), None);
    }

    #[test]
    fn the_first_line_the_archive_lacks_is_read_from_its_start() {
        let (store, _, workspace) = setup();
        assert_eq!(
            first_line_ms(&store, &workspace, PATH, 0),
            Ok(None),
            "no file"
        );
        let one = "{\"timestamp\":\"1970-01-01T00:00:01.000Z\"}\n";
        let two = "{\"type\":\"summary\"}\n{\"timestamp\":\"1970-01-01T00:00:02.000Z\"}\n";
        store.append_file(PATH, one);
        store.append_file(PATH, two);
        let length = u64::try_from(one.len() + two.len()).expect("fits");
        let first = u64::try_from(one.len()).expect("fits");
        assert_eq!(first_line_ms(&store, &workspace, PATH, 0), Ok(Some(1_000)));
        assert_eq!(
            first_line_ms(&store, &workspace, PATH, first),
            Ok(Some(2_000))
        );
        assert_eq!(first_line_ms(&store, &workspace, PATH, 5), Ok(Some(1_000)));
        assert_eq!(first_line_ms(&store, &workspace, PATH, length), Ok(None));
        store.append_file(PATH, "{\"half");
        assert_eq!(
            first_line_ms(&store, &workspace, PATH, length),
            Ok(Some(i64::MIN))
        );
    }

    fn record(live: bool, known_ms: i64, behind_ms: Option<i64>) -> ArchiveProgress {
        ArchiveProgress {
            agent: AgentId::new("agent_one").expect("agent"),
            native: "n1".to_string(),
            session: SessionId::new("session_one").expect("session"),
            execution: ExecutionId::new("exec_1").expect("execution"),
            workspace: WorkspaceId::new("w:/w").expect("workspace"),
            live,
            known_ms,
            archived: Some(10),
            behind_ms,
        }
    }

    #[test]
    fn a_window_settles_once_nothing_before_its_end_can_be_missing() {
        let idle = record(true, 100, None);
        assert!(!idle.holds_open(100));
        assert!(idle.holds_open(101), "not known since the window's end");
        assert!(!record(false, 100, None).holds_open(i64::MAX));
        for live in [true, false] {
            let behind = record(live, 100, Some(50));
            assert!(!behind.holds_open(50), "a call after the end holds nothing");
            assert!(behind.holds_open(51));
        }
        assert!(!settling(&[], 1_000));
        assert!(settling(&[idle.clone(), record(false, 0, Some(10))], 20));
        assert!(!settling(&[idle.clone(), record(false, 0, Some(10))], 10));
        let json = idle.to_json();
        assert_eq!(ArchiveProgress::from_json(json.as_bytes()), Some(idle));
        assert_eq!(ArchiveProgress::from_json(b"{\"live\":"), None);
    }

    #[test]
    fn a_shrunk_or_replaced_file_is_copied_whole_under_the_next_copy() {
        let (store, agent, workspace) = setup();
        store.append_file(PATH, "line one\nline two\n");
        step(&store, &agent, &workspace);
        store.replace_file(PATH, b"line one\n");
        step(&store, &agent, &workspace);
        store.replace_file(PATH, b"LINE ONE\n and more\n");
        step(&store, &agent, &workspace);
        store.append_file(PATH, "next\n");
        step(&store, &agent, &workspace);
        assert_eq!(
            copies(&store, &agent),
            vec![
                b"line one\nline two\n".to_vec(),
                b"line one\n".to_vec(),
                b"LINE ONE\n and more\nnext\n".to_vec(),
            ],
            "every earlier copy is kept as it was"
        );
    }

    #[test]
    fn a_file_over_the_read_limit_is_copied_in_reads() {
        let (store, agent, workspace) = setup();
        let big = "x".repeat(READ_LIMIT + 10);
        store.append_file(PATH, &big);
        assert_eq!(
            step(&store, &agent, &workspace),
            u64::try_from(big.len()).expect("fits")
        );
        assert_eq!(copies(&store, &agent)[0].len(), big.len());
    }

    fn keep(store: &MemoryStore) -> Keeper<'_> {
        Keeper {
            archive: store,
            mask: Ok(None),
        }
    }

    fn file(store: &MemoryStore, workspace: &WorkspaceId) -> Vec<u8> {
        store
            .read_from(workspace, PATH, 0)
            .expect("read")
            .expect("present")
    }

    fn restore_kept(
        store: &MemoryStore,
        agent: &AgentId,
        workspace: &WorkspaceId,
        read_before: bool,
    ) -> Result<Option<Restored>, String> {
        restore(
            store,
            Some(keep(store)),
            workspace,
            PATH,
            agent,
            "n1",
            read_before,
        )
    }

    fn restore_masked(
        store: &MemoryStore,
        agent: &AgentId,
        workspace: &WorkspaceId,
        current: &dyn Fn() -> bool,
    ) -> Result<Option<Restored>, String> {
        restore(
            store,
            Some(masked_keeper(store, current)),
            workspace,
            PATH,
            agent,
            "n1",
            true,
        )
    }

    #[test]
    fn a_missing_transcript_is_restored_from_the_latest_copy() {
        let (store, agent, workspace) = setup();
        store.append_file(PATH, "old\n");
        step(&store, &agent, &workspace);
        store.replace_file(PATH, b"new\n");
        step(&store, &agent, &workspace);
        store.remove_file(PATH);
        assert_eq!(
            restore_kept(&store, &agent, &workspace, true),
            Ok(Some(Restored::Written { bytes: 8 }))
        );
        assert_eq!(file(&store, &workspace), b"old\nnew\n");
        assert_eq!(restore_kept(&store, &agent, &workspace, true), Ok(None));
        store.append_file(PATH, "more\n");
        step(&store, &agent, &workspace);
        assert_eq!(file(&store, &workspace), b"old\nnew\nmore\n");
    }

    #[test]
    fn a_transcript_that_lost_its_head_is_restored_whole() {
        for archived in [true, false] {
            let (store, agent, workspace) = setup();
            store.append_file(PATH, "a\nb\n");
            step(&store, &agent, &workspace);
            store.remove_file(PATH);
            store.append_file(PATH, "c\n");
            if archived {
                step(&store, &agent, &workspace);
            }
            assert_eq!(
                restore_kept(&store, &agent, &workspace, true),
                Ok(Some(Restored::Replaced { bytes: 6, had: 2 })),
                "archived {archived}"
            );
            assert_eq!(
                file(&store, &workspace),
                b"a\nb\nc\n",
                "archived {archived}"
            );
            assert_eq!(
                restore_kept(&store, &agent, &workspace, true),
                Ok(None),
                "archived {archived}"
            );
            assert!(copies(&store, &agent).iter().any(|copy| copy == b"a\nb\n"));
            assert!(copies(&store, &agent).iter().any(|copy| copy == b"c\n"));
        }
    }

    #[test]
    fn a_file_the_latest_copy_does_not_hold_is_left_as_it_is() {
        let (store, agent, workspace) = setup();
        store.append_file(PATH, "a\n");
        step(&store, &agent, &workspace);
        let tail = "x".repeat(5000);
        store.replace_file(PATH, format!("{tail}\n").as_bytes());
        step(&store, &agent, &workspace);
        let changed = format!("y{}\nz\n", &tail[1..]);
        store.replace_file(PATH, changed.as_bytes());
        let had = u64::try_from(changed.len()).expect("length");
        for resume in 0..2 {
            assert_eq!(
                restore_kept(&store, &agent, &workspace, true),
                Ok(Some(Restored::Left { had })),
                "resume {resume}"
            );
            assert_eq!(
                file(&store, &workspace),
                changed.as_bytes(),
                "resume {resume}"
            );
        }
    }

    #[test]
    fn a_transcript_cut_short_is_restored_and_one_that_went_on_is_left() {
        let (store, agent, workspace) = setup();
        store.append_file(PATH, "a\nb\n");
        step(&store, &agent, &workspace);
        store.replace_file(PATH, b"a\n");
        assert_eq!(
            restore_kept(&store, &agent, &workspace, true),
            Ok(Some(Restored::Replaced { bytes: 4, had: 2 }))
        );
        assert_eq!(file(&store, &workspace), b"a\nb\n");
        store.append_file(PATH, "c\n");
        assert_eq!(restore_kept(&store, &agent, &workspace, true), Ok(None));
        assert_eq!(file(&store, &workspace), b"a\nb\nc\n");
    }

    #[test]
    fn the_copies_are_joined_without_dropping_a_line() {
        let join =
            |copies: &[&[u8]]| whole(&copies.iter().map(|copy| copy.to_vec()).collect::<Vec<_>>());
        assert_eq!(join(&[b"a\nb\n"]), b"a\nb\n");
        assert_eq!(join(&[b"a\n", b"a\nb\n"]), b"a\nb\n");
        assert_eq!(join(&[b"a\nb\n", b"a\n"]), b"a\nb\n");
        assert_eq!(join(&[b"a\nb\n", b"c\n"]), b"a\nb\nc\n");
        assert_eq!(join(&[b"a\nb\n", b"a\nc\n"]), b"a\nb\nc\n");
        assert_eq!(join(&[b"a\nb", b"c\n"]), b"a\nb\nc\n");
        assert_eq!(
            join(&[b"{\"x\":1}\n", b"{\"y\":2}\n"]),
            b"{\"x\":1}\n{\"y\":2}\n"
        );
        assert_eq!(
            join(&[
                b"{\"uuid\":\"u1\",\"c\":\"go\"}\n{\"uuid\":\"u2\"}\n",
                b"{\"uuid\":\"u1\",\"c\":\"GO\"}\n"
            ]),
            b"{\"uuid\":\"u1\",\"c\":\"GO\"}\n"
        );
        assert_eq!(
            join(&[
                b"{\"uuid\":\"u1\"}\n{\"uuid\":\"u2\"}\n",
                b"{\"uuid\":\"u3\"}\n"
            ]),
            b"{\"uuid\":\"u1\"}\n{\"uuid\":\"u2\"}\n{\"uuid\":\"u3\"}\n"
        );
    }

    #[test]
    fn a_host_that_cannot_replace_says_so() {
        let (store, _agent, workspace) = setup();
        store.append_file(PATH, "c\n");
        assert!(store.replace_grown(&workspace, PATH, b"", b"c\n").is_err());
        assert!(matches!(
            store.replace_grown(&workspace, PATH, b"x\nc\n", b"d\n"),
            Ok(false)
        ));
        assert_eq!(file(&store, &workspace), b"c\n");
    }

    #[test]
    fn a_transcript_gone_without_a_copy_fails_the_resume() {
        let (store, agent, workspace) = setup();
        let gone =
            restore_kept(&store, &agent, &workspace, true).expect_err("events were read from it");
        assert!(gone.contains("start the agent blank"), "{gone}");
        assert!(restore(&store, None, &workspace, PATH, &agent, "n1", true).is_err());
        assert_eq!(restore_kept(&store, &agent, &workspace, false), Ok(None));
    }

    const SECRET: &str = "made-up-token-0123456789";

    fn made_up_mask() -> Arc<crate::mask::Mask> {
        Arc::new(crate::mask::Mask::new(
            &[("cred:TOKEN".to_string(), SECRET.as_bytes().to_vec())],
            super::ARCHIVE_MARKER,
        ))
    }

    fn masked_step(
        store: &MemoryStore,
        agent: &AgentId,
        workspace: &WorkspaceId,
        current: &dyn Fn() -> bool,
    ) -> Result<super::Archived, String> {
        let masking = super::Masking {
            mask: made_up_mask(),
            current,
        };
        archive_to(store, store, Some(&masking), workspace, PATH, agent, "n1")
    }

    fn joined(store: &MemoryStore, agent: &AgentId) -> String {
        String::from_utf8(copies(store, agent).concat()).expect("utf-8")
    }

    #[test]
    fn whole_lines_are_masked_and_a_value_cut_across_passes_is_copied_whole() {
        let (store, agent, workspace) = setup();
        let yes = || true;
        store.append_file(PATH, "{\"a\":\"plain\"}\n{\"b\":\"made-up-tok");
        let first = masked_step(&store, &agent, &workspace, &yes).expect("archive");
        assert_eq!(
            joined(&store, &agent),
            "{\"a\":\"plain\"}\n",
            "the half line waits"
        );
        assert_eq!(first.offset, Some(14));
        store.append_file(PATH, "en-0123456789\"}\n");
        masked_step(&store, &agent, &workspace, &yes).expect("archive");
        assert_eq!(
            joined(&store, &agent),
            "{\"a\":\"plain\"}\n{\"b\":\"[REDACTED:cred:TOKEN]\"}\n"
        );
        assert!(
            String::from_utf8(file(&store, &workspace))
                .expect("utf-8")
                .contains(SECRET)
        );
        let record = store
            .source(&agent, "n1", 0)
            .expect("source")
            .expect("a record");
        assert_eq!(
            record.source_offset,
            u64::try_from(file(&store, &workspace).len()).expect("fits")
        );
        assert_ne!(record.archive_length, record.source_offset);
        assert!(record.masked);
    }

    #[test]
    fn a_masked_copy_goes_on_from_its_record_and_a_replaced_file_is_copied_whole() {
        let (store, agent, workspace) = setup();
        let yes = || true;
        store.append_file(PATH, &format!("one {SECRET}\n"));
        masked_step(&store, &agent, &workspace, &yes).expect("archive");
        store.append_file(PATH, "two\n");
        masked_step(&store, &agent, &workspace, &yes).expect("archive");
        assert_eq!(
            copies(&store, &agent),
            vec![b"one [REDACTED:cred:TOKEN]\ntwo\n".to_vec()]
        );
        store.replace_file(PATH, format!("ONE {SECRET}\n").as_bytes());
        masked_step(&store, &agent, &workspace, &yes).expect("archive");
        assert_eq!(
            copies(&store, &agent),
            vec![
                b"one [REDACTED:cred:TOKEN]\ntwo\n".to_vec(),
                b"ONE [REDACTED:cred:TOKEN]\n".to_vec()
            ]
        );
    }

    #[test]
    fn a_cut_copy_starts_the_next_and_a_copy_without_a_record_goes_on() {
        let (store, agent, workspace) = setup();
        store.append_file(PATH, "a\n");
        step(&store, &agent, &workspace);
        store.forget_copy_sources();
        store.append_file(PATH, "b\n");
        step(&store, &agent, &workspace);
        assert_eq!(copies(&store, &agent), vec![b"a\nb\n".to_vec()], "went on");
        store.append(&agent, "n1", 0, 4, b"c\n").expect("append");
        store.append_file(PATH, "c\nd\n");
        step(&store, &agent, &workspace);
        assert_eq!(
            copies(&store, &agent),
            vec![b"a\nb\nc\n".to_vec(), b"a\nb\nc\nd\n".to_vec()],
            "never appended to again"
        );
    }

    #[test]
    fn a_mask_gone_stale_before_an_append_copies_nothing() {
        let (store, agent, workspace) = setup();
        let no = || false;
        store.append_file(PATH, &format!("{SECRET}\n"));
        let error = masked_step(&store, &agent, &workspace, &no).expect_err("stale");
        assert_eq!(error, super::MASK_CHANGED);
        assert!(copies(&store, &agent).is_empty());
    }

    fn masked_keeper<'a>(store: &'a MemoryStore, current: &'a dyn Fn() -> bool) -> Keeper<'a> {
        Keeper {
            archive: store,
            mask: Ok(Some(super::Masking {
                mask: made_up_mask(),
                current,
            })),
        }
    }

    #[test]
    fn a_gone_file_is_put_back_masked_and_a_present_one_is_left() {
        let (store, agent, workspace) = setup();
        let yes = || true;
        store.append_file(PATH, &format!("{{\"uuid\":\"u1\",\"t\":\"{SECRET}\"}}\n"));
        masked_step(&store, &agent, &workspace, &yes).expect("archive");
        store.replace_file(PATH, b"{\"uuid\":\"u2\"}\n");
        masked_step(&store, &agent, &workspace, &yes).expect("archive");
        assert_eq!(copies(&store, &agent).len(), 2);
        let had = u64::try_from(file(&store, &workspace).len()).expect("fits");
        assert_eq!(
            restore_masked(&store, &agent, &workspace, &yes),
            Ok(Some(Restored::Left { had })),
            "never replaced by masked copies"
        );
        assert_eq!(file(&store, &workspace), b"{\"uuid\":\"u2\"}\n");
        store.forget_copy_sources();
        assert_eq!(
            restore_masked(&store, &agent, &workspace, &yes),
            Ok(Some(Restored::Left { had }))
        );
        store.append_file(PATH, &format!("{SECRET}\n"));
        let before = copies(&store, &agent);
        let gone = Some(Keeper {
            archive: &store as &dyn crate::port::TranscriptArchive,
            mask: Err("the credential file cannot be read"),
        });
        assert!(matches!(
            restore(&store, gone, &workspace, PATH, &agent, "n1", true),
            Ok(Some(Restored::Left { .. }))
        ));
        assert_eq!(
            copies(&store, &agent),
            before,
            "nothing copied without the mask"
        );
        store.remove_file(PATH);
        let restored = restore_masked(&store, &agent, &workspace, &yes);
        assert!(
            matches!(restored, Ok(Some(Restored::Written { .. }))),
            "{restored:?}"
        );
        let back = String::from_utf8(file(&store, &workspace)).expect("utf-8");
        assert!(
            back.contains("[REDACTED:cred:TOKEN]") && !back.contains(SECRET),
            "{back}"
        );
    }

    #[test]
    fn a_restored_file_is_archived_on_in_the_same_copy() {
        let (store, agent, workspace) = setup();
        let yes = || true;
        store.append_file(PATH, &format!("{{\"uuid\":\"u1\",\"t\":\"{SECRET}\"}}\n"));
        masked_step(&store, &agent, &workspace, &yes).expect("archive");
        store.replace_file(PATH, b"{\"uuid\":\"u2\"}\n");
        masked_step(&store, &agent, &workspace, &yes).expect("archive");
        store.remove_file(PATH);
        let Ok(Some(Restored::Written { bytes })) =
            restore_masked(&store, &agent, &workspace, &yes)
        else {
            panic!("put back");
        };
        let before = copies(&store, &agent);
        store.append_file(PATH, "{\"uuid\":\"u3\"}\n");
        masked_step(&store, &agent, &workspace, &yes).expect("archive");
        let after = copies(&store, &agent);
        assert_eq!(after.len(), before.len(), "no new copy");
        let grown = after.concat().len() - before.concat().len();
        assert_eq!(grown, "{\"uuid\":\"u3\"}\n".len());
        assert!(u64::try_from(grown).expect("fits") < bytes);
    }
}

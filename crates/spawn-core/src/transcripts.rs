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
    const SECRET: &str = "made-up-token-0123456789";

    struct Harness {
        store: MemoryStore,
        agent: AgentId,
        workspace: WorkspaceId,
    }

    impl Harness {
        fn new() -> Self {
            Self {
                store: MemoryStore::new("shop", Arc::new(SystemClock)),
                agent: AgentId::new("agent_one").expect("valid agent"),
                workspace: WorkspaceId::new("w:/w").expect("valid workspace"),
            }
        }

        fn append(&self, data: &str) {
            self.store.append_file(PATH, data);
        }

        fn replace(&self, data: &[u8]) {
            self.store.replace_file(PATH, data);
        }

        fn remove(&self) {
            self.store.remove_file(PATH);
        }

        fn step(&self) -> u64 {
            archive(
                &self.store,
                &self.store,
                &self.workspace,
                PATH,
                &self.agent,
                "n1",
            )
            .expect("archive")
        }

        fn archive_raw(&self) -> super::Archived {
            archive_to(
                &self.store,
                &self.store,
                None,
                &self.workspace,
                PATH,
                &self.agent,
                "n1",
            )
            .expect("archive")
        }

        fn copies(&self) -> Vec<Vec<u8>> {
            let lengths = self.store.copies(&self.agent, "n1").expect("copies");
            (0..lengths.len())
                .map(|copy| {
                    self.store
                        .read(&self.agent, "n1", copy, 0, usize::MAX)
                        .expect("read copy")
                })
                .collect()
        }

        fn joined(&self) -> String {
            String::from_utf8(self.copies().concat()).expect("utf-8")
        }

        fn file(&self) -> Vec<u8> {
            self.store
                .read_from(&self.workspace, PATH, 0)
                .expect("read")
                .expect("present")
        }

        fn restore_kept(&self, read_before: bool) -> Result<Option<Restored>, String> {
            let keeper = Keeper {
                archive: &self.store,
                mask: Ok(None),
            };
            restore(
                &self.store,
                Some(keeper),
                &self.workspace,
                PATH,
                &self.agent,
                "n1",
                read_before,
            )
        }

        fn masked_step(&self, current: &dyn Fn() -> bool) -> Result<super::Archived, String> {
            let masking = super::Masking {
                mask: made_up_mask(),
                current,
            };
            archive_to(
                &self.store,
                &self.store,
                Some(&masking),
                &self.workspace,
                PATH,
                &self.agent,
                "n1",
            )
        }

        fn restore_masked(&self, current: &dyn Fn() -> bool) -> Result<Option<Restored>, String> {
            let keeper = Keeper {
                archive: &self.store,
                mask: Ok(Some(super::Masking {
                    mask: made_up_mask(),
                    current,
                })),
            };
            restore(
                &self.store,
                Some(keeper),
                &self.workspace,
                PATH,
                &self.agent,
                "n1",
                true,
            )
        }
    }

    fn made_up_mask() -> Arc<crate::mask::Mask> {
        Arc::new(crate::mask::Mask::new(
            &[("cred:TOKEN".to_string(), SECRET.as_bytes().to_vec())],
            super::ARCHIVE_MARKER,
        ))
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
    fn archive_copy_length_replacement_read_limit_and_cut_contracts() {
        let h = Harness::new();
        assert_eq!(h.step(), 0, "no file yet");
        assert!(h.copies().is_empty());
        h.append("{\"a\":1}\n");
        assert_eq!(h.step(), 8);
        assert_eq!(h.step(), 0, "nothing new");
        h.append("{\"b\":2}\n{\"c\"");
        assert_eq!(h.step(), 12);
        assert_eq!(h.copies(), vec![b"{\"a\":1}\n{\"b\":2}\n{\"c\"".to_vec()]);

        let len_h = Harness::new();
        assert_eq!(len_h.archive_raw().length, None, "nothing archived");
        len_h.append("{\"a\":1}\n");
        assert_eq!(len_h.archive_raw().length, Some(8));
        let again = len_h.archive_raw();
        assert_eq!((again.copied, again.length), (0, Some(8)));

        let repl = Harness::new();
        repl.append("line one\nline two\n");
        repl.step();
        repl.replace(b"line one\n");
        repl.step();
        repl.replace(b"LINE ONE\n and more\n");
        repl.step();
        repl.append("next\n");
        repl.step();
        assert_eq!(
            repl.copies(),
            vec![
                b"line one\nline two\n".to_vec(),
                b"line one\n".to_vec(),
                b"LINE ONE\n and more\nnext\n".to_vec(),
            ]
        );

        let big_h = Harness::new();
        let big = "x".repeat(READ_LIMIT + 10);
        big_h.append(&big);
        assert_eq!(big_h.step(), u64::try_from(big.len()).expect("fits"));
        assert_eq!(big_h.copies()[0].len(), big.len());

        let cut = Harness::new();
        cut.append("a\n");
        cut.step();
        cut.store.forget_copy_sources();
        cut.append("b\n");
        cut.step();
        assert_eq!(cut.copies(), vec![b"a\nb\n".to_vec()], "went on");
        cut.store
            .append(&cut.agent, "n1", 0, 4, b"c\n")
            .expect("append");
        cut.append("c\nd\n");
        cut.step();
        assert_eq!(
            cut.copies(),
            vec![b"a\nb\nc\n".to_vec(), b"a\nb\nc\nd\n".to_vec()],
            "never appended to again"
        );
    }

    #[test]
    fn timestamps_first_line_and_settling_window_contracts() {
        for (input, expected) in [
            ("1970-01-01T00:00:00Z", Some(0)),
            ("1970-01-01T00:00:01.5Z", Some(1_500)),
            ("2026-11-10T08:15:30.123Z", Some(1_794_298_530_123)),
            ("2026-11-10T09:15:30.123+01:00", Some(1_794_298_530_123)),
            ("2000-03-01T00:00:00.000Z", Some(951_868_800_000)),
            ("2024-02-29T23:59:59.999999Z", Some(1_709_251_199_999)),
            ("2024-02-29", None),
            ("2024-13-01T00:00:00Z", None),
            ("not a time at all, no", None),
        ] {
            assert_eq!(parse_rfc3339_ms(input), expected, "{input}");
        }

        let h = Harness::new();
        assert_eq!(first_line_ms(&h.store, &h.workspace, PATH, 0), Ok(None));
        let one = "{\"timestamp\":\"1970-01-01T00:00:01.000Z\"}\n";
        let two = "{\"type\":\"summary\"}\n{\"timestamp\":\"1970-01-01T00:00:02.000Z\"}\n";
        h.append(one);
        h.append(two);
        let first = u64::try_from(one.len()).expect("fits");
        let length = u64::try_from(one.len() + two.len()).expect("fits");
        for (offset, expected) in [
            (0, Some(1_000)),
            (first, Some(2_000)),
            (5, Some(1_000)),
            (length, None),
        ] {
            assert_eq!(
                first_line_ms(&h.store, &h.workspace, PATH, offset),
                Ok(expected)
            );
        }
        h.append("{\"half");
        assert_eq!(
            first_line_ms(&h.store, &h.workspace, PATH, length),
            Ok(Some(i64::MIN))
        );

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
    fn restore_missing_head_cut_and_host_contracts() {
        let missing = Harness::new();
        missing.append("old\n");
        missing.step();
        missing.replace(b"new\n");
        missing.step();
        missing.remove();
        assert_eq!(
            missing.restore_kept(true),
            Ok(Some(Restored::Written { bytes: 8 }))
        );
        assert_eq!(missing.file(), b"old\nnew\n");
        assert_eq!(missing.restore_kept(true), Ok(None));
        missing.append("more\n");
        missing.step();
        assert_eq!(missing.file(), b"old\nnew\nmore\n");

        for archived in [true, false] {
            let h = Harness::new();
            h.append("a\nb\n");
            h.step();
            h.remove();
            h.append("c\n");
            if archived {
                h.step();
            }
            assert_eq!(
                h.restore_kept(true),
                Ok(Some(Restored::Replaced { bytes: 6, had: 2 })),
                "archived {archived}"
            );
            assert_eq!(h.file(), b"a\nb\nc\n", "archived {archived}");
            assert_eq!(h.restore_kept(true), Ok(None), "archived {archived}");
            assert!(h.copies().iter().any(|copy| copy == b"a\nb\n"));
            assert!(h.copies().iter().any(|copy| copy == b"c\n"));
        }

        let cut = Harness::new();
        cut.append("a\nb\n");
        cut.step();
        cut.replace(b"a\n");
        assert_eq!(
            cut.restore_kept(true),
            Ok(Some(Restored::Replaced { bytes: 4, had: 2 }))
        );
        assert_eq!(cut.file(), b"a\nb\n");
        cut.append("c\n");
        assert_eq!(cut.restore_kept(true), Ok(None));
        assert_eq!(cut.file(), b"a\nb\nc\n");

        let host = Harness::new();
        host.append("c\n");
        assert!(
            host.store
                .replace_grown(&host.workspace, PATH, b"", b"c\n")
                .is_err()
        );
        assert!(matches!(
            host.store
                .replace_grown(&host.workspace, PATH, b"x\nc\n", b"d\n"),
            Ok(false)
        ));
        assert_eq!(host.file(), b"c\n");

        let gone_h = Harness::new();
        let gone = gone_h
            .restore_kept(true)
            .expect_err("events were read from it");
        assert!(gone.contains("start the agent blank"), "{gone}");
        assert!(
            restore(
                &gone_h.store,
                None,
                &gone_h.workspace,
                PATH,
                &gone_h.agent,
                "n1",
                true
            )
            .is_err()
        );
        assert_eq!(gone_h.restore_kept(false), Ok(None));
    }

    #[test]
    fn restore_leaves_diverged_file_and_joins_copies_without_dropping_lines() {
        let h = Harness::new();
        h.append("a\n");
        h.step();
        let tail = "x".repeat(5000);
        h.replace(format!("{tail}\n").as_bytes());
        h.step();
        let changed = format!("y{}\nz\n", &tail[1..]);
        h.replace(changed.as_bytes());
        let had = u64::try_from(changed.len()).expect("length");
        for resume in 0..2 {
            assert_eq!(
                h.restore_kept(true),
                Ok(Some(Restored::Left { had })),
                "resume {resume}"
            );
            assert_eq!(h.file(), changed.as_bytes(), "resume {resume}");
        }

        let cases: &[(&[&[u8]], &[u8])] = &[
            (&[b"a\nb\n"], b"a\nb\n"),
            (&[b"a\n", b"a\nb\n"], b"a\nb\n"),
            (&[b"a\nb\n", b"a\n"], b"a\nb\n"),
            (&[b"a\nb\n", b"c\n"], b"a\nb\nc\n"),
            (&[b"a\nb\n", b"a\nc\n"], b"a\nb\nc\n"),
            (&[b"a\nb", b"c\n"], b"a\nb\nc\n"),
            (&[b"{\"x\":1}\n", b"{\"y\":2}\n"], b"{\"x\":1}\n{\"y\":2}\n"),
            (
                &[
                    b"{\"uuid\":\"u1\",\"c\":\"go\"}\n{\"uuid\":\"u2\"}\n",
                    b"{\"uuid\":\"u1\",\"c\":\"GO\"}\n",
                ],
                b"{\"uuid\":\"u1\",\"c\":\"GO\"}\n",
            ),
            (
                &[
                    b"{\"uuid\":\"u1\"}\n{\"uuid\":\"u2\"}\n",
                    b"{\"uuid\":\"u3\"}\n",
                ],
                b"{\"uuid\":\"u1\"}\n{\"uuid\":\"u2\"}\n{\"uuid\":\"u3\"}\n",
            ),
        ];
        for (parts, expected) in cases {
            let owned: Vec<Vec<u8>> = parts.iter().map(|copy| copy.to_vec()).collect();
            assert_eq!(whole(&owned), *expected);
        }
    }

    #[test]
    fn masked_archive_split_line_replacement_and_stale_mask_contracts() {
        let yes = || true;
        let split = Harness::new();
        split.append("{\"a\":\"plain\"}\n{\"b\":\"made-up-tok");
        let first = split.masked_step(&yes).expect("archive");
        assert_eq!(split.joined(), "{\"a\":\"plain\"}\n", "the half line waits");
        assert_eq!(first.offset, Some(14));
        split.append("en-0123456789\"}\n");
        split.masked_step(&yes).expect("archive");
        assert_eq!(
            split.joined(),
            "{\"a\":\"plain\"}\n{\"b\":\"[REDACTED:cred:TOKEN]\"}\n"
        );
        assert!(
            String::from_utf8(split.file())
                .expect("utf-8")
                .contains(SECRET)
        );
        let rec = split
            .store
            .source(&split.agent, "n1", 0)
            .expect("source")
            .expect("record");
        assert_eq!(
            rec.source_offset,
            u64::try_from(split.file().len()).expect("fits")
        );
        assert_ne!(rec.archive_length, rec.source_offset);
        assert!(rec.masked);

        let repl = Harness::new();
        repl.append(&format!("one {SECRET}\n"));
        repl.masked_step(&yes).expect("archive");
        repl.append("two\n");
        repl.masked_step(&yes).expect("archive");
        assert_eq!(
            repl.copies(),
            vec![b"one [REDACTED:cred:TOKEN]\ntwo\n".to_vec()]
        );
        repl.replace(format!("ONE {SECRET}\n").as_bytes());
        repl.masked_step(&yes).expect("archive");
        assert_eq!(
            repl.copies(),
            vec![
                b"one [REDACTED:cred:TOKEN]\ntwo\n".to_vec(),
                b"ONE [REDACTED:cred:TOKEN]\n".to_vec(),
            ]
        );

        let stale = Harness::new();
        let no = || false;
        stale.append(&format!("{SECRET}\n"));
        assert_eq!(
            stale.masked_step(&no).expect_err("stale"),
            super::MASK_CHANGED
        );
        assert!(stale.copies().is_empty());
    }

    #[test]
    fn masked_restore_and_same_copy_continuation_contracts() {
        let yes = || true;
        let h = Harness::new();
        h.append(&format!("{{\"uuid\":\"u1\",\"t\":\"{SECRET}\"}}\n"));
        h.masked_step(&yes).expect("archive");
        h.replace(b"{\"uuid\":\"u2\"}\n");
        h.masked_step(&yes).expect("archive");
        assert_eq!(h.copies().len(), 2);
        let had = u64::try_from(h.file().len()).expect("fits");
        assert_eq!(
            h.restore_masked(&yes),
            Ok(Some(Restored::Left { had })),
            "never replaced by masked copies"
        );
        assert_eq!(h.file(), b"{\"uuid\":\"u2\"}\n");
        h.store.forget_copy_sources();
        assert_eq!(h.restore_masked(&yes), Ok(Some(Restored::Left { had })));
        h.append(&format!("{SECRET}\n"));
        let before = h.copies();
        let gone = Some(Keeper {
            archive: &h.store as &dyn crate::port::TranscriptArchive,
            mask: Err("the credential file cannot be read"),
        });
        assert!(matches!(
            restore(&h.store, gone, &h.workspace, PATH, &h.agent, "n1", true),
            Ok(Some(Restored::Left { .. }))
        ));
        assert_eq!(h.copies(), before, "nothing copied without the mask");
        h.remove();
        let restored = h.restore_masked(&yes);
        assert!(
            matches!(restored, Ok(Some(Restored::Written { .. }))),
            "{restored:?}"
        );
        let back = String::from_utf8(h.file()).expect("utf-8");
        assert!(
            back.contains("[REDACTED:cred:TOKEN]") && !back.contains(SECRET),
            "{back}"
        );

        let cont = Harness::new();
        cont.append(&format!("{{\"uuid\":\"u1\",\"t\":\"{SECRET}\"}}\n"));
        cont.masked_step(&yes).expect("archive");
        cont.replace(b"{\"uuid\":\"u2\"}\n");
        cont.masked_step(&yes).expect("archive");
        cont.remove();
        let Ok(Some(Restored::Written { bytes })) = cont.restore_masked(&yes) else {
            panic!("put back");
        };
        let before = cont.copies();
        cont.append("{\"uuid\":\"u3\"}\n");
        cont.masked_step(&yes).expect("archive");
        let after = cont.copies();
        assert_eq!(after.len(), before.len(), "no new copy");
        let grown = after.concat().len() - before.concat().len();
        assert_eq!(grown, "{\"uuid\":\"u3\"}\n".len());
        assert!(u64::try_from(grown).expect("fits") < bytes);
    }
}

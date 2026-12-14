//! Canonical `spawn-commit-v2` object codec, AI provenance model, and dual `V1`/`V2` [`CommitObject`].

use std::collections::BTreeSet;
use std::fmt::{self, Write as _};
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::chunker::CHUNK_MAX;
use crate::merkle::{SNAPSHOT_MAGIC, parse_strict_usize, read_line};
use crate::{CasError, Digest, OnDamage, Snapshot, Store, WriteBarrier, sha256_of};

/// Magic header for canonical `spawn-commit-v2` commit objects.
pub const COMMIT_V2_MAGIC: &[u8] = b"spawn-commit-v2\n";
const MAX_PARENTS: usize = 1_024;
const MAX_HEADER_VALUE_LEN: usize = 1_024;

/// Closed sum type over `spawn-snapshot-v1` and `spawn-commit-v2` commit objects.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommitObject {
    /// Legacy `spawn-snapshot-v1` Git-envelope commit object.
    V1(Snapshot),
    /// Self-proving `spawn-commit-v2` code-state + AI-provenance commit object.
    V2(CommitV2),
}

impl CommitObject {
    /// Decode either `spawn-snapshot-v1` or `spawn-commit-v2` by magic header.
    pub fn decode(bytes: &[u8]) -> Result<Self, CasError> {
        if bytes.starts_with(SNAPSHOT_MAGIC) {
            Snapshot::decode(bytes).map(Self::V1)
        } else if bytes.starts_with(COMMIT_V2_MAGIC) {
            CommitV2::decode(bytes).map(Self::V2)
        } else {
            Err(CasError::BadFormat("unknown commit object header"))
        }
    }

    /// Encode this commit object into its canonical wire representation.
    pub fn encode(&self) -> Result<Vec<u8>, CasError> {
        match self {
            Self::V1(s) => s.encode(),
            Self::V2(c) => c.encode(),
        }
    }

    /// Root `spawn-tree-v1` SHA-256 digest of this commit object.
    pub const fn tree(&self) -> &Digest {
        match self {
            Self::V1(s) => &s.tree,
            Self::V2(c) => &c.tree,
        }
    }

    /// Parent commit digests in first-parent order.
    pub fn parents(&self) -> &[Digest] {
        match self {
            Self::V1(s) => &s.parents,
            Self::V2(c) => &c.parents,
        }
    }

    /// Commit timestamp in Unix epoch milliseconds.
    pub fn created_at_ms(&self) -> Option<i64> {
        match self {
            Self::V1(s) => parse_v1_committer_ms(&s.commit_body),
            Self::V2(c) => Some(c.at_ms),
        }
    }

    /// Commit message UTF-8 text.
    pub fn message_text(&self) -> Option<&str> {
        match self {
            Self::V1(s) => parse_v1_message(&s.commit_body),
            Self::V2(c) => Some(c.intent.message.as_str()),
        }
    }

    /// First line of the commit message.
    pub fn message_subject(&self) -> Option<&str> {
        self.message_text()
            .map(|m| m.split('\n').next().unwrap_or(""))
    }

    /// Raw Git commit body bytes when embedded.
    pub fn git_compat_body(&self) -> Option<&[u8]> {
        match self {
            Self::V1(s) => Some(&s.commit_body),
            Self::V2(c) => c.git_compat_body.as_deref(),
        }
    }

    /// Borrow the underlying [`CommitV2`] if `V2`.
    pub const fn as_v2(&self) -> Option<&CommitV2> {
        match self {
            Self::V1(_) => None,
            Self::V2(c) => Some(c),
        }
    }
}

fn parse_v1_message(commit_body: &[u8]) -> Option<&str> {
    let sep = commit_body.windows(2).position(|p| p == b"\n\n")?;
    std::str::from_utf8(&commit_body[sep + 2..]).ok()
}

fn parse_v1_committer_ms(commit_body: &[u8]) -> Option<i64> {
    let end = commit_body
        .windows(2)
        .position(|p| p == b"\n\n")
        .unwrap_or(commit_body.len());
    std::str::from_utf8(&commit_body[..end])
        .ok()?
        .lines()
        .find_map(|line| {
            let rest = line.strip_prefix("committer ")?;
            parse_strict_i64(rest.rsplit(' ').nth(1)?.as_bytes())?.checked_mul(1_000)
        })
}

macro_rules! impl_wire_enum {
    ($ty:ty, $err:literal, $($variant:ident => $tok:literal),+ $(,)?) => {
        impl $ty {
            /// Canonical lowercase wire token.
            pub const fn as_str(self) -> &'static str {
                match self { $(Self::$variant => $tok,)+ }
            }
            /// Parse strictly from the canonical lowercase wire representation.
            pub fn parse(text: &str) -> Result<Self, CasError> {
                match text { $($tok => Ok(Self::$variant),)+ _ => Err(CasError::BadFormat($err)) }
            }
        }
        impl fmt::Display for $ty {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { f.write_str(self.as_str()) }
        }
        impl FromStr for $ty {
            type Err = CasError;
            fn from_str(text: &str) -> Result<Self, Self::Err> { Self::parse(text) }
        }
    };
}

/// Specific tree change operation for [`CommitOrigin::Work`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkChange {
    /// Direct workspace edit or tool mutation commit.
    Edit,
    /// Derived tree transformation (merge resolution, rebase, patch apply).
    Derive,
    /// Compensating revert commit restoring an earlier code state.
    Revert,
}
impl_wire_enum!(WorkChange, "unknown work change", Edit => "edit", Derive => "derive", Revert => "revert");

/// Lifecycle boundary at which a [`CommitOrigin::Work`] commit was cut.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkBoundary {
    /// Periodic or pre-handoff workspace checkpoint.
    Checkpoint,
    /// Worker completion / submission snapshot handed back to the control plane.
    Submit,
    /// Automated background or scheduled job boundary.
    Job,
}
impl_wire_enum!(WorkBoundary, "unknown work boundary", Checkpoint => "checkpoint", Submit => "submit", Job => "job");

/// Closed 11-state origin classifying how a `CommitV2` was produced.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum CommitOrigin {
    /// Active workspace commit cut during agent/human execution.
    Work {
        /// Specific change operation.
        change: WorkChange,
        /// Lifecycle boundary.
        boundary: WorkBoundary,
    },
    /// Control-plane integration landing advancing a canonical target branch/ref.
    Land {},
    /// Initial or external history import / backfill into CAS.
    Import {},
}

macro_rules! define_commit_origins {
    ($([$($arm:tt)+] => $token:literal),+ $(,)?) => {
        impl CommitOrigin {
            /// Exhaustive list of all 11 valid `CommitOrigin` states.
            pub const ALL: [Self; 11] = [$($($arm)+),+];
            /// Canonical lowercase wire token for this origin.
            pub const fn as_str(self) -> &'static str {
                match self { $($($arm)+ => $token,)+ }
            }
            /// Parse strictly from one of the 11 canonical lowercase wire tokens.
            pub fn parse(text: &str) -> Result<Self, CasError> {
                match text { $($token => Ok($($arm)+),)+ _ => Err(CasError::BadFormat("unknown commit origin")) }
            }
        }
    };
}

define_commit_origins! {
    [Self::Work { change: WorkChange::Edit, boundary: WorkBoundary::Checkpoint }] => "work/edit/checkpoint",
    [Self::Work { change: WorkChange::Edit, boundary: WorkBoundary::Submit }] => "work/edit/submit",
    [Self::Work { change: WorkChange::Edit, boundary: WorkBoundary::Job }] => "work/edit/job",
    [Self::Work { change: WorkChange::Derive, boundary: WorkBoundary::Checkpoint }] => "work/derive/checkpoint",
    [Self::Work { change: WorkChange::Derive, boundary: WorkBoundary::Submit }] => "work/derive/submit",
    [Self::Work { change: WorkChange::Derive, boundary: WorkBoundary::Job }] => "work/derive/job",
    [Self::Work { change: WorkChange::Revert, boundary: WorkBoundary::Checkpoint }] => "work/revert/checkpoint",
    [Self::Work { change: WorkChange::Revert, boundary: WorkBoundary::Submit }] => "work/revert/submit",
    [Self::Work { change: WorkChange::Revert, boundary: WorkBoundary::Job }] => "work/revert/job",
    [Self::Land {}] => "land",
    [Self::Import {}] => "import",
}

impl fmt::Display for CommitOrigin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for CommitOrigin {
    type Err = CasError;
    fn from_str(text: &str) -> Result<Self, Self::Err> {
        Self::parse(text)
    }
}

/// Closed actor provenance classifying who/what produced a `CommitV2`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum CommitActor {
    /// Managed AI agent run with optional execution, model, and preset lineage.
    Agent {
        /// Stable identifier of the agent.
        id: String,
        /// Optional execution attempt identifier.
        execution_id: Option<String>,
        /// Optional canonical model label.
        model_label: Option<String>,
        /// Optional preset/profile identifier.
        preset_id: Option<String>,
    },
    /// Interactive human operator.
    Human {
        /// Stable identifier of the human operator.
        id: String,
    },
    /// Unattended control-plane or integrator component.
    System {
        /// Stable identifier of the system actor.
        id: String,
    },
}

impl CommitActor {
    /// Stable actor identifier regardless of variant.
    pub fn id(&self) -> &str {
        match self {
            Self::Agent { id, .. } | Self::Human { id } | Self::System { id } => id,
        }
    }

    /// Canonical wire class token (`agent`, `human`, or `system`).
    pub const fn kind_str(&self) -> &'static str {
        match self {
            Self::Agent { .. } => "agent",
            Self::Human { .. } => "human",
            Self::System { .. } => "system",
        }
    }

    /// Optional execution attempt identifier (`Some` only for [`Self::Agent`]).
    pub fn execution_id(&self) -> Option<&str> {
        match self {
            Self::Agent { execution_id, .. } => execution_id.as_deref(),
            _ => None,
        }
    }

    /// Optional active model label (`Some` only for [`Self::Agent`]).
    pub fn model_label(&self) -> Option<&str> {
        match self {
            Self::Agent { model_label, .. } => model_label.as_deref(),
            _ => None,
        }
    }

    /// Optional active preset identifier (`Some` only for [`Self::Agent`]).
    pub fn preset_id(&self) -> Option<&str> {
        match self {
            Self::Agent { preset_id, .. } => preset_id.as_deref(),
            _ => None,
        }
    }
}

/// Intent and ledger linkage recorded inside a canonical `spawn-commit-v2` object.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitIntent {
    /// Closed 11-state origin classification.
    pub origin: CommitOrigin,
    /// Optional mission/task ID.
    pub task_id: Option<i64>,
    /// Optional transcript digest/URI reference.
    pub transcript_ref: Option<String>,
    /// Required non-empty commit message (UTF-8, `\n` and `\t` allowed).
    pub message: String,
}

/// Unified content-addressed commit object carrying tree state and AI lineage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitV2 {
    /// Root `spawn-tree-v1` SHA-256 digest.
    pub tree: Digest,
    /// Parent commit digests in first-parent order (unique, max 1,024).
    pub parents: Vec<Digest>,
    /// Commit timestamp in Unix epoch milliseconds.
    pub at_ms: i64,
    /// Closed producing actor and agent execution provenance.
    pub actor: CommitActor,
    /// Closed origin, optional task/transcript linkage, and message.
    pub intent: CommitIntent,
    /// Optional raw Git compatibility commit body.
    pub git_compat_body: Option<Vec<u8>>,
}

fn validate_header_value(value: &str, empty_or_ws: &'static str) -> Result<(), CasError> {
    if value.is_empty() || value.trim() != value {
        return Err(CasError::BadFormat(empty_or_ws));
    }
    if value.len() > MAX_HEADER_VALUE_LEN {
        return Err(CasError::BadFormat("commit-v2 header value too long"));
    }
    if value.chars().any(char::is_control) {
        return Err(CasError::BadFormat(
            "commit-v2 header value contains control characters",
        ));
    }
    Ok(())
}

fn validate_message(message: &str) -> Result<(), CasError> {
    if message.trim().is_empty() {
        return Err(CasError::BadFormat("commit message must not be empty"));
    }
    if message
        .chars()
        .any(|c| c.is_control() && c != '\n' && c != '\t')
    {
        return Err(CasError::BadFormat(
            "commit message contains disallowed control characters",
        ));
    }
    Ok(())
}

fn validate_git_compat_body(body: &[u8]) -> Result<(), CasError> {
    if body.is_empty() {
        return Err(CasError::BadFormat(
            "git_compat_body must not be empty when present",
        ));
    }
    if body.contains(&0) {
        return Err(CasError::BadFormat(
            "git_compat_body must not contain NUL bytes",
        ));
    }
    Ok(())
}

fn parse_strict_i64(bytes: &[u8]) -> Option<i64> {
    if bytes == b"0" {
        return Some(0);
    }
    let digits = bytes.strip_prefix(b"-").unwrap_or(bytes);
    if !digits.first().is_some_and(|b| matches!(b, b'1'..=b'9'))
        || !digits.iter().all(u8::is_ascii_digit)
    {
        return None;
    }
    std::str::from_utf8(bytes).ok()?.parse::<i64>().ok()
}

struct HeaderCursor<'a> {
    bytes: &'a [u8],
    pos: usize,
    peeked: Option<&'a [u8]>,
}

impl<'a> HeaderCursor<'a> {
    fn new(bytes: &'a [u8], pos: usize) -> Self {
        Self {
            bytes,
            pos,
            peeked: None,
        }
    }

    fn take_optional(&mut self, prefix: &[u8]) -> Result<Option<&'a str>, CasError> {
        if self.peeked.is_none() {
            self.peeked = Some(read_line(
                self.bytes,
                &mut self.pos,
                "unterminated commit-v2 header line",
            )?);
        }
        let Some(raw) = self.peeked.expect("populated").strip_prefix(prefix) else {
            return Ok(None);
        };
        let text = std::str::from_utf8(raw)
            .map_err(|_| CasError::BadFormat("non-utf8 commit-v2 header value"))?;
        self.peeked = None;
        Ok(Some(text))
    }

    fn take_required(&mut self, prefix: &[u8], err: &'static str) -> Result<&'a str, CasError> {
        let line = match self.peeked.take() {
            Some(l) => l,
            None => read_line(
                self.bytes,
                &mut self.pos,
                "unterminated commit-v2 header line",
            )?,
        };
        let raw = line.strip_prefix(prefix).ok_or(CasError::BadFormat(err))?;
        std::str::from_utf8(raw).map_err(|_| CasError::BadFormat("non-utf8 commit-v2 header value"))
    }

    fn take_opt_validated(
        &mut self,
        prefix: &[u8],
        err: &'static str,
    ) -> Result<Option<String>, CasError> {
        let Some(text) = self.take_optional(prefix)? else {
            return Ok(None);
        };
        validate_header_value(text, err)?;
        Ok(Some(text.to_string()))
    }
}

fn decode_actor_headers(cursor: &mut HeaderCursor<'_>) -> Result<CommitActor, CasError> {
    let line = cursor.take_required(b"actor ", "expected actor line in commit-v2")?;
    let (kind, id) = line
        .split_once(' ')
        .ok_or(CasError::BadFormat("malformed commit-v2 actor line"))?;
    validate_header_value(id, "invalid commit-v2 actor id")?;
    let id = id.to_string();
    match kind {
        "agent" => Ok(CommitActor::Agent {
            id,
            execution_id: cursor
                .take_opt_validated(b"execution_id ", "invalid commit-v2 execution_id")?,
            model_label: cursor
                .take_opt_validated(b"model_label ", "invalid commit-v2 model_label")?,
            preset_id: cursor.take_opt_validated(b"preset_id ", "invalid commit-v2 preset_id")?,
        }),
        "human" => Ok(CommitActor::Human { id }),
        "system" => Ok(CommitActor::System { id }),
        _ => Err(CasError::BadFormat("unknown commit-v2 actor class")),
    }
}

fn decode_git_compat_trailer(bytes: &[u8], pos: usize) -> Result<Option<Vec<u8>>, CasError> {
    if pos == bytes.len() {
        return Ok(None);
    }
    if bytes[pos] != b'\n' {
        return Err(CasError::BadFormat(
            "trailing bytes after commit-v2 message",
        ));
    }
    let mut cursor = HeaderCursor::new(bytes, pos + 1);
    let len_str =
        cursor.take_required(b"git_compat ", "unexpected trailer after commit-v2 message")?;
    let compat_len = parse_strict_usize(len_str.as_bytes())
        .ok_or(CasError::BadFormat("invalid git_compat byte length"))?;
    if compat_len == 0 {
        return Err(CasError::BadFormat(
            "git_compat_body must not be empty when present",
        ));
    }
    if bytes.len().saturating_sub(cursor.pos) != compat_len {
        return Err(CasError::BadFormat("git_compat byte length mismatch"));
    }
    let body = &bytes[cursor.pos..];
    validate_git_compat_body(body)?;
    Ok(Some(body.to_vec()))
}

impl CommitV2 {
    fn validate(&self) -> Result<(), CasError> {
        if self.parents.len() > MAX_PARENTS {
            return Err(CasError::BadFormat("too many commit parents"));
        }
        let mut seen = BTreeSet::new();
        if self.parents.iter().any(|p| !seen.insert(p)) {
            return Err(CasError::BadFormat("duplicate parent digest in commit-v2"));
        }
        validate_header_value(self.actor.id(), "invalid commit-v2 actor id")?;
        for (val, err) in [
            (self.actor.execution_id(), "invalid commit-v2 execution_id"),
            (self.actor.model_label(), "invalid commit-v2 model_label"),
            (self.actor.preset_id(), "invalid commit-v2 preset_id"),
            (
                self.intent.transcript_ref.as_deref(),
                "invalid commit-v2 transcript_ref",
            ),
        ] {
            if let Some(v) = val {
                validate_header_value(v, err)?;
            }
        }
        validate_message(&self.intent.message)?;
        if let Some(body) = self.git_compat_body.as_deref() {
            validate_git_compat_body(body)?;
        }
        Ok(())
    }

    /// Encode this commit into canonical `spawn-commit-v2` wire bytes.
    pub fn encode(&self) -> Result<Vec<u8>, CasError> {
        self.validate()?;
        let mut header = String::with_capacity(256 + self.parents.len() * 80);
        let _ = writeln!(header, "spawn-commit-v2\ntree {}", self.tree);
        for p in &self.parents {
            let _ = writeln!(header, "parent {p}");
        }
        let _ = writeln!(
            header,
            "at_ms {}\nactor {} {}",
            self.at_ms,
            self.actor.kind_str(),
            self.actor.id()
        );
        for (key, val) in [
            ("execution_id", self.actor.execution_id()),
            ("model_label", self.actor.model_label()),
            ("preset_id", self.actor.preset_id()),
        ] {
            if let Some(v) = val {
                let _ = writeln!(header, "{key} {v}");
            }
        }
        let _ = writeln!(header, "origin {}", self.intent.origin);
        if let Some(task_id) = self.intent.task_id {
            let _ = writeln!(header, "task_id {task_id}");
        }
        if let Some(ref tr) = self.intent.transcript_ref {
            let _ = writeln!(header, "transcript_ref {tr}");
        }
        let _ = writeln!(header, "message {}", self.intent.message.len());

        let compat_prefix = self
            .git_compat_body
            .as_deref()
            .map(|b| format!("\ngit_compat {}\n", b.len()));
        let compat_len = compat_prefix
            .as_ref()
            .zip(self.git_compat_body.as_deref())
            .map_or(0, |(p, b)| p.len().saturating_add(b.len()));
        let total = header
            .len()
            .saturating_add(self.intent.message.len())
            .saturating_add(compat_len);
        if total > CHUNK_MAX {
            return Err(CasError::TooLarge {
                kind: "commit",
                size: total,
                max: CHUNK_MAX,
            });
        }
        let mut out = Vec::with_capacity(total);
        out.extend_from_slice(header.as_bytes());
        out.extend_from_slice(self.intent.message.as_bytes());
        if let (Some(prefix), Some(body)) = (compat_prefix, self.git_compat_body.as_deref()) {
            out.extend_from_slice(prefix.as_bytes());
            out.extend_from_slice(body);
        }
        Ok(out)
    }

    /// Strictly decode canonical `spawn-commit-v2` bytes.
    pub fn decode(bytes: &[u8]) -> Result<Self, CasError> {
        if !bytes.starts_with(COMMIT_V2_MAGIC) {
            return Err(CasError::BadFormat("missing spawn-commit-v2 header"));
        }
        if bytes.len() > CHUNK_MAX {
            return Err(CasError::TooLarge {
                kind: "commit",
                size: bytes.len(),
                max: CHUNK_MAX,
            });
        }
        let mut cursor = HeaderCursor::new(bytes, COMMIT_V2_MAGIC.len());
        let tree =
            Digest::parse(cursor.take_required(b"tree ", "expected tree line in commit-v2")?)?;
        let (mut parents, mut seen) = (Vec::new(), BTreeSet::new());
        while let Some(p_str) = cursor.take_optional(b"parent ")? {
            if parents.len() >= MAX_PARENTS {
                return Err(CasError::BadFormat("too many commit parents"));
            }
            let parent = Digest::parse(p_str)?;
            if !seen.insert(parent.clone()) {
                return Err(CasError::BadFormat("duplicate parent digest in commit-v2"));
            }
            parents.push(parent);
        }
        let at_ms = parse_strict_i64(
            cursor
                .take_required(b"at_ms ", "expected at_ms line in commit-v2")?
                .as_bytes(),
        )
        .ok_or(CasError::BadFormat("invalid commit-v2 at_ms"))?;
        let actor = decode_actor_headers(&mut cursor)?;
        let origin = CommitOrigin::parse(
            cursor.take_required(b"origin ", "expected origin line in commit-v2")?,
        )?;
        let task_id = cursor
            .take_optional(b"task_id ")?
            .map(|raw| {
                parse_strict_i64(raw.as_bytes())
                    .ok_or(CasError::BadFormat("invalid commit-v2 task_id"))
            })
            .transpose()?;
        let transcript_ref =
            cursor.take_opt_validated(b"transcript_ref ", "invalid commit-v2 transcript_ref")?;
        let msg_len = parse_strict_usize(
            cursor
                .take_required(b"message ", "expected message line in commit-v2")?
                .as_bytes(),
        )
        .ok_or(CasError::BadFormat("invalid commit-v2 message byte length"))?;
        if msg_len == 0 {
            return Err(CasError::BadFormat("commit message must not be empty"));
        }
        let msg_end = cursor
            .pos
            .checked_add(msg_len)
            .ok_or(CasError::BadFormat("commit message length overflow"))?;
        let message = std::str::from_utf8(
            bytes
                .get(cursor.pos..msg_end)
                .ok_or(CasError::BadFormat("truncated commit-v2 message payload"))?,
        )
        .map_err(|_| CasError::BadFormat("non-utf8 commit-v2 message"))?;
        validate_message(message)?;
        let git_compat_body = decode_git_compat_trailer(bytes, msg_end)?;
        Ok(Self {
            tree,
            parents,
            at_ms,
            actor,
            intent: CommitIntent {
                origin,
                task_id,
                transcript_ref,
                message: message.to_string(),
            },
            git_compat_body,
        })
    }

    /// Canonical SHA-256 content address of this encoded commit object.
    pub fn digest(&self) -> Result<Digest, CasError> {
        Ok(sha256_of(&self.encode()?))
    }

    /// First line of `intent.message`.
    pub fn message_subject(&self) -> &str {
        self.intent.message.split('\n').next().unwrap_or("")
    }
}

impl Store {
    /// Store a canonical `spawn-commit-v2` commit object in [`NS_TREE`].
    pub fn put_commit_v2(&self, commit: &CommitV2) -> Result<Digest, CasError> {
        self.put_commit_v2_with_barrier(commit, WriteBarrier::Immediate)
    }

    /// [`Self::put_commit_v2`] with caller-selected durability barrier.
    pub fn put_commit_v2_with_barrier(
        &self,
        commit: &CommitV2,
        barrier: WriteBarrier,
    ) -> Result<Digest, CasError> {
        self.put_encoded_tree_obj(&commit.encode()?, barrier)
    }

    /// Read, verify, and decode either a `spawn-snapshot-v1` or `spawn-commit-v2` object.
    pub fn get_commit_object(&self, digest: &Digest) -> Result<CommitObject, CasError> {
        CommitObject::decode(&self.read_with_bounded(digest, OnDamage::Remove, CHUNK_MAX as u64)?)
    }
}

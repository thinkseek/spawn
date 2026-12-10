//! Sealing a worker's handoff: the [`HandoffDraft`] it wrote
//! (`.spawn/handoff.json`) becomes the [`HandoffPacket`] that is recorded,
//! with nothing on record resting on the worker's word.
//!
//! - The draft must name the contract the task holds now: a draft written
//!   under an older revision is stale and refused.
//! - The packet's commit is the checkpoint read with the turn's end (the
//!   rule every report follows, [`super::reports`]), and every artifact and
//!   every cited file is read from that commit's tree ([`CommitView`]): a
//!   path the tree does not hold, an entry that is not a file (a directory,
//!   a symlink, a gitlink, or anything reached through a symlink) and a
//!   blob the store does not hold under the digest the tree names (forged,
//!   or damaged) are refused. A path that climbs out of the tree (`..`) or
//!   a field a draft does not have (a digest the worker made up) never
//!   parses.
//! - `touched` is the Merkle diff the caller computed between the task's
//!   effective base and the commit, never a list the worker gave.
//! - The packet must have canonical bytes within [`RECORD_CAP`].
//!
//! A worker checks its draft before committing it (`spawn handoff check`,
//! [`preflight`]): the very parse a seal makes, each field it refuses named,
//! and the contract the draft names.

use std::collections::BTreeSet;
use std::io::Read as _;

use serde::Serialize;
use serde_json::{Map, Value};
use spawn_core::coord::{
    Artifact, Canonical, DraftFact, Evidence, EvidenceRef, Fact, HandoffDraft, HandoffPacket,
    MAGIC, Outcome, RECORD_CAP, RepoPath, Sha256, Text,
};
use spawn_core::id::CommitId;

/// The most bytes a blob a handoff cites may hold, read and hashed: the
/// most one object of the store holds (`spawn-cas`'s cap). A larger file
/// is refused as cited ([`SealRefusal::TooLarge`]), never read whole.
pub(crate) const MAX_SEAL_BLOB_BYTES: usize = 4 * 1024 * 1024;

/// Whether `size` bytes are within `cap`: the one test of a cap both
/// sides of sealing apply ([`super::seal_git`] from a git listing,
/// [`super::seal_d6`] from a tree entry).
pub(crate) fn fits(size: u64, cap: usize) -> bool {
    usize::try_from(size).is_ok_and(|size| size <= cap)
}

/// The entry a commit's tree holds at a path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Entry {
    /// A regular file (executable or not), by its blob digest.
    Blob(Sha256),
    /// A regular file over [`MAX_SEAL_BLOB_BYTES`], by its size: never
    /// read, so it has no digest here.
    Oversized(u64),
    /// A symlink, exactly at the path.
    Symlink,
    /// A gitlink (a submodule's commit), exactly at the path.
    Gitlink,
    /// A directory.
    Directory,
    /// Nothing the tree holds at the path itself: a directory on the way
    /// is a symlink.
    ThroughSymlink,
}

impl Entry {
    /// What a refusal calls it.
    pub(crate) const fn kind(self) -> &'static str {
        match self {
            Self::Blob(_) => "a regular file",
            Self::Oversized(_) => "a regular file too large to cite",
            Self::Symlink => "a symlink",
            Self::Gitlink => "a gitlink",
            Self::Directory => "a directory",
            Self::ThroughSymlink => "reached through a symlink",
        }
    }

    /// Whether the tree holds a leaf exactly at the path (a file, a
    /// symlink, a gitlink): a directory, or a path below a symlink, is no
    /// leaf there.
    pub(crate) const fn is_leaf(self) -> bool {
        matches!(
            self,
            Self::Blob(_) | Self::Oversized(_) | Self::Symlink | Self::Gitlink
        )
    }
}

/// The tree of the commit a handoff is sealed against.
pub(crate) trait CommitView {
    /// The entry at `path`; none when the tree has none there.
    fn entry(&self, path: &RepoPath) -> Result<Option<Entry>, String>;

    /// Whether the tree holds a leaf exactly at `path` ([`Entry::is_leaf`]).
    /// A view that can tell without reading a file's bytes says so here.
    fn is_leaf(&self, path: &RepoPath) -> Result<bool, String> {
        Ok(self.entry(path)?.is_some_and(Entry::is_leaf))
    }

    /// Whether the store holds the blob `digest` whole and it hashes to
    /// that address.
    fn blob_verifies(&self, digest: &Sha256) -> Result<bool, String>;
}

/// What the dispatcher seals a draft with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Sealing {
    /// The task reported on.
    pub(crate) task: i64,
    /// The digest of the contract the task holds.
    pub(crate) contract: Sha256,
    /// The checkpoint read with the turn's end.
    pub(crate) commit: CommitId,
    /// Every path changed from the effective base to `commit`.
    pub(crate) touched: BTreeSet<RepoPath>,
}

/// Why a draft was not sealed. Each but [`SealRefusal::Store`] is said to
/// the worker, who rewrites its draft; a store that fails is the host's
/// fault, logged and tried again on the next pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SealRefusal {
    /// The commit's tree or a blob could not be read.
    Store(String),
    /// The draft does not parse as one.
    Draft(String),
    /// It names a contract the task no longer holds.
    StaleContract { draft: Sha256, held: Sha256 },
    /// A path it names is not in the commit's tree.
    Missing(RepoPath),
    /// A path it names is not a file there.
    NotBlob { path: RepoPath, kind: &'static str },
    /// The store does not hold the blob the tree names, whole and intact.
    Forged { path: RepoPath, blob: Sha256 },
    /// A path it cites is a file over [`MAX_SEAL_BLOB_BYTES`].
    TooLarge { path: RepoPath, size: u64 },
    /// The packet has no canonical bytes (over its cap).
    Packet(String),
}

impl SealRefusal {
    /// What the worker is told.
    pub(crate) fn describe(&self) -> String {
        match self {
            Self::Store(error) => format!("the store could not be read ({error})"),
            Self::Draft(error) => format!("it is not a handoff draft ({error})"),
            Self::StaleContract { draft, held } => format!(
                "it names contract {draft}, but the task's contract is now {held}: reread \
                 `.spawn/context/contract.json`"
            ),
            Self::Missing(path) => format!("`{path}` is not in your turn's commit"),
            Self::NotBlob { path, kind } => {
                format!("`{path}` is {kind} in your turn's commit, not a file")
            }
            Self::Forged { path, blob } => {
                format!("`{path}` names blob {blob}, which the store does not hold intact")
            }
            Self::TooLarge { path, size } => format!(
                "`{path}` is {size} bytes, over the {MAX_SEAL_BLOB_BYTES} a handoff may cite"
            ),
            Self::Packet(error) => format!("the sealed handoff is refused ({error})"),
        }
    }
}

/// A draft's bytes: canonical `spawn-context-v1` bytes, or plain JSON of
/// the same type (a worker need not write canonical bytes). Strict either
/// way: unknown fields, `null`, bounds and paths are refused, and so is
/// anything over [`RECORD_CAP`].
pub(crate) fn parse_draft(bytes: &[u8]) -> Result<HandoffDraft, SealRefusal> {
    if bytes.len() > RECORD_CAP {
        return Err(SealRefusal::Draft(format!(
            "{} bytes, over {RECORD_CAP}",
            bytes.len()
        )));
    }
    if bytes.starts_with(MAGIC) {
        HandoffDraft::decode(bytes).map_err(|error| SealRefusal::Draft(error.to_string()))
    } else {
        serde_json::from_slice(bytes).map_err(|error| SealRefusal::Draft(error.to_string()))
    }
}

/// `spawn handoff check`'s usage.
pub(crate) const HANDOFF_USAGE: &str =
    "usage: spawn handoff check <path> [--contract <sha256>] [--json]
      (checks a handoff draft, `.spawn/handoff.json`, before it is committed, as a seal parses
       it: a regular file of at most 65536 bytes, every field within its type's bounds (each
       named), no unknown field, and, given --contract (`sha256:<64 hex>` or the bare hex), the
       contract it names. Reads no database. Exits 0 when valid, 1 with each violation)";

/// What `spawn handoff check` finds of a draft: one a seal parses, under
/// the contract it was given, or every way it is not.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum HandoffPreflight {
    Valid {},
    Invalid { violations: Vec<String> },
}

/// The draft `bytes` checked as a seal parses it ([`parse_draft`]) and, when
/// `held` is given, against that contract. Refused, each field the parse
/// refuses is named ([`field_violations`]), else the parse's own refusal.
pub(crate) fn preflight(bytes: &[u8], held: Option<Sha256>) -> HandoffPreflight {
    let violations = match parse_draft(bytes) {
        Ok(draft) => held
            .filter(|held| *held != draft.contract)
            .map(|held| {
                SealRefusal::StaleContract {
                    draft: draft.contract,
                    held,
                }
                .describe()
            })
            .into_iter()
            .collect(),
        Err(refusal) => {
            let fields = if bytes.len() > RECORD_CAP {
                Vec::new()
            } else {
                field_violations(bytes)
            };
            if fields.is_empty() {
                vec![refusal.describe()]
            } else {
                fields
            }
        }
    };
    if violations.is_empty() {
        HandoffPreflight::Valid {}
    } else {
        HandoffPreflight::Invalid { violations }
    }
}

/// Each field of the draft JSON `bytes` that a seal refuses, named
/// (`facts[1]` for an item of a list): each judged alone by the very parse
/// a seal makes ([`HandoffDraft`]'s), in a draft otherwise valid. None when
/// they hold no JSON object; a field missing is the parse's to say.
fn field_violations(bytes: &[u8]) -> Vec<String> {
    let json = bytes.strip_prefix(MAGIC).unwrap_or(bytes);
    let (Ok(Value::Object(fields)), Some(valid)) = (serde_json::from_slice(json), valid_draft())
    else {
        return Vec::new();
    };
    let mut violations = Vec::new();
    for (name, value) in fields {
        let tried = match value {
            Value::Array(items) if valid.get(&name).is_some_and(Value::is_array) => items
                .into_iter()
                .enumerate()
                .map(|(at, item)| (format!("{name}[{at}]"), Value::Array(vec![item])))
                .collect(),
            value => vec![(name.clone(), value)],
        };
        for (at, value) in tried {
            let mut probe = valid.clone();
            probe.insert(name.clone(), value);
            if let Err(error) = serde_json::from_value::<HandoffDraft>(Value::Object(probe)) {
                violations.push(format!("`{at}`: {error}"));
            }
        }
    }
    violations
}

/// A valid draft's fields, each of which [`field_violations`] replaces in
/// turn.
fn valid_draft() -> Option<Map<String, Value>> {
    let draft = HandoffDraft {
        contract: Sha256::of(&[]),
        outcome: Outcome::Done {},
        summary: Text::new("-").ok()?,
        facts: Vec::new(),
        artifacts: Vec::new(),
        open: Vec::new(),
    };
    match serde_json::to_value(draft).ok()? {
        Value::Object(fields) => Some(fields),
        _ => None,
    }
}

/// The draft file at `path` checked ([`preflight`]): a regular file (never
/// a symlink, which a seal refuses too) of at most [`RECORD_CAP`] bytes,
/// read no further. Only a file that cannot be read is an error.
pub(crate) fn preflight_file(
    path: &std::path::Path,
    held: Option<Sha256>,
) -> Result<HandoffPreflight, String> {
    let shown = path.display();
    let invalid = |why: String| {
        Ok(HandoffPreflight::Invalid {
            violations: vec![why],
        })
    };
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return invalid(format!("there is no `{shown}`"));
        }
        Err(error) => return Err(format!("{shown}: {error}")),
    };
    if !meta.is_file() {
        return invalid(format!("`{shown}` is not a regular file"));
    }
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .and_then(|file| {
            file.take(u64::try_from(RECORD_CAP + 1).unwrap_or(u64::MAX))
                .read_to_end(&mut bytes)
        })
        .map_err(|error| format!("{shown}: {error}"))?;
    Ok(preflight(&bytes, held))
}

/// `spawn handoff check <path> [--contract <sha256>] [--json]`: 0 when the
/// draft is valid, 1 with each violation.
pub(crate) fn handoff_command(rest: &[String]) -> Result<i32, String> {
    let [verb, path, flags @ ..] = rest else {
        return Err(HANDOFF_USAGE.to_string());
    };
    if verb != "check" || path.starts_with("--") {
        return Err(HANDOFF_USAGE.to_string());
    }
    let flags = crate::Flags::parse_with_switches(flags, &["json"])?;
    if let Some(unknown) = flags
        .names()
        .find(|name| !matches!(*name, "contract" | "json"))
    {
        return Err(format!("unknown flag --{unknown}\n{HANDOFF_USAGE}"));
    }
    let held = flags
        .get("contract")
        .map(|text| {
            let text = if text.starts_with("sha256:") {
                text
            } else {
                format!("sha256:{text}")
            };
            text.parse::<Sha256>()
                .map_err(|error| format!("--contract: {error}"))
        })
        .transpose()?;
    let checked = preflight_file(std::path::Path::new(path), held)?;
    if flags.switch("json") {
        println!(
            "{}",
            serde_json::to_string(&checked).map_err(|error| error.to_string())?
        );
    } else {
        match &checked {
            HandoffPreflight::Valid {} => println!("{path}: valid"),
            HandoffPreflight::Invalid { violations } => {
                println!("{path}: invalid");
                for violation in violations {
                    println!("  - {violation}");
                }
            }
        }
    }
    Ok(i32::from(checked != HandoffPreflight::Valid {}))
}

/// The blob digest of the file `path` in `view`, verified.
fn blob(view: &impl CommitView, path: &RepoPath) -> Result<Sha256, SealRefusal> {
    match view.entry(path).map_err(SealRefusal::Store)? {
        None => Err(SealRefusal::Missing(path.clone())),
        Some(Entry::Blob(digest)) => {
            if view.blob_verifies(&digest).map_err(SealRefusal::Store)? {
                Ok(digest)
            } else {
                Err(SealRefusal::Forged {
                    path: path.clone(),
                    blob: digest,
                })
            }
        }
        Some(Entry::Oversized(size)) => Err(SealRefusal::TooLarge {
            path: path.clone(),
            size,
        }),
        Some(other) => Err(SealRefusal::NotBlob {
            path: path.clone(),
            kind: other.kind(),
        }),
    }
}

/// `draft` sealed as `sealing` says against `view`: the packet and its
/// digest.
pub(crate) fn seal(
    draft: HandoffDraft,
    sealing: Sealing,
    view: &impl CommitView,
) -> Result<(HandoffPacket, Sha256), SealRefusal> {
    if draft.contract != sealing.contract {
        return Err(SealRefusal::StaleContract {
            draft: draft.contract,
            held: sealing.contract,
        });
    }
    let artifacts = draft
        .artifacts
        .into_iter()
        .map(|path| blob(view, &path).map(|blob| Artifact { path, blob }))
        .collect::<Result<Vec<_>, _>>()?;
    let facts = draft
        .facts
        .into_iter()
        .map(|DraftFact { claim, evidence }| {
            let evidence = match evidence {
                EvidenceRef::Blob { path } => Evidence::Blob {
                    blob: blob(view, &path)?,
                    path,
                },
                EvidenceRef::Test { name, passed } => Evidence::Test {
                    name,
                    commit: sealing.commit.clone(),
                    passed,
                },
                EvidenceRef::Check { name, passed } => Evidence::Check {
                    name,
                    commit: sealing.commit.clone(),
                    passed,
                },
            };
            Ok(Fact { claim, evidence })
        })
        .collect::<Result<Vec<_>, SealRefusal>>()?;
    let packet = HandoffPacket {
        task: sealing.task,
        contract: sealing.contract,
        commit: sealing.commit,
        outcome: draft.outcome,
        summary: draft.summary,
        facts,
        artifacts,
        touched: sealing.touched,
        open: draft.open,
    };
    let digest = packet
        .digest()
        .map_err(|error| SealRefusal::Packet(error.to_string()))?;
    Ok((packet, digest))
}

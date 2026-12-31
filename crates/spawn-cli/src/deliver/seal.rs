//! Handoff sealing, preflight CLI (`spawn handoff check`), path invariants, and D6 tree view.

use std::collections::BTreeSet;

use serde::Serialize;
use serde_json::{Map, Value};
use spawn_cas::{Digest, OnDamage, TreeEntryKind};
use spawn_core::coord::{
    Artifact, Blocker, Canonical, DraftFact, Evidence, EvidenceRef, Fact, Failure, HandoffDraft,
    HandoffPacket, Invariant, MAGIC, NonEmpty, Outcome, RECORD_CAP, RepoPath, Sha256, TaskContract,
    Text, WitnessOracle,
};
use spawn_core::feature_coverage::{FeatureRegistry, InventoryEntry, scan_coverage};
use spawn_core::id::CommitId;
use spawn_host::CasMerkleStore;
use spawn_postgres::PostgresStore;

use crate::coord_store::cas::digest_of;
use crate::coord_store::protected::ProtectedList;

pub(crate) const MAX_SEAL_BLOB_BYTES: usize = 4 * 1024 * 1024;
pub(crate) const REGISTRY: &str = "docs/feature-map/registry.json";

pub(crate) const HANDOFF_USAGE: &str =
    "usage: spawn handoff check <path> [--contract <sha256>] [--json]
      (checks a handoff draft, `.spawn/handoff.json`, before it is committed, as a seal parses
       it: a regular file of at most 65536 bytes, every field within its type's bounds (each
       named), no unknown field, and, given --contract (`sha256:<64 hex>` or the bare hex), the
       contract it names. Reads no database. Exits 0 when valid, 1 with each violation)";

pub(crate) fn fits(size: u64, cap: usize) -> bool {
    usize::try_from(size).is_ok_and(|s| s <= cap)
}

// --- Commit View & Seal Types ---

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Entry {
    Blob(Sha256),
    Oversized(u64),
    Symlink,
    Gitlink,
    Directory,
    ThroughSymlink,
}

impl Entry {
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

    pub(crate) const fn is_leaf(self) -> bool {
        matches!(
            self,
            Self::Blob(_) | Self::Oversized(_) | Self::Symlink | Self::Gitlink
        )
    }
}

pub(crate) trait CommitView {
    fn entry(&self, path: &RepoPath) -> Result<Option<Entry>, String>;

    fn is_leaf(&self, path: &RepoPath) -> Result<bool, String> {
        Ok(self.entry(path)?.is_some_and(Entry::is_leaf))
    }

    fn blob_verifies(&self, digest: &Sha256) -> Result<bool, String>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Sealing {
    pub(crate) task: i64,
    pub(crate) contract: Sha256,
    pub(crate) commit: CommitId,
    pub(crate) touched: BTreeSet<RepoPath>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SealRefusal {
    Store(String),
    Draft(String),
    StaleContract { draft: Sha256, held: Sha256 },
    Missing(RepoPath),
    NotBlob { path: RepoPath, kind: &'static str },
    Forged { path: RepoPath, blob: Sha256 },
    TooLarge { path: RepoPath, size: u64 },
    Packet(String),
}

impl SealRefusal {
    pub(crate) fn describe(&self) -> String {
        match self {
            Self::Store(e) => format!("the store could not be read ({e})"),
            Self::Draft(e) => format!("it is not a handoff draft ({e})"),
            Self::StaleContract { draft, held } => format!(
                "it names contract {draft}, but the task's contract is now {held}: reread \
                 `.spawn/context/contract.json`"
            ),
            Self::Missing(p) => format!("`{p}` is not in your turn's commit"),
            Self::NotBlob { path, kind } => {
                format!("`{path}` is {kind} in your turn's commit, not a file")
            }
            Self::Forged { path, blob } => {
                format!("`{path}` names blob {blob}, which the store does not hold intact")
            }
            Self::TooLarge { path, size } => format!(
                "`{path}` is {size} bytes, over the {MAX_SEAL_BLOB_BYTES} a handoff may cite"
            ),
            Self::Packet(e) => format!("the sealed handoff is refused ({e})"),
        }
    }
}

pub(crate) fn parse_draft(bytes: &[u8]) -> Result<HandoffDraft, SealRefusal> {
    if bytes.len() > RECORD_CAP {
        return Err(SealRefusal::Draft(format!(
            "{} bytes, over {RECORD_CAP}",
            bytes.len()
        )));
    }
    if bytes.starts_with(MAGIC) {
        HandoffDraft::decode(bytes).map_err(|e| SealRefusal::Draft(e.to_string()))
    } else {
        serde_json::from_slice(bytes).map_err(|e| SealRefusal::Draft(e.to_string()))
    }
}

const MAX_SEAL_SUMMARY_BYTES: usize = 2048;
const MAX_SEAL_BLOCKER_BYTES: usize = 512;
const MAX_SEAL_FAILURE_WHY_BYTES: usize = 1024;
const MAX_SEAL_FAILURE_ERROR_BYTES: usize = 512;
const MAX_SEAL_FACT_CLAIM_BYTES: usize = 300;
const MAX_AUTO_TRUNCATE_PROSE_BYTES: usize = 16 * 1024;
const PROSE_ELLIPSIS: &str = "...";

pub(crate) fn truncate_prose(text: &str, max_bytes: usize) -> Option<String> {
    let budget = max_bytes.checked_sub(PROSE_ELLIPSIS.len())?;
    if budget == 0 || text.len() <= max_bytes || text.len() > MAX_AUTO_TRUNCATE_PROSE_BYTES {
        return None;
    }
    if text
        .chars()
        .any(|c| c.is_control() && c != '\n' && c != '\t')
    {
        return None;
    }
    let keep = text.floor_char_boundary(budget);
    let prefix = text[..keep].trim_end();
    if prefix.is_empty() {
        return None;
    }
    Some(format!("{prefix}{PROSE_ELLIPSIS}"))
}

fn truncate_object_field(obj: &mut Map<String, Value>, key: &str, max_bytes: usize) -> bool {
    let Some(fitted) = obj
        .get(key)
        .and_then(Value::as_str)
        .and_then(|text| truncate_prose(text, max_bytes))
    else {
        return false;
    };
    obj.insert(key.to_string(), Value::String(fitted));
    true
}

fn truncate_blocker_value(value: &mut Value) -> bool {
    let Some(obj) = value.as_object_mut() else {
        return false;
    };
    let key = match obj.get("type").and_then(Value::as_str) {
        Some("decision") => "question",
        Some("environment") => "what",
        _ => return false,
    };
    truncate_object_field(obj, key, MAX_SEAL_BLOCKER_BYTES)
}

fn truncate_failure_value(obj: &mut Map<String, Value>) -> bool {
    let (key, max_bytes) = match obj.get("type").and_then(Value::as_str) {
        Some("infeasible") => ("why", MAX_SEAL_FAILURE_WHY_BYTES),
        Some("engine") => ("error", MAX_SEAL_FAILURE_ERROR_BYTES),
        _ => return false,
    };
    truncate_object_field(obj, key, max_bytes)
}

fn truncate_draft_prose(obj: &mut Map<String, Value>) -> bool {
    let mut changed = truncate_object_field(obj, "summary", MAX_SEAL_SUMMARY_BYTES);
    if let Some(Value::Array(open)) = obj.get_mut("open") {
        for blocker in open {
            changed |= truncate_blocker_value(blocker);
        }
    }
    if let Some(Value::Object(outcome)) = obj.get_mut("outcome") {
        match outcome.get("type").and_then(Value::as_str) {
            Some("blocked") => {
                if let Some(Value::Array(on)) = outcome.get_mut("on") {
                    for blocker in on {
                        changed |= truncate_blocker_value(blocker);
                    }
                }
            }
            Some("failed") => {
                if let Some(Value::Object(failure)) = outcome.get_mut("failure") {
                    changed |= truncate_failure_value(failure);
                }
            }
            _ => {}
        }
    }
    if let Some(Value::Array(facts)) = obj.get_mut("facts") {
        for fact in facts {
            if let Some(fact_obj) = fact.as_object_mut() {
                changed |= truncate_object_field(fact_obj, "claim", MAX_SEAL_FACT_CLAIM_BYTES);
            }
        }
    }
    changed
}

/// Parse a handoff draft for sealing: accepts valid drafts directly, safely
/// fits moderately oversized prose fields (`max_bytes < len <= 16 KiB`) to
/// their wire caps (`summary`: 2048B, `open[*].{question,what}` and
/// `outcome.on[*].{question,what}`: 512B, `outcome.failure.why`: 1024B,
/// `outcome.failure.error`: 512B, `facts[*].claim`: 300B) when every other
/// field is valid, and surfaces per-field diagnostics when a draft is still
/// refused.
pub(crate) fn parse_draft_for_seal(bytes: &[u8]) -> Result<HandoffDraft, SealRefusal> {
    let refusal = match parse_draft(bytes) {
        Ok(draft) => return Ok(draft),
        Err(refusal) => refusal,
    };
    if bytes.len() <= RECORD_CAP {
        let json = bytes.strip_prefix(MAGIC).unwrap_or(bytes);
        if let Ok(Value::Object(mut obj)) = serde_json::from_slice::<Value>(json)
            && truncate_draft_prose(&mut obj)
            && let Ok(draft) = serde_json::from_value::<HandoffDraft>(Value::Object(obj))
        {
            return Ok(draft);
        }
        let fields = field_violations(bytes);
        if !fields.is_empty() {
            return Err(SealRefusal::Draft(fields.join("; ")));
        }
    }
    Err(refusal)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum HandoffPreflight {
    Valid {},
    Invalid { violations: Vec<String> },
}

pub(crate) fn preflight(bytes: &[u8], held: Option<Sha256>) -> HandoffPreflight {
    let violations = match parse_draft(bytes) {
        Ok(draft) => held
            .filter(|h| *h != draft.contract)
            .map(|h| {
                SealRefusal::StaleContract {
                    draft: draft.contract,
                    held: h,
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

fn field_violations(bytes: &[u8]) -> Vec<String> {
    let json = bytes.strip_prefix(MAGIC).unwrap_or(bytes);
    let valid: Option<Map<String, Value>> = Text::new("-").ok().and_then(|summary| {
        let draft = HandoffDraft {
            contract: Sha256::of(&[]),
            outcome: Outcome::Done {},
            summary,
            facts: Vec::new(),
            artifacts: Vec::new(),
            open: Vec::new(),
        };
        match serde_json::to_value(draft).ok()? {
            Value::Object(m) => Some(m),
            _ => None,
        }
    });
    let (Ok(Value::Object(fields)), Some(valid)) = (serde_json::from_slice(json), valid) else {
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

#[rustfmt::skip]
fn read_regular_file_capped(path: &std::path::Path, cap: usize, what: &str) -> std::io::Result<Vec<u8>> {
    let flags = rustix::fs::OFlags::RDONLY | rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK | rustix::fs::OFlags::CLOEXEC;
    let bad = || std::io::Error::new(std::io::ErrorKind::InvalidInput, "not a regular file"); let file = match rustix::fs::open(path, flags, rustix::fs::Mode::empty()) {
        Ok(fd) => std::fs::File::from(fd), Err(rustix::io::Errno::LOOP | rustix::io::Errno::NOTDIR) => return Err(bad()), Err(e) => return Err(e.into()),
    };
    if !file.metadata()?.file_type().is_file() { return Err(bad()); }
    let (mut bytes, limit) = (Vec::new(), u64::try_from(cap).unwrap_or(u64::MAX).saturating_add(1));
    std::io::Read::read_to_end(&mut std::io::Read::take(file, limit), &mut bytes).map_err(|e| std::io::Error::new(e.kind(), format!("read {what}: {e}")))?;
    if bytes.len() > cap { return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, format!("{what} is at most {cap} bytes"))); }
    Ok(bytes)
}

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
    let bytes = match read_regular_file_capped(path, RECORD_CAP, "a handoff") {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return invalid(format!("there is no `{shown}`"));
        }
        Err(error) if error.kind() == std::io::ErrorKind::InvalidInput => {
            return invalid(format!("`{shown}` is not a regular file"));
        }
        Err(error) if error.kind() == std::io::ErrorKind::InvalidData => {
            return invalid(format!("{} bytes, over {RECORD_CAP}", RECORD_CAP + 1));
        }
        Err(error) => return Err(format!("{shown}: {error}")),
    };
    Ok(preflight(&bytes, held))
}

pub(crate) fn handoff_command(rest: &[String]) -> Result<i32, String> {
    let [verb, path, flags @ ..] = rest else {
        return Err(HANDOFF_USAGE.to_string());
    };
    if verb != "check" || path.starts_with("--") {
        return Err(HANDOFF_USAGE.to_string());
    }
    let flags = crate::Flags::parse_with_switches(flags, &["json"])?;
    if let Some(unknown) = flags.names().find(|n| !matches!(*n, "contract" | "json")) {
        return Err(format!("unknown flag --{unknown}\n{HANDOFF_USAGE}"));
    }
    let held = flags
        .get("contract")
        .map(|text| {
            let full = if text.starts_with("sha256:") {
                text
            } else {
                format!("sha256:{text}")
            };
            full.parse::<Sha256>()
                .map_err(|e| format!("--contract: {e}"))
        })
        .transpose()?;
    let checked = preflight_file(std::path::Path::new(path), held)?;
    if flags.switch("json") {
        println!(
            "{}",
            serde_json::to_string(&checked).map_err(|e| e.to_string())?
        );
    } else {
        match &checked {
            HandoffPreflight::Valid {} => println!("{path}: valid"),
            HandoffPreflight::Invalid { violations } => {
                println!("{path}: invalid");
                for v in violations {
                    println!("  - {v}");
                }
            }
        }
    }
    Ok(i32::from(checked != HandoffPreflight::Valid {}))
}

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

const MAX_REDACT_PASSES: usize = 4;
const MAX_LOGGED_MASKED_FIELDS: usize = 8;

/// One draft string field changed by structured credential redaction before sealing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MaskedField {
    pub(crate) path: String,
    pub(crate) rules: Vec<&'static str>,
}

/// Format masked field paths and rule slugs without excerpts or secret values.
pub(crate) fn format_masked_fields(masked: &[MaskedField]) -> String {
    let shown = masked
        .iter()
        .take(MAX_LOGGED_MASKED_FIELDS)
        .map(|f| format!("{} [{}]", f.path, f.rules.join(",")))
        .collect::<Vec<_>>()
        .join("; ");
    let more = masked.len().saturating_sub(MAX_LOGGED_MASKED_FIELDS);
    if more > 0 {
        format!(
            "{} field(s): {shown}; and {more} more field(s)",
            masked.len()
        )
    } else {
        format!("{} field(s): {shown}", masked.len())
    }
}

/// Redact credential-shaped text in `draft`'s string fields in place using the
/// same structured `Record` policy that `spawn_postgres::credential_free` enforces.
/// Benign text is left untouched. `RepoPath` fields are never mutated so commit
/// path checks remain intact; the caller still enforces `credential_free` after sealing.
pub(crate) fn redact_draft_credentials(draft: &mut HandoffDraft) -> Vec<MaskedField> {
    let mut masked = Vec::new();
    redact_text_field(&mut draft.summary, "$.summary", true, &mut masked);
    redact_outcome(&mut draft.outcome, &mut masked);
    for (idx, fact) in draft.facts.iter_mut().enumerate() {
        redact_text_field(
            &mut fact.claim,
            &format!("$.facts[{idx}].claim"),
            true,
            &mut masked,
        );
        match &mut fact.evidence {
            EvidenceRef::Test { name, .. } | EvidenceRef::Check { name, .. } => {
                redact_text_field(
                    name,
                    &format!("$.facts[{idx}].evidence.name"),
                    false,
                    &mut masked,
                );
            }
            EvidenceRef::Blob { .. } => {}
        }
    }
    for (idx, blocker) in draft.open.iter_mut().enumerate() {
        redact_blocker(blocker, &format!("$.open[{idx}]"), &mut masked);
    }
    masked
}

fn redact_outcome(outcome: &mut Outcome, masked: &mut Vec<MaskedField>) {
    match std::mem::replace(outcome, Outcome::Done {}) {
        Outcome::Done {} => {}
        Outcome::Blocked { on } => {
            let mut items = on.into_inner();
            for (idx, blocker) in items.iter_mut().enumerate() {
                redact_blocker(blocker, &format!("$.outcome.on[{idx}]"), masked);
            }
            let Ok(on) = NonEmpty::new(items) else {
                unreachable!("redacting blockers preserves non-empty list");
            };
            *outcome = Outcome::Blocked { on };
        }
        Outcome::Failed { mut failure } => {
            match &mut failure {
                Failure::Infeasible { why } => {
                    redact_text_field(why, "$.outcome.failure.why", true, masked);
                }
                Failure::Engine { error } => {
                    redact_text_field(error, "$.outcome.failure.error", true, masked);
                }
                Failure::Budget {} => {}
            }
            *outcome = Outcome::Failed { failure };
        }
    }
}

fn redact_blocker(blocker: &mut Blocker, path: &str, masked: &mut Vec<MaskedField>) {
    match blocker {
        Blocker::Decision { question } => {
            redact_text_field(question, &format!("{path}.question"), true, masked);
        }
        Blocker::Environment { what } => {
            redact_text_field(what, &format!("{path}.what"), true, masked);
        }
        Blocker::Lease { .. } | Blocker::Dependency { .. } => {}
    }
}

fn redact_record_fixed(text: &str) -> Option<(String, Vec<&'static str>)> {
    let (mut current, hits) = spawn_core::redact::redact_record_traced(text);
    if current == text {
        return None;
    }
    let mut rules = Vec::new();
    for hit in hits {
        if !rules.contains(&hit.rule) {
            rules.push(hit.rule);
        }
    }
    for _ in 1..MAX_REDACT_PASSES {
        let (next, next_hits) = spawn_core::redact::redact_record_traced(&current);
        if next == current {
            break;
        }
        for hit in next_hits {
            if !rules.contains(&hit.rule) {
                rules.push(hit.rule);
            }
        }
        current = next;
    }
    Some((current, rules))
}

fn fit_masked_prose<const N: usize>(masked: &str) -> Option<Text<N>> {
    if masked.len() <= N {
        return Text::new(masked).ok();
    }
    let keep = masked.floor_char_boundary(N.saturating_sub(PROSE_ELLIPSIS.len()));
    let prefix = masked[..keep].trim_end();
    if prefix.is_empty() {
        return None;
    }
    let fitted = format!("{prefix}{PROSE_ELLIPSIS}");
    if spawn_core::redact::redact_record_traced(&fitted).0 != fitted {
        return None;
    }
    Text::new(fitted).ok()
}

fn redact_text_field<const N: usize>(
    field: &mut Text<N>,
    path: &str,
    allow_truncate: bool,
    masked: &mut Vec<MaskedField>,
) {
    let Some((out, rules)) = redact_record_fixed(field.as_str()) else {
        return;
    };
    let next = if allow_truncate {
        fit_masked_prose::<N>(&out)
    } else {
        Text::new(out).ok()
    };
    if let Some(next) = next {
        *field = next;
        masked.push(MaskedField {
            path: path.to_string(),
            rules,
        });
    }
}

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
        .map(|path| blob(view, &path).map(|b| Artifact { path, blob: b }))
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
        .map_err(|e| SealRefusal::Packet(e.to_string()))?;
    Ok((packet, digest))
}

// --- Path-Only Pre-Gate Invariants ---

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RegistryFile {
    Bytes(Vec<u8>),
    Unreadable(String),
}

pub(crate) trait Sources {
    fn object(&self, digest: &Sha256) -> Result<Option<Vec<u8>>, String>;
    fn registry(&self) -> Result<RegistryFile, String>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Violation {
    Protected { list: Sha256, paths: Vec<RepoPath> },
    ProtectedListUnreadable { list: Sha256, why: String },
    Unregistered { paths: Vec<RepoPath> },
    RegistryUnreadable { why: String },
    OutsideLeases { paths: Vec<RepoPath> },
    Intent { detail: String },
}

fn listed(paths: &[RepoPath]) -> String {
    paths
        .iter()
        .map(|p| format!("`{p}`"))
        .collect::<Vec<_>>()
        .join(", ")
}

impl Violation {
    pub(crate) fn describe(&self) -> String {
        match self {
            Self::Protected { list, paths } => {
                format!(
                    "it changes protected paths (list {list}): {}",
                    listed(paths)
                )
            }
            Self::ProtectedListUnreadable { list, why } => {
                format!("its protected list {list} cannot be read ({why})")
            }
            Self::Unregistered { paths } => format!(
                "it adds files the feature registry (`{REGISTRY}`) does not name: {}",
                listed(paths)
            ),
            Self::RegistryUnreadable { why } => {
                format!("it adds files, and the feature registry cannot be read ({why})")
            }
            Self::OutsideLeases { paths } => {
                format!(
                    "it changes paths outside the task's leases: {}",
                    listed(paths)
                )
            }
            Self::Intent { detail } => format!("its intent contract is not satisfied: {detail}"),
        }
    }
}

#[rustfmt::skip]
pub(crate) fn check_intent(contract: &TaskContract, packet: &HandoffPacket) -> Vec<Violation> {
    let Some(spec) = &contract.intent else { return Vec::new(); };
    let mut out: Vec<_> = spawn_core::coord::verify_intent_node(spec, true)
        .into_iter()
        .map(|v| Violation::Intent { detail: serde_json::to_string(&v).unwrap_or_else(|_| format!("{v:?}")) })
        .collect();
    if !matches!(packet.outcome, Outcome::Done {}) { return out; }
    for wt in spec.witnesses.iter() {
        let outcome = match wt.oracle() {
            Some(WitnessOracle::Check { name }) => {
                let mut seen = None;
                for f in &packet.facts { if let Evidence::Check { name: n, passed, .. } = &f.evidence && n == name { seen = Some(seen.unwrap_or(true) && *passed); } }
                seen
            }
            Some(WitnessOracle::Test { name }) => {
                let mut seen = None;
                for f in &packet.facts { if let Evidence::Test { name: n, passed, .. } = &f.evidence && n == name { seen = Some(seen.unwrap_or(true) && *passed); } }
                seen
            }
            _ => None,
        };
        match outcome {
            Some(true) => {}
            Some(false) => out.push(Violation::Intent { detail: format!("witness '{}' failed in handoff facts", wt.id().as_str()) }),
            None => out.push(Violation::Intent { detail: format!("witness '{}' has no verifiable passing evidence in handoff facts", wt.id().as_str()) }),
        }
    }
    out
}

pub(crate) fn added(
    touched: &BTreeSet<RepoPath>,
    head: &impl CommitView,
    base: &impl CommitView,
) -> Result<BTreeSet<RepoPath>, String> {
    let mut out = BTreeSet::new();
    for path in touched {
        if head.is_leaf(path)? && !base.is_leaf(path)? {
            out.insert(path.clone());
        }
    }
    Ok(out)
}

pub(crate) fn check(
    contract: &TaskContract,
    touched: &BTreeSet<RepoPath>,
    added_paths: &BTreeSet<RepoPath>,
    sources: &impl Sources,
) -> Result<Vec<Violation>, String> {
    let mut violations = Vec::new();
    for inv in &contract.invariants {
        let found = match inv {
            Invariant::ProtectedPathsUntouched { list } => {
                let Some(bytes) = sources.object(list)? else {
                    violations.push(Violation::ProtectedListUnreadable {
                        list: *list,
                        why: "no store holds it".to_string(),
                    });
                    continue;
                };
                match ProtectedList::parse(&bytes) {
                    Err(why) => Some(Violation::ProtectedListUnreadable { list: *list, why }),
                    Ok(parsed) => {
                        let paths: Vec<RepoPath> = touched
                            .iter()
                            .filter(|p| parsed.protects(p.as_str()))
                            .cloned()
                            .collect();
                        (!paths.is_empty()).then_some(Violation::Protected { list: *list, paths })
                    }
                }
            }
            Invariant::RegistryCoversFiles {} => check_registered(added_paths, sources)?,
            Invariant::LeasesRespected {} => {
                let paths: Vec<RepoPath> = touched
                    .iter()
                    .filter(|p| !contract.leases.iter().any(|l| l.path.covers(p)))
                    .cloned()
                    .collect();
                (!paths.is_empty()).then_some(Violation::OutsideLeases { paths })
            }
            Invariant::BaseTestsKept {} | Invariant::NoBuildTimeCode {} => None,
        };
        violations.extend(found);
    }
    Ok(violations)
}

fn check_registered(
    added_paths: &BTreeSet<RepoPath>,
    sources: &impl Sources,
) -> Result<Option<Violation>, String> {
    if added_paths.is_empty() {
        return Ok(None);
    }
    let registry = match sources.registry()? {
        RegistryFile::Bytes(bytes) => serde_json::from_slice::<FeatureRegistry>(&bytes)
            .map_err(|e| format!("`{REGISTRY}` does not parse: {e}")),
        RegistryFile::Unreadable(why) => Err(why),
    };
    let registry = match registry {
        Ok(r) => r,
        Err(why) => return Ok(Some(Violation::RegistryUnreadable { why })),
    };
    let inventory: Vec<InventoryEntry> = added_paths
        .iter()
        .map(|p| InventoryEntry {
            path: p.as_str().to_string(),
            tracked: true,
            size_bytes: 0,
            sha256: None,
        })
        .collect();
    let paths: Vec<RepoPath> = scan_coverage(&registry, &inventory, 0)
        .unassociated_files
        .iter()
        .filter_map(|w| RepoPath::new(w.path.as_str()).ok())
        .collect();
    Ok((!paths.is_empty()).then_some(Violation::Unregistered { paths }))
}

// --- D6 Tree View ---

pub(crate) struct D6Tree<'a> {
    cas: &'a CasMerkleStore,
    root: Digest,
}

pub(crate) fn main_parent<'p>(merge: &str, parents: &'p [String]) -> Result<&'p str, String> {
    match parents {
        [_, main, ..] => Ok(main.as_str()),
        _ => Err(format!("the base_merged commit {merge} has no main parent")),
    }
}

struct BoundedWriter {
    bytes: Option<Vec<u8>>,
    seen: usize,
    cap: usize,
    over: bool,
}

impl BoundedWriter {
    const fn collect(cap: usize) -> Self {
        Self {
            bytes: Some(Vec::new()),
            seen: 0,
            cap,
            over: false,
        }
    }

    const fn discard(cap: usize) -> Self {
        Self {
            bytes: None,
            seen: 0,
            cap,
            over: false,
        }
    }
}

impl std::io::Write for BoundedWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if self.seen.saturating_add(buf.len()) > self.cap {
            self.over = true;
            return Err(std::io::Error::other(format!(
                "more than {} bytes",
                self.cap
            )));
        }
        self.seen = self.seen.saturating_add(buf.len());
        if let Some(out) = &mut self.bytes {
            out.extend_from_slice(buf);
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> D6Tree<'a> {
    pub(crate) fn of_commit(
        cas: &'a CasMerkleStore,
        store: &PostgresStore,
        commit: &str,
    ) -> Result<Self, String> {
        let row = store
            .get_snapshot_by_oid(commit)
            .map_err(|e| format!("look up the D6 snapshot of {commit}: {e}"))?
            .ok_or_else(|| format!("commit {commit} has no D6 snapshot"))?;
        let root = Digest::parse(&row.tree).map_err(|e| format!("the tree of {commit}: {e}"))?;
        Ok(Self { cas, root })
    }

    #[cfg(test)]
    pub(crate) const fn of_root(cas: &'a CasMerkleStore, root: Digest) -> Self {
        Self { cas, root }
    }

    pub(crate) const fn root(&self) -> &Digest {
        &self.root
    }

    pub(crate) fn merged_main(
        cas: &'a CasMerkleStore,
        store: &PostgresStore,
        merge: &str,
    ) -> Result<Self, String> {
        let row = store
            .get_snapshot_by_oid(merge)
            .map_err(|e| format!("look up the D6 snapshot of {merge}: {e}"))?
            .ok_or_else(|| format!("the merge {merge} has no D6 snapshot"))?;
        let parent = main_parent(merge, &row.parents)?;
        let main = store
            .get_snapshot(parent)
            .map_err(|e| format!("look up the D6 snapshot {parent}: {e}"))?
            .ok_or_else(|| format!("the merge {merge}'s main {parent} has no D6 snapshot"))?;
        let root = Digest::parse(&main.tree).map_err(|e| format!("the tree of {parent}: {e}"))?;
        Ok(Self { cas, root })
    }

    pub(crate) fn touched(&self, head: &Self) -> Result<BTreeSet<RepoPath>, String> {
        self.cas
            .changed_paths(&self.root, &head.root)
            .map_err(|e| format!("diff the trees: {e}"))?
            .into_iter()
            .map(|p| {
                let text = p
                    .as_str()
                    .ok_or_else(|| format!("the changed path {} is not UTF-8", p.shown()))?;
                RepoPath::new(text).map_err(|e| format!("the changed path {text}: {e}"))
            })
            .collect()
    }

    fn lookup(&self, path: &RepoPath) -> Result<Option<Entry>, String> {
        let mut tree = self.root.clone();
        let names: Vec<&str> = path.as_str().split('/').collect();
        for (idx, name) in names.iter().enumerate() {
            let listing = self
                .cas
                .read_tree_cached_with(&tree, OnDamage::Keep)
                .map_err(|e| format!("read the tree of {path}: {e}"))?;
            let Ok(found) = listing
                .entries
                .binary_search_by(|e| e.name.as_slice().cmp(name.as_bytes()))
            else {
                return Ok(None);
            };
            let entry = &listing.entries[found];
            let last = idx + 1 == names.len();
            match (entry.kind, last) {
                (TreeEntryKind::File | TreeEntryKind::Executable, true) => {
                    if !fits(entry.size, MAX_SEAL_BLOB_BYTES) {
                        return Ok(Some(Entry::Oversized(entry.size)));
                    }
                    let sha = Digest::from_raw_sha256(entry.id)
                        .to_string()
                        .parse()
                        .map_err(|e| format!("{e}"))?;
                    return Ok(Some(Entry::Blob(sha)));
                }
                (TreeEntryKind::Dir, true) => return Ok(Some(Entry::Directory)),
                (TreeEntryKind::Symlink, true) => return Ok(Some(Entry::Symlink)),
                (TreeEntryKind::Gitlink, true) => return Ok(Some(Entry::Gitlink)),
                (TreeEntryKind::Dir, false) => tree = Digest::from_raw_sha256(entry.id),
                (TreeEntryKind::Symlink, false) => return Ok(Some(Entry::ThroughSymlink)),
                (_, false) => return Ok(None),
            }
        }
        Ok(None)
    }
}

impl CommitView for D6Tree<'_> {
    fn entry(&self, path: &RepoPath) -> Result<Option<Entry>, String> {
        self.lookup(path)
    }

    fn blob_verifies(&self, digest: &Sha256) -> Result<bool, String> {
        let mut seen = BoundedWriter::discard(MAX_SEAL_BLOB_BYTES);
        let streamed =
            self.cas
                .cas()
                .stream_blob_with(&digest_of(digest), &mut seen, OnDamage::Keep);
        if seen.over {
            return Err(format!(
                "the store holds {digest} larger than the {MAX_SEAL_BLOB_BYTES} bytes a seal \
                 cites, whatever the tree says of it"
            ));
        }
        streamed
            .map(|_| true)
            .map_err(|e| format!("verify {digest}: {e}"))
    }
}

impl Sources for D6Tree<'_> {
    fn object(&self, digest: &Sha256) -> Result<Option<Vec<u8>>, String> {
        let mut read = BoundedWriter::collect(MAX_SEAL_BLOB_BYTES);
        let d = digest_of(digest);
        let streamed = self
            .cas
            .cas()
            .stream_blob_with(&d, &mut read, OnDamage::Keep);
        if read.over {
            return Err(format!(
                "the store holds {d} larger than the {MAX_SEAL_BLOB_BYTES} bytes a seal reads"
            ));
        }
        match streamed {
            Ok(_) => Ok(read.bytes),
            Err(e) if e.is_not_found() => Ok(None),
            Err(e) => Err(format!("read {d}: {e}")),
        }
    }

    fn registry(&self) -> Result<RegistryFile, String> {
        let path = RepoPath::new(REGISTRY).map_err(|e| e.to_string())?;
        let blob = match self.lookup(&path)? {
            Some(Entry::Blob(b)) => b,
            Some(Entry::Oversized(size)) => {
                return Ok(RegistryFile::Unreadable(format!(
                    "`{REGISTRY}` is {size} bytes in the tree, over the {MAX_SEAL_BLOB_BYTES} a seal reads"
                )));
            }
            Some(other) => {
                return Ok(RegistryFile::Unreadable(format!(
                    "`{REGISTRY}` is {}, not a file",
                    other.kind()
                )));
            }
            None => {
                return Ok(RegistryFile::Unreadable(format!(
                    "the tree holds no `{REGISTRY}`"
                )));
            }
        };
        let mut read = BoundedWriter::collect(MAX_SEAL_BLOB_BYTES);
        let streamed =
            self.cas
                .cas()
                .stream_blob_with(&digest_of(&blob), &mut read, OnDamage::Keep);
        if read.over {
            return Ok(RegistryFile::Unreadable(format!(
                "`{REGISTRY}` holds more than the {MAX_SEAL_BLOB_BYTES} bytes a seal reads, \
                 whatever the tree says of it"
            )));
        }
        match streamed {
            Ok(_) => Ok(RegistryFile::Bytes(read.bytes.unwrap_or_default())),
            Err(e) if e.is_not_found() => Err(format!("the store holds no `{REGISTRY}` ({blob})")),
            Err(e) => Err(format!("read `{REGISTRY}` ({blob}) from the store: {e}")),
        }
    }
}

#[cfg(test)]
#[rustfmt::skip]
mod tests {
    use super::*;
    #[test]
    fn preflight_file_rejects_symlink_and_non_regular() {
        let sc = crate::test_scratch::TestScratch::new("seal", "preflight-nofollow");
        let (golden, link) = (sc.path().join("handoff.json"), sc.path().join("link.json"));
        std::fs::write(&golden, include_bytes!("../../../spawn-core/testdata/context-v1/handoff-draft.ctx")).unwrap(); assert_eq!(preflight_file(&golden, None), Ok(HandoffPreflight::Valid {}));
        std::os::unix::fs::symlink(&golden, &link).unwrap(); assert!(matches!(preflight_file(&link, None), Ok(HandoffPreflight::Invalid { violations }) if violations[0].contains("not a regular file")));
        assert!(matches!(preflight_file(&sc.path().join("missing"), None), Ok(HandoffPreflight::Invalid { violations }) if violations[0].contains("there is no")));
    }
}

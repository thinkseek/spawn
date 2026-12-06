//! A task's context as one pack (Phase 2A): what a worker reads beside its
//! prompt, built once and delivered two ways.
//!
//! A [`ContextPack`] holds the task's contract and the bundle it names
//! (`contract.json`, `bundle.json`), every record those name and every
//! sealed handoff its resident's memory folds (`records/<hex>.json`), the
//! resident's portable memory (`memory.json`, [`ResidentMemory`]) and the
//! domain feature-map slice its leases fall in (`feature-slice.json`), each
//! when present, and a manifest of them all (`manifest.json`: version 1 and
//! the sha256 of every other file). [`ContextPack::entries`] is the one
//! serializer both deliveries use:
//!
//! - **Here**, each entry is written under the worker's `.spawn/context/`
//!   ([`super::context_files`]), only where it differs.
//! - **To a node**, the entries are one deterministic plain ustar archive
//!   ([`ContextPack::archive`]: sorted names, mode 0644, mtime 0, owner and
//!   group 0, no directory entries, no links, no compression), which Go
//!   `spawn-node/internal/untar` unpacks as it is. It is published as the
//!   grant's `context_pack` artifact, its digest the agent's
//!   `context_digest`; never inlined into the prompt, which stays within
//!   [`crate::agent_jobs::MAX_PROMPT_BYTES`].
//!
//! A resident's memory is the latest [`MEMORY_RECORD_CAP`] handoffs sealed
//! for its tasks, newest first, whole packets only and at most
//! [`MEMORY_PACKET_BYTES`] of them: a node that takes the resident over
//! (a failover, a new node) reads what it established, however its session
//! starts (`PromptMode::Resume` or not). It is kept in the context store as
//! any record is, pinned under the task it was sent with.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use serde::{Deserialize, Serialize};
use spawn_core::coord::{
    Canonical, ContextBundle, FileLockLease, HandoffPacket, Invariant, Outcome, RECORD_CAP,
    RepoPath, Sha256, Text,
};
use spawn_core::id::CommitId;
use spawn_core::node_proto::grant::CONTEXT_PACK_MAX_BYTES;
use spawn_postgres::{ContextRecord, HeldContract, PostgresStore};

use super::context_files::{context_store, referenced};
use crate::coord_store::cas::ContextCas;

/// The most sealed handoffs a resident's memory folds.
pub(crate) const MEMORY_RECORD_CAP: usize = 8;

/// The most bytes of sealed handoff packets a memory carries beside it
/// (whole packets, the newest kept).
pub(crate) const MEMORY_PACKET_BYTES: usize = 256 * 1024;

/// The manifest's version.
pub(crate) const PACK_VERSION: u32 = 1;

/// The manifest, relative to the context directory.
pub(crate) const MANIFEST: &str = "manifest.json";
/// The contract's canonical bytes.
pub(crate) const CONTRACT: &str = "contract.json";
/// The bundle the contract names.
pub(crate) const BUNDLE: &str = "bundle.json";
/// The resident's portable memory.
pub(crate) const MEMORY: &str = "memory.json";
/// The domain feature-map slice the task's leases fall in.
pub(crate) const FEATURE_SLICE: &str = "feature-slice.json";
/// The directory of the records the others name.
pub(crate) const RECORDS: &str = "records";
/// The member an over-long task brief is externalized as (PR self-heal root
/// cause 6): the node unpacks the context pack under the workspace's
/// `.spawn/context/`, so the short inline prompt points the agent at this
/// file instead of carrying a brief that would exceed the grant's 8 KiB cap.
pub(crate) const BRIEF_FILE: &str = "brief.md";

/// The longest name a plain ustar header holds.
const USTAR_NAME: usize = 100;
/// A tar block.
const BLOCK: usize = 512;

/// The most bytes a pack's archive may be: what a grant takes as its
/// `context_pack` artifact.
pub(crate) fn pack_cap() -> usize {
    usize::try_from(CONTEXT_PACK_MAX_BYTES).unwrap_or(usize::MAX)
}

/// Why a pack of `bytes` is more than `cap` allows.
fn over_cap(bytes: usize, cap: usize) -> String {
    format!("the task's context pack is {bytes} bytes as an archive, over the {cap} a node is sent")
}

/// The bytes a member of `size` bytes takes in an archive: its header, its
/// bytes, and the padding to the next block.
fn member_bytes(size: usize) -> usize {
    BLOCK + size.div_ceil(BLOCK) * BLOCK
}

/// The bytes one member takes in the manifest's JSON: its name and a
/// `sha256:` digest, each quoted, the `:` between them and the `,` after.
fn manifest_line(name: &str) -> usize {
    name.len() + "\"\":\"sha256:\",".len() + 64
}

/// A running account of what a pack's archive would take, kept while its
/// records are read so a record is refused before its bytes are ever
/// allocated: per member its header, bytes and padding and the line
/// naming it in the manifest, and for the archive its two closing blocks
/// and the manifest's own header and padding. Rounded up, never down, so
/// whatever this allows the exact count of [`ContextPack::archive`]
/// allows too.
struct Budget {
    spent: usize,
    cap: usize,
}

impl Budget {
    /// A pack's budget within `cap`: its two closing blocks, and the
    /// manifest's own header and two blocks of room for the fixed part of
    /// its JSON and the padding of the last block.
    const fn within(cap: usize) -> Self {
        Self {
            spent: 5 * BLOCK,
            cap,
        }
    }

    /// The most bytes a member named `name` may hold and still fit; none
    /// when it cannot fit at all. Its padding is counted whole, so what
    /// fits here fits the archive, and never more than one whole pack,
    /// which a bounded read can always read one byte past.
    fn left_for(&self, name: &str) -> u64 {
        let fixed = self
            .spent
            .saturating_add(BLOCK)
            .saturating_add(BLOCK - 1)
            .saturating_add(manifest_line(name));
        u64::try_from(self.cap.saturating_sub(fixed))
            .unwrap_or(CONTEXT_PACK_MAX_BYTES)
            .min(CONTEXT_PACK_MAX_BYTES)
    }

    /// `name`'s `size` bytes taken from the budget; refused when the
    /// archive would then be over its cap.
    fn spend(&mut self, name: &str, size: usize) -> Result<(), String> {
        self.spent = self
            .spent
            .saturating_add(member_bytes(size))
            .saturating_add(manifest_line(name));
        if self.spent > self.cap {
            return Err(over_cap(self.spent, self.cap));
        }
        Ok(())
    }
}

/// The entry of the record `digest`, relative to the context directory:
/// `records/<hex>.json`.
pub(crate) fn record_entry(digest: &Sha256) -> String {
    let text = digest.to_string();
    let hex = text.strip_prefix("sha256:").unwrap_or(&text);
    format!("{RECORDS}/{hex}.json")
}

/// Bytes and their digest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Record {
    pub(crate) digest: Sha256,
    pub(crate) bytes: Vec<u8>,
}

impl Record {
    /// `bytes`, addressed by their sha256.
    pub(crate) fn of(bytes: Vec<u8>) -> Self {
        Self {
            digest: Sha256::of(&bytes),
            bytes,
        }
    }
}

/// One sealed handoff as a resident's memory remembers it: its task,
/// digest (its packet is `records/<hex>.json` beside it), commit, outcome
/// and summary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Remembered {
    pub(crate) task: i64,
    pub(crate) handoff: Sha256,
    pub(crate) commit: CommitId,
    pub(crate) outcome: Outcome,
    pub(crate) summary: Text<2048>,
}

/// A resident's portable memory: the handoffs sealed for its tasks, newest
/// first, at most [`MEMORY_RECORD_CAP`]. A `spawn-context-v1` record of its
/// own, so its digest is the sha256 of the bytes a node reads.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ResidentMemory {
    pub(crate) agent: Text<200>,
    pub(crate) handoffs: Vec<Remembered>,
}

impl Canonical for ResidentMemory {}

/// A memory folded: its record and the packets it names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Folded {
    pub(crate) memory: Record,
    pub(crate) packets: Vec<Record>,
}

impl ResidentMemory {
    /// `agent`'s memory of `sealed` (newest first, each with the digest
    /// its record names, as [`PostgresStore::agent_sealed_handoffs`] reads
    /// them): the first [`MEMORY_RECORD_CAP`], cut at the first packet
    /// that would take their bytes past [`MEMORY_PACKET_BYTES`], so the
    /// same handoffs always fold to the same bytes. None when nothing is
    /// left; refused when a packet does not rebuild to its digest.
    pub(crate) fn fold(
        agent: &str,
        sealed: &[(Sha256, HandoffPacket)],
    ) -> Result<Option<Folded>, String> {
        let mut handoffs = Vec::new();
        let mut packets = Vec::new();
        let mut carried = 0usize;
        for (digest, packet) in sealed.iter().take(MEMORY_RECORD_CAP) {
            let bytes = packet.encode().map_err(|error| error.to_string())?;
            if Sha256::of(&bytes) != *digest {
                return Err(format!(
                    "task {}'s handoff {digest} rebuilds as {}",
                    packet.task,
                    Sha256::of(&bytes)
                ));
            }
            if carried + bytes.len() > MEMORY_PACKET_BYTES {
                break;
            }
            carried += bytes.len();
            handoffs.push(Remembered {
                task: packet.task,
                handoff: *digest,
                commit: packet.commit.clone(),
                outcome: packet.outcome.clone(),
                summary: packet.summary.clone(),
            });
            packets.push(Record {
                digest: *digest,
                bytes,
            });
        }
        if handoffs.is_empty() {
            return Ok(None);
        }
        let memory = Self {
            agent: Text::new(agent).map_err(|error| format!("agent {agent}: {error}"))?,
            handoffs,
        };
        let bytes = memory.encode().map_err(|error| error.to_string())?;
        Ok(Some(Folded {
            memory: Record::of(bytes),
            packets,
        }))
    }
}

/// A task's context: each part when present ([`ContextPack::entries`]).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct ContextPack {
    contract: Option<Record>,
    bundle: Option<Record>,
    memory: Option<Record>,
    feature_slice: Option<Record>,
    /// Every record the others name, by digest.
    records: BTreeMap<Sha256, Vec<u8>>,
    /// The decisions read back from the control log because the store no
    /// longer held them, still to be written into it
    /// ([`Self::keep_restored`]). Kept apart so nothing is written for a
    /// pack that turns out to be over the cap a node is sent.
    restored: Vec<Sha256>,
}

impl ContextPack {
    /// The context of task `task` held under `held` (checked as task
    /// `task`'s recorded revision first): its contract, the bundle it
    /// names, and every record either names (the contract's own record, its
    /// bundle's and protected lists'; the bundle's facts, decisions and
    /// protected lists, `bundled`), from `cas`. A decision `cas` no longer
    /// holds is read back from the control log through `store`
    /// ([`restored`]) and, the pack counted whole, written into `cas`
    /// again and pinned under the task ([`Self::keep_restored`]); any
    /// other record missing, or a bundle that is none, is an error:
    /// nothing is sent that names a file the worker cannot read.
    ///
    /// What a delivery here takes, which is the pack as it stands. A
    /// delivery to a node attaches a memory to it first, so it builds the
    /// pack with [`Self::contracted_within`] and keeps its restored
    /// decisions itself, once that whole pack is within its cap.
    pub(crate) fn contracted(
        task: i64,
        held: &HeldContract,
        cas: &ContextCas,
        store: Option<&PostgresStore>,
    ) -> Result<Self, String> {
        let pack = Self::contracted_within(task, held, cas, store, pack_cap())?;
        pack.keep_restored(task, Ok(cas))?;
        Ok(pack)
    }

    /// [`Self::contracted`] within `cap` bytes of archive ([`Budget`]):
    /// every record is read within what is left of that budget, so a
    /// store object larger than the pack has room for is refused before
    /// one byte of it is allocated and no archive is ever built over the
    /// cap a node is sent.
    pub(crate) fn contracted_within(
        task: i64,
        held: &HeldContract,
        cas: &ContextCas,
        store: Option<&PostgresStore>,
        cap: usize,
    ) -> Result<Self, String> {
        held.check(task)?;
        let contract = held.contract.encode().map_err(|error| error.to_string())?;
        // The contract's bytes are two members of the archive: the file
        // the worker reads, and the record its digest names.
        let mut budget = Budget::within(cap);
        budget.spend(CONTRACT, contract.len())?;
        budget.spend(&record_entry(&held.digest), contract.len())?;
        let mut records = BTreeMap::from([(held.digest, contract.clone())]);
        for digest in referenced(held) {
            if records.contains_key(&digest) {
                continue;
            }
            let name = record_entry(&digest);
            let bytes = fetch(cas, digest, "contract", task, budget.left_for(&name))?;
            budget.spend(&name, bytes.len())?;
            records.insert(digest, bytes);
        }
        let bundle = held.contract.context.bundle;
        let named = records
            .get(&bundle)
            .map(Vec::as_slice)
            .map(ContextBundle::decode)
            .transpose()
            .map_err(|error| {
                format!("{bundle}, the bundle its contract names, is no bundle: {error}")
            })?;
        budget.spend(BUNDLE, records.get(&bundle).map_or(0, Vec::len))?;
        let mut from_log = Vec::new();
        for digest in named.iter().flat_map(bundled) {
            if records.contains_key(&digest) {
                continue;
            }
            let decision = named
                .as_ref()
                .is_some_and(|bundle| bundle.decisions.contains(&digest));
            let name = record_entry(&digest);
            let (bytes, read_back) = match cas.get_bounded(&digest, budget.left_for(&name))? {
                Some(bytes) => (bytes, false),
                // A decision is in the log as well as the store: evicted
                // here, it is read back from there, so the worker reads
                // what its bundle names. Written into the store only once
                // the whole pack is within its cap.
                None if decision => (restored(task, digest, store)?, true),
                None => return Err(absent(task, digest, "bundle")),
            };
            // Charged before it is one of the pack's: a record the budget
            // refuses leaves nothing of itself behind to write.
            budget.spend(&name, bytes.len())?;
            if read_back {
                from_log.push(digest);
            }
            records.insert(digest, bytes);
        }
        Ok(Self {
            contract: Some(Record {
                digest: held.digest,
                bytes: contract,
            }),
            bundle: records.get(&bundle).map(|bytes| Record {
                digest: bundle,
                bytes: bytes.clone(),
            }),
            memory: None,
            feature_slice: None,
            records,
            restored: from_log,
        })
    }

    /// This pack with `folded`, a resident's memory, and its packets.
    pub(crate) fn with_memory(mut self, folded: Option<Folded>) -> Self {
        if let Some(Folded { memory, packets }) = folded {
            for packet in packets {
                self.records.insert(packet.digest, packet.bytes);
            }
            self.memory = Some(memory);
        }
        self
    }

    /// This pack with `slice`, a domain feature-map slice, where the pack
    /// is then still within `cap`, and whether it took it. The slice is a
    /// hint read from the published base's registry: a pack already at
    /// its cap is delivered without the hint rather than refused, since
    /// by then the baseline it was built against is published and the
    /// delivery is the only thing left to do.
    pub(crate) fn with_feature_slice_if_fits(
        mut self,
        slice: Option<Record>,
        cap: usize,
    ) -> (Self, bool) {
        let Some(slice) = slice else {
            return (self, true);
        };
        let without = self.feature_slice.replace(slice);
        if self.within(cap).is_ok() {
            return (self, true);
        }
        self.feature_slice = without;
        (self, false)
    }

    /// Every decision this pack read back from the control log written
    /// into `cas` again and pinned under task `task`: its bytes are the
    /// digest's, checked when they were read, so this puts back exactly
    /// what the bundle names.
    ///
    /// Called only once the whole pack is counted within its cap, so a
    /// pack refused for its size leaves the store and its pins exactly as
    /// they were. A pack that read none wants no store at all, which is
    /// why `cas` is the store's own answer rather than a store.
    fn keep_restored(&self, task: i64, cas: Result<&ContextCas, String>) -> Result<(), String> {
        if self.restored.is_empty() {
            return Ok(());
        }
        let cas = cas?;
        for digest in &self.restored {
            let bytes = self.records.get(digest).ok_or_else(|| {
                format!("the decision {digest} is not in the pack it was read for")
            })?;
            let put = cas.put_bytes(bytes)?;
            if put != *digest {
                return Err(format!("the decision {digest} was kept as {put}"));
            }
        }
        cas.pin_task(task, &self.restored)
    }

    /// Whether it carries a contract: its worker's report is a handoff.
    pub(crate) const fn contracted_pack(&self) -> bool {
        self.contract.is_some()
    }

    /// The resident's memory, if it carries one.
    pub(crate) const fn memory(&self) -> Option<&Record> {
        self.memory.as_ref()
    }

    /// Every record it names (the memory's packets among them), by digest.
    pub(crate) const fn records(&self) -> &BTreeMap<Sha256, Vec<u8>> {
        &self.records
    }

    /// Every file of the pack, relative to the context directory, by name:
    /// each part present, every record as `records/<hex>.json`, and the
    /// manifest naming the sha256 of every other file.
    pub(crate) fn entries(&self) -> BTreeMap<String, Vec<u8>> {
        self.laid_out()
            .into_iter()
            .map(|(name, bytes)| (name, bytes.into_owned()))
            .collect()
    }

    /// [`Self::entries`] with the pack's own bytes borrowed and only the
    /// manifest's built here: what both serializers read, so neither
    /// copies every record to count or write it.
    fn laid_out(&self) -> BTreeMap<String, Cow<'_, [u8]>> {
        let mut entries: BTreeMap<String, Cow<'_, [u8]>> = BTreeMap::new();
        for (name, part) in [
            (CONTRACT, &self.contract),
            (BUNDLE, &self.bundle),
            (MEMORY, &self.memory),
            (FEATURE_SLICE, &self.feature_slice),
        ] {
            if let Some(record) = part {
                entries.insert(name.to_string(), Cow::Borrowed(&record.bytes));
            }
        }
        for (digest, bytes) in &self.records {
            entries.insert(record_entry(digest), Cow::Borrowed(bytes));
        }
        let digests: BTreeMap<&str, String> = entries
            .iter()
            .map(|(name, bytes)| (name.as_str(), Sha256::of(bytes).to_string()))
            .collect();
        let manifest = serde_json::json!({"version": PACK_VERSION, "digests": digests});
        entries.insert(
            MANIFEST.to_string(),
            Cow::Owned(manifest.to_string().into_bytes()),
        );
        entries
    }

    /// The pack as one deterministic plain ustar archive of
    /// [`Self::entries`]: what a node unpacks under the workspace's
    /// `.spawn/context/`. The same pack is always the same bytes. Refused
    /// when it would be over the cap a node is sent, before it is built.
    pub(crate) fn archive(&self) -> Result<Vec<u8>, String> {
        self.archive_within(pack_cap())
    }

    /// [`Self::archive`] within `cap` bytes: counted exactly — every
    /// header, every byte, every pad block, the manifest and the two
    /// closing blocks — and refused before anything is allocated.
    pub(crate) fn archive_within(&self, cap: usize) -> Result<Vec<u8>, String> {
        written(&self.laid_out(), cap)
    }

    /// How many bytes this pack's archive is, refused when that is over
    /// `cap`: what a delivery asks before it publishes anything.
    pub(crate) fn within(&self, cap: usize) -> Result<usize, String> {
        let bytes = archive_bytes(&self.laid_out());
        if bytes > cap {
            return Err(over_cap(bytes, cap));
        }
        Ok(bytes)
    }

    /// [`Self::within`] the cap a node is sent.
    pub(crate) fn within_pack_cap(&self) -> Result<usize, String> {
        self.within(pack_cap())
    }
}

/// Archive owned entries with the same deterministic plain-ustar writer the
/// [`ContextPack`] serializers use, bounded by the node context-pack cap.
fn archive_owned_entries(
    entries: &BTreeMap<String, Vec<u8>>,
    cap: usize,
) -> Result<Vec<u8>, String> {
    let borrowed: BTreeMap<String, Cow<'_, [u8]>> = entries
        .iter()
        .map(|(name, bytes)| (name.clone(), Cow::Borrowed(bytes.as_slice())))
        .collect();
    written(&borrowed, cap)
}

/// A context pack carrying only [`BRIEF_FILE`] with the full task prompt/brief
/// that did not fit the inline grant prompt (the grant JSON is hard-capped at
/// 8 KiB by the node protocol). spawn-node v0.1.11+ unpacks the archive under
/// the workspace's `.spawn/context/`; because the grant itself stays small,
/// this is also compatible with older nodes that enforce the 8 KiB grant cap.
pub(crate) fn brief_only_archive(brief: &str) -> Result<Vec<u8>, String> {
    let mut entries: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    entries.insert(BRIEF_FILE.to_string(), brief.as_bytes().to_vec());
    add_manifest(&mut entries);
    archive_owned_entries(&entries, pack_cap())
}

/// (Re)build the deterministic `manifest.json` naming every current member
/// by its sha256, inserting it into `entries`. The manifest's own digest is
/// not self-named, matching [`ContextPack::laid_out`].
fn add_manifest(entries: &mut BTreeMap<String, Vec<u8>>) {
    let digests: BTreeMap<&str, String> = entries
        .iter()
        .map(|(name, bytes)| (name.as_str(), Sha256::of(bytes.as_slice()).to_string()))
        .collect();
    let manifest = serde_json::json!({"version": PACK_VERSION, "digests": digests});
    entries.insert(MANIFEST.to_string(), manifest.to_string().into_bytes());
}

/// Re-archive an existing contract/memory [`ContextPack`] with an extra
/// [`BRIEF_FILE`] member and a manifest that names every member (including the
/// brief), so a contracted task with an over-long brief keeps its contract,
/// records and memory and still ships exactly one context-pack artifact.
pub(crate) fn pack_archive_with_brief(pack: &ContextPack, brief: &str) -> Result<Vec<u8>, String> {
    let mut entries = pack.entries();
    entries.remove(MANIFEST);
    entries.insert(BRIEF_FILE.to_string(), brief.as_bytes().to_vec());
    add_manifest(&mut entries);
    archive_owned_entries(&entries, pack_cap())
}

/// The record `digest` from `cas`, which task `task`'s `by` (its contract,
/// its bundle) names, within `room` bytes.
fn fetch(
    cas: &ContextCas,
    digest: Sha256,
    by: &str,
    task: i64,
    room: u64,
) -> Result<Vec<u8>, String> {
    cas.get_bounded(&digest, room)?
        .ok_or_else(|| absent(task, digest, by))
}

/// Why a record task `task`'s `by` names is not there.
fn absent(task: i64, digest: Sha256, by: &str) -> String {
    format!(
        "the context store does not hold {digest}, which its {by} names: write the contract \
         again (`spawn task contract {task} --contract-file <file>`)"
    )
}

/// The decision `digest` read back from the control log through `store`
/// for task `task`: its canonical bytes, which are that digest's. A digest
/// the log holds as no decision, or no store to read, is an error. Nothing
/// is written here — [`ContextPack::keep_restored`] puts it back in the
/// store, once the pack it is part of is counted whole.
fn restored(task: i64, digest: Sha256, store: Option<&PostgresStore>) -> Result<Vec<u8>, String> {
    let store = store.ok_or_else(|| absent(task, digest, "bundle"))?;
    let record = store
        .context_record(&digest)
        .map_err(|error| format!("read the decision {digest}: {error}"))?;
    let ContextRecord::Decision(decision) = record.ok_or_else(|| absent(task, digest, "bundle"))?
    else {
        return Err(format!("{digest}, which its bundle names, is no decision"));
    };
    let bytes = decision.encode().map_err(|error| error.to_string())?;
    let read = Sha256::of(&bytes);
    if read != digest {
        return Err(format!("the decision {digest} reads back as {read}"));
    }
    Ok(bytes)
}

/// The digests `bundle` names whose records a worker may read: its facts,
/// its decisions in force and its invariants' protected lists. Never its
/// goal (the digest of the mission's text, which is in the contract and is
/// no record), nor what a decision supersedes.
fn bundled(bundle: &ContextBundle) -> impl Iterator<Item = Sha256> + '_ {
    let lists = bundle
        .invariants
        .iter()
        .filter_map(|invariant| match invariant {
            Invariant::ProtectedPathsUntouched { list } => Some(*list),
            _ => None,
        });
    bundle
        .facts
        .iter()
        .chain(&bundle.decisions)
        .copied()
        .chain(lists)
}

/// `name` as a pack's member may be named: relative, plain ASCII, short
/// enough for a ustar header, no empty, `.` or `..` component, no `\` or
/// NUL.
fn member_name(name: &str) -> Result<&[u8], String> {
    let bytes = name.as_bytes();
    let refused = |why: &str| Err(format!("the pack's member {name:?} {why}"));
    if bytes.is_empty() || bytes.len() > USTAR_NAME {
        return refused("is not 1 to 100 bytes long");
    }
    if !bytes
        .iter()
        .all(|byte| byte.is_ascii_graphic() && *byte != b'\\')
    {
        return refused("is not plain ASCII without `\\`");
    }
    if name
        .split('/')
        .any(|part| part.is_empty() || part == "." || part == "..")
    {
        return refused("is not a relative path of plain components");
    }
    Ok(bytes)
}

/// `value` as `width - 1` octal digits and a NUL.
fn octal(field: &mut [u8], value: u64) -> Result<(), String> {
    let digits = field.len() - 1;
    let text = format!("{value:0digits$o}");
    if text.len() != digits {
        return Err(format!("{value} does not fit {digits} octal digits"));
    }
    field[..digits].copy_from_slice(text.as_bytes());
    field[digits] = 0;
    Ok(())
}

/// The ustar header of a regular file `name` of `size` bytes: mode 0644,
/// owner, group and mtime 0, no owner names.
fn header(name: &[u8], size: u64) -> Result<[u8; BLOCK], String> {
    let mut block = [0u8; BLOCK];
    block[..name.len()].copy_from_slice(name);
    octal(&mut block[100..108], 0o644)?;
    octal(&mut block[108..116], 0)?;
    octal(&mut block[116..124], 0)?;
    octal(&mut block[124..136], size)?;
    octal(&mut block[136..148], 0)?;
    block[156] = b'0';
    block[257..263].copy_from_slice(b"ustar\0");
    block[263..265].copy_from_slice(b"00");
    octal(&mut block[329..337], 0)?;
    octal(&mut block[337..345], 0)?;
    // The checksum: every byte summed with its own field as spaces.
    block[148..156].copy_from_slice(b"        ");
    let sum: u64 = block.iter().map(|byte| u64::from(*byte)).sum();
    let text = format!("{sum:06o}\0 ");
    block[148..156].copy_from_slice(text.as_bytes());
    Ok(block)
}

/// How many bytes the archive of `entries` is, exactly ([`written`]).
fn archive_bytes(entries: &BTreeMap<String, Cow<'_, [u8]>>) -> usize {
    entries
        .values()
        .map(|bytes| member_bytes(bytes.len()))
        .sum::<usize>()
        + 2 * BLOCK
}

/// A plain ustar archive of `entries` (regular files, in name order) and
/// its two closing zero blocks, within `cap` bytes: its whole length is
/// counted and every header built before one byte of the archive is
/// allocated, so nothing over the cap is ever held.
fn written(entries: &BTreeMap<String, Cow<'_, [u8]>>, cap: usize) -> Result<Vec<u8>, String> {
    let total = archive_bytes(entries);
    if total > cap {
        return Err(over_cap(total, cap));
    }
    // Every member's name is a name a header holds before the archive is
    // allocated: a pack is never half built and then refused.
    let names: Vec<&[u8]> = entries
        .keys()
        .map(|name| member_name(name))
        .collect::<Result<_, _>>()?;
    let mut archive = Vec::with_capacity(total);
    for (name, bytes) in names.into_iter().zip(entries.values()) {
        let size = u64::try_from(bytes.len()).map_err(|error| error.to_string())?;
        archive.extend_from_slice(&header(name, size)?);
        archive.extend_from_slice(bytes);
        let pad = (BLOCK - bytes.len() % BLOCK) % BLOCK;
        archive.resize(archive.len() + pad, 0);
    }
    archive.resize(archive.len() + 2 * BLOCK, 0);
    Ok(archive)
}

/// [`written`] of owned `entries`, unbounded: what a test builds an
/// archive of members of its own with.
#[cfg(test)]
pub(crate) fn ustar(entries: &BTreeMap<String, Vec<u8>>) -> Result<Vec<u8>, String> {
    let borrowed: BTreeMap<String, Cow<'_, [u8]>> = entries
        .iter()
        .map(|(name, bytes)| (name.clone(), Cow::Borrowed(bytes.as_slice())))
        .collect();
    written(&borrowed, usize::MAX)
}

/// The members of the plain ustar `archive` ([`ustar`]), each header's
/// checksum, magic and type checked, and its two closing zero blocks: what
/// a test reads a pack back with.
#[cfg(test)]
pub(crate) fn unpack(archive: &[u8]) -> Result<BTreeMap<String, Vec<u8>>, String> {
    let mut members = BTreeMap::new();
    let mut at = 0;
    loop {
        let block = archive.get(at..at + BLOCK).ok_or("a truncated archive")?;
        if block.iter().all(|byte| *byte == 0) {
            let closing = archive
                .get(at + BLOCK..at + 2 * BLOCK)
                .ok_or("one closing block")?;
            if !closing.iter().all(|byte| *byte == 0) || archive.len() != at + 2 * BLOCK {
                return Err("not two closing zero blocks at the end".to_string());
            }
            return Ok(members);
        }
        let field = |range: std::ops::Range<usize>| -> Result<u64, String> {
            let text = std::str::from_utf8(&block[range]).map_err(|error| error.to_string())?;
            u64::from_str_radix(text.trim_end_matches(['\0', ' ']), 8)
                .map_err(|error| error.to_string())
        };
        let mut blank = [0u8; BLOCK];
        blank.copy_from_slice(block);
        blank[148..156].copy_from_slice(b"        ");
        let sum: u64 = blank.iter().map(|byte| u64::from(*byte)).sum();
        if field(148..156)? != sum {
            return Err(format!("a bad checksum at {at}"));
        }
        if block[257..263] != *b"ustar\0" || block[263..265] != *b"00" || block[156] != b'0' {
            return Err(format!("no plain ustar file at {at}"));
        }
        let length = block[..USTAR_NAME]
            .iter()
            .position(|byte| *byte == 0)
            .unwrap_or(USTAR_NAME);
        let name = std::str::from_utf8(&block[..length]).map_err(|error| error.to_string())?;
        let size = usize::try_from(field(124..136)?).map_err(|error| error.to_string())?;
        let data = archive
            .get(at + BLOCK..at + BLOCK + size)
            .ok_or("a truncated member")?;
        members.insert(name.to_string(), data.to_vec());
        at += BLOCK + size.div_ceil(BLOCK) * BLOCK;
    }
}

/// The slice of the feature registry `registry` (the JSON of
/// `docs/feature-map/registry.json`) that `leases` fall in: every feature
/// one of whose files a lease covers, by id, each with its id, title, kind,
/// summary and files. None when no feature is, or the registry does not
/// parse; features past [`RECORD_CAP`] bytes are left out, the last first.
pub(crate) fn feature_slice(registry: &[u8], leases: &BTreeSet<FileLockLease>) -> Option<Record> {
    let parsed: serde_json::Value = serde_json::from_slice(registry).ok()?;
    let covered = |file: &serde_json::Value| {
        file.as_str()
            .and_then(|text| RepoPath::new(text).ok())
            .is_some_and(|path| leases.iter().any(|lease| lease.path.covers(&path)))
    };
    let mut features: BTreeMap<String, serde_json::Value> = BTreeMap::new();
    for feature in parsed["features"].as_array()? {
        let files = feature["files"].as_array().cloned().unwrap_or_default();
        if !files.iter().any(covered) {
            continue;
        }
        let Some(id) = feature["id"].as_str() else {
            continue;
        };
        features.insert(
            id.to_string(),
            serde_json::json!({
                "id": id,
                "title": feature["title"],
                "kind": feature["kind"],
                "summary": feature["summary"],
                "files": files,
            }),
        );
    }
    let mut kept: Vec<serde_json::Value> = features.into_values().collect();
    while !kept.is_empty() {
        let bytes = serde_json::json!({"version": PACK_VERSION, "features": kept})
            .to_string()
            .into_bytes();
        if bytes.len() <= RECORD_CAP {
            return Some(Record::of(bytes));
        }
        kept.pop();
    }
    None
}

/// What a remote delivery carries, and the log the resident memory in it
/// was folded from.
pub(crate) struct RemoteContext {
    /// The pack, when the task has a contract or its resident a memory.
    pub(crate) pack: Option<ContextPack>,
    /// The agent's sealed-handoff generation that memory was folded from
    /// (`spawn_agent_handoff_gen`, 0 when it has sealed none): what the
    /// delivery is fenced on, so a handoff sealed locally in between
    /// leaves the job unqueued instead of carrying a stale memory.
    pub(crate) memory_seq: i64,
}

/// The context a remote delivery of task `task` carries (Phase 2A): its
/// contract's ([`ContextPack::contracted`], from the context store of the
/// host whose workspaces are under `root`, which must hold every record it
/// names) and agent `agent`'s portable memory ([`ResidentMemory::fold`]);
/// none when it has neither. The memory and its packets are kept in the
/// context store, pinned under `task`, when there is one (a store missing
/// keeps nothing from going; said). The generation it was folded from
/// comes back with it, from that one read.
pub(crate) fn remote_context(
    store: &PostgresStore,
    root: &Path,
    agent: &str,
    task: i64,
    held: Option<&HeldContract>,
) -> Result<RemoteContext, String> {
    let sealed = store
        .agent_sealed_handoffs(agent, MEMORY_RECORD_CAP)
        .map_err(|error| format!("agent {agent}'s sealed handoffs: {error}"))?;
    let memory_seq = sealed.latest_seq;
    let folded = ResidentMemory::fold(agent, &sealed.records)?;
    if held.is_none() && folded.is_none() {
        return Ok(RemoteContext {
            pack: None,
            memory_seq,
        });
    }
    let cas = context_store(root);
    let pack = match held {
        Some(held) => ContextPack::contracted_within(
            task,
            held,
            cas.as_ref().map_err(String::clone)?,
            Some(store),
            pack_cap(),
        )?,
        None => ContextPack::default(),
    }
    .with_memory(folded);
    // The whole archive, counted before anything is published: a pack
    // over what a node is sent is refused here, not after a baseline is
    // published and the archive is built.
    pack.within_pack_cap()?;
    // And only now is anything written for it: a decision read back from
    // the log for a pack refused above leaves the store as it was.
    pack.keep_restored(task, cas.as_ref().map_err(String::clone))?;
    match (&cas, pack.memory()) {
        (Ok(cas), Some(memory)) => {
            let kept = keep(cas, task, &memory.bytes, pack.records());
            if let Err(error) = kept {
                eprintln!("integrate: task {task}: its resident's memory is not kept: {error}");
            }
        }
        (Err(error), Some(_)) => {
            eprintln!("integrate: task {task}: its resident's memory is not kept: {error}");
        }
        (_, None) => {}
    }
    Ok(RemoteContext {
        pack: Some(pack),
        memory_seq,
    })
}

/// `memory` and `records` put in `cas`, pinned under task `task`.
fn keep(
    cas: &ContextCas,
    task: i64,
    memory: &[u8],
    records: &BTreeMap<Sha256, Vec<u8>>,
) -> Result<(), String> {
    let mut pinned = vec![cas.put_bytes(memory)?];
    for bytes in records.values() {
        pinned.push(cas.put_bytes(bytes)?);
    }
    cas.pin_task(task, &pinned)
}

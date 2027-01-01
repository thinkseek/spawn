//! Task context pack serializer: local `.spawn/context/` files and deterministic plain ustar archives.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use serde::{Deserialize, Serialize};
use spawn_core::coord::{
    Blocker, Canonical, ContextBundle, FileLockLease, HandoffPacket, Invariant, Outcome,
    RECORD_CAP, RepoPath, Sha256, Text,
};
use spawn_core::id::CommitId;
use spawn_core::node_proto::grant::CONTEXT_PACK_MAX_BYTES;
use spawn_postgres::{ContextRecord, HeldContract, PostgresStore};

use super::reports::{context_store, referenced};
use super::scoped_memory::{SCOPED_MEMORY, ScopedMemory};
use crate::coord_store::cas::ContextCas;

static LEDGER_REPLAY_CACHE: spawn_postgres::MemoryReplayCache =
    spawn_postgres::MemoryReplayCache::new();

pub(crate) const MEMORY_TOKENS: usize = 4096;
pub(crate) const PACK_VERSION: u32 = 1;
pub(crate) const MANIFEST: &str = "manifest.json";
pub(crate) const CONTRACT: &str = "contract.json";
pub(crate) const BUNDLE: &str = "bundle.json";
pub(crate) const MEMORY: &str = "memory.json";
pub(crate) const FEATURE_SLICE: &str = "feature-slice.json";
pub(crate) const EXPERIMENT_LEDGER: &str = "experiment-ledger.json";
pub(crate) const RECORDS: &str = "records";
pub(crate) const BRIEF_FILE: &str = "brief.md";

const USTAR_NAME: usize = 100;
const BLOCK: usize = 512;

pub(crate) fn pack_cap() -> usize {
    usize::try_from(CONTEXT_PACK_MAX_BYTES).unwrap_or(usize::MAX)
}

fn over_cap(bytes: usize, cap: usize) -> String {
    format!("the task's context pack is {bytes} bytes as an archive, over the {cap} a node is sent")
}

fn member_bytes(size: usize) -> usize {
    BLOCK + size.div_ceil(BLOCK) * BLOCK
}

fn manifest_line(name: &str) -> usize {
    name.len() + "\"\":\"sha256:\",".len() + 64
}

struct Budget {
    spent: usize,
    cap: usize,
}

impl Budget {
    const fn within(cap: usize) -> Self {
        Self {
            spent: 5 * BLOCK,
            cap,
        }
    }

    fn left_for(&self, name: &str) -> u64 {
        let fixed = self
            .spent
            .saturating_add(2 * BLOCK - 1)
            .saturating_add(manifest_line(name));
        u64::try_from(self.cap.saturating_sub(fixed))
            .unwrap_or(CONTEXT_PACK_MAX_BYTES)
            .min(CONTEXT_PACK_MAX_BYTES)
    }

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

pub(crate) fn record_entry(digest: &Sha256) -> String {
    let text = digest.to_string();
    format!(
        "{RECORDS}/{}.json",
        text.strip_prefix("sha256:").unwrap_or(&text)
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Record {
    pub(crate) digest: Sha256,
    pub(crate) bytes: Vec<u8>,
}

impl Record {
    pub(crate) fn of(bytes: Vec<u8>) -> Self {
        Self {
            digest: Sha256::of(&bytes),
            bytes,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct ComponentStats {
    pub(crate) projections: usize,
    pub(crate) bytes: usize,
    pub(crate) tokens: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct ProjectionStats {
    pub(crate) components: BTreeMap<String, ComponentStats>,
    pub(crate) exact_repeated_projections: usize,
}

fn projection_stats<'a>(entries: impl IntoIterator<Item = (&'a str, &'a [u8])>) -> ProjectionStats {
    let mut components = BTreeMap::<String, ComponentStats>::new();
    let mut seen = BTreeMap::<Sha256, usize>::new();
    let mut repeated = 0;
    for (name, bytes) in entries {
        let component = if name.starts_with("records/") {
            "records"
        } else {
            name
        };
        let stats = components
            .entry(component.to_string())
            .or_insert(ComponentStats {
                projections: 0,
                bytes: 0,
                tokens: 0,
            });
        stats.projections += 1;
        stats.bytes += bytes.len();
        // Conservative upper bound, matching ResidentMemory's token accounting.
        stats.tokens += bytes.len();
        let digest = Sha256::of(bytes);
        let occurrences = seen.entry(digest).or_insert(0);
        if *occurrences > 0 {
            repeated += 1;
        }
        *occurrences += 1;
    }
    ProjectionStats {
        components,
        exact_repeated_projections: repeated,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ThreadRef {
    pub(crate) session_id: String,
    pub(crate) cursor: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ResidentMemory {
    agent: Text<200>,
    pub(crate) thread_ref: ThreadRef,
    pub(crate) task: i64,
    handoff: Sha256,
    commit: CommitId,
    pub(crate) summary: String,
    pub(crate) blockers: Vec<Blocker>,
    pub(crate) changed_files: Vec<RepoPath>,
    pub(crate) truncated: bool,
}

impl Canonical for ResidentMemory {}

impl ResidentMemory {
    // One token per encoded UTF-8 byte is a conservative upper bound for
    // byte-level BPE, including JSON escapes, separators and the magic line.
    pub(crate) fn fold(
        agent: &str,
        session: &str,
        sealed: &[(Sha256, HandoffPacket)],
        budget: usize,
    ) -> Result<Option<Record>, String> {
        let Some((digest, packet)) = sealed.first() else {
            return Ok(None);
        };
        if packet.digest().map_err(|e| e.to_string())? != *digest {
            return Err(format!(
                "task {} has an invalid handoff digest",
                packet.task
            ));
        }
        let mut delta = Self {
            agent: Text::new(agent).map_err(|e| e.to_string())?,
            thread_ref: ThreadRef {
                session_id: session.into(),
                cursor: 0,
            },
            task: packet.task,
            handoff: *digest,
            commit: packet.commit.clone(),
            summary: String::new(),
            blockers: vec![],
            changed_files: vec![],
            truncated: false,
        };
        let base = delta.encode().map_err(|e| e.to_string())?.len();
        let mut remaining = budget
            .min(RECORD_CAP)
            .checked_sub(base)
            .ok_or("token budget cannot hold thread_ref")?;
        let mut blockers = packet.open.clone();
        if let Outcome::Blocked { on } = &packet.outcome {
            for blocker in on.iter() {
                if !blockers.contains(blocker) {
                    blockers.push(blocker.clone());
                }
            }
        }
        delta.truncated = !fit_prefix(&mut delta.blockers, &blockers, &mut remaining);
        for ch in packet.summary.as_str().chars() {
            let cost = match ch {
                '"' | '\\' | '\n' | '\t' => 2,
                _ => ch.len_utf8(),
            };
            if cost > remaining {
                delta.truncated = true;
                break;
            }
            remaining -= cost;
            delta.summary.push(ch);
        }
        delta.truncated |= !fit_prefix(&mut delta.changed_files, &packet.touched, &mut remaining);
        let bytes = delta.encode().map_err(|e| e.to_string())?;
        Ok(Some(Record::of(bytes)))
    }
}

fn fit_prefix<'a, T: Serialize + Clone + 'a>(
    out: &mut Vec<T>,
    items: impl IntoIterator<Item = &'a T>,
    remaining: &mut usize,
) -> bool {
    for item in items {
        let bytes = serde_json::to_vec(item).expect("canonical record").len()
            + usize::from(!out.is_empty());
        if bytes > *remaining {
            return false;
        }
        *remaining -= bytes;
        out.push(item.clone());
    }
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct ContextPack {
    contract: Option<Record>,
    bundle: Option<Record>,
    memory: Option<Record>,
    scoped_memory: Option<Record>,
    feature_slice: Option<Record>,
    experiment_ledger: Option<Record>,
    records: BTreeMap<Sha256, Vec<u8>>,
    restored: Vec<Sha256>,
}

impl ContextPack {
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

    pub(crate) fn contracted_within(
        task: i64,
        held: &HeldContract,
        cas: &ContextCas,
        store: Option<&PostgresStore>,
        cap: usize,
    ) -> Result<Self, String> {
        held.check(task)?;
        let contract = held.contract.encode().map_err(|e| e.to_string())?;
        let mut budget = Budget::within(cap);
        budget.spend(CONTRACT, contract.len())?;
        budget.spend(&record_entry(&held.digest), contract.len())?;
        let mut records = BTreeMap::from([(held.digest, contract.clone())]);
        for digest in referenced(held) {
            if records.contains_key(&digest) {
                continue;
            }
            let name = record_entry(&digest);
            let bytes = cas
                .get_bounded(&digest, budget.left_for(&name))?
                .ok_or_else(|| absent(task, digest, "contract"))?;
            budget.spend(&name, bytes.len())?;
            records.insert(digest, bytes);
        }
        let bundle = held.contract.context.bundle;
        let named = records
            .get(&bundle)
            .map(Vec::as_slice)
            .map(ContextBundle::decode)
            .transpose()
            .map_err(|e| format!("{bundle}, the bundle its contract names, is no bundle: {e}"))?;
        budget.spend(BUNDLE, records.get(&bundle).map_or(0, Vec::len))?;
        let mut from_log = Vec::new();
        for digest in named.iter().flat_map(bundled) {
            if records.contains_key(&digest) {
                continue;
            }
            let is_decision = named
                .as_ref()
                .is_some_and(|b| b.decisions.contains(&digest));
            let name = record_entry(&digest);
            let (bytes, read_back) = match cas.get_bounded(&digest, budget.left_for(&name))? {
                Some(b) => (b, false),
                None if is_decision => (restored(task, digest, store)?, true),
                None => return Err(absent(task, digest, "bundle")),
            };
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
            bundle: records.get(&bundle).map(|b| Record {
                digest: bundle,
                bytes: b.clone(),
            }),
            memory: None,
            scoped_memory: None,
            feature_slice: None,
            experiment_ledger: None,
            records,
            restored: from_log,
        })
    }

    pub(crate) fn with_memory(mut self, memory: Option<Record>) -> Self {
        self.memory = memory;
        self
    }

    pub(crate) fn with_scoped_memory(mut self, memory: Option<Record>) -> Self {
        self.scoped_memory = memory;
        self
    }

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

    pub(crate) fn with_experiment_ledger_if_fits(
        mut self,
        ledger: Option<Record>,
        cap: usize,
    ) -> (Self, bool) {
        let Some(ledger) = ledger else {
            return (self, true);
        };
        let without = self.experiment_ledger.replace(ledger);
        if self.within(cap).is_ok() {
            return (self, true);
        }
        self.experiment_ledger = without;
        (self, false)
    }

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

    pub(crate) const fn contracted_pack(&self) -> bool {
        self.contract.is_some()
    }

    pub(crate) const fn memory(&self) -> Option<&Record> {
        self.memory.as_ref()
    }

    pub(crate) const fn scoped_memory(&self) -> Option<&Record> {
        self.scoped_memory.as_ref()
    }

    pub(crate) fn projection_stats(&self) -> ProjectionStats {
        projection_stats(
            self.projection_entries()
                .iter()
                .map(|(name, bytes)| (name.as_str(), bytes.as_ref())),
        )
    }

    pub(crate) const fn records(&self) -> &BTreeMap<Sha256, Vec<u8>> {
        &self.records
    }

    pub(crate) fn entries(&self) -> BTreeMap<String, Vec<u8>> {
        self.laid_out()
            .into_iter()
            .map(|(k, v)| (k, v.into_owned()))
            .collect()
    }

    fn projection_entries(&self) -> BTreeMap<String, Cow<'_, [u8]>> {
        let mut entries: BTreeMap<String, Cow<'_, [u8]>> = BTreeMap::new();
        for (name, part) in [
            (CONTRACT, &self.contract),
            (BUNDLE, &self.bundle),
            (MEMORY, &self.memory),
            (SCOPED_MEMORY, &self.scoped_memory),
            (FEATURE_SLICE, &self.feature_slice),
            (EXPERIMENT_LEDGER, &self.experiment_ledger),
        ] {
            if let Some(r) = part {
                entries.insert(name.to_string(), Cow::Borrowed(&r.bytes));
            }
        }
        for (digest, bytes) in &self.records {
            entries.insert(record_entry(digest), Cow::Borrowed(bytes));
        }
        entries
    }

    fn laid_out(&self) -> BTreeMap<String, Cow<'_, [u8]>> {
        let mut entries = self.projection_entries();
        let stats = self.projection_stats();
        let digests: BTreeMap<&str, String> = entries
            .iter()
            .map(|(k, v)| (k.as_str(), Sha256::of(v).to_string()))
            .collect();
        entries.insert(
            MANIFEST.to_string(),
            Cow::Owned(
                serde_json::json!({
                    "version": PACK_VERSION, "digests": digests, "projections": stats,
                })
                .to_string()
                .into_bytes(),
            ),
        );
        entries
    }

    pub(crate) fn archive(&self) -> Result<Vec<u8>, String> {
        self.archive_within(pack_cap())
    }

    pub(crate) fn archive_within(&self, cap: usize) -> Result<Vec<u8>, String> {
        written(&self.laid_out(), cap)
    }

    pub(crate) fn within(&self, cap: usize) -> Result<usize, String> {
        let bytes = archive_bytes(&self.laid_out());
        if bytes > cap {
            return Err(over_cap(bytes, cap));
        }
        Ok(bytes)
    }

    pub(crate) fn within_pack_cap(&self) -> Result<usize, String> {
        self.within(pack_cap())
    }
}

fn archive_with_manifest(mut entries: BTreeMap<String, Vec<u8>>) -> Result<Vec<u8>, String> {
    let stats = projection_stats(
        entries
            .iter()
            .map(|(name, bytes)| (name.as_str(), bytes.as_slice())),
    );
    let digests: BTreeMap<&str, String> = entries
        .iter()
        .map(|(k, v)| (k.as_str(), Sha256::of(v.as_slice()).to_string()))
        .collect();
    entries.insert(
        MANIFEST.to_string(),
        serde_json::json!({
            "version": PACK_VERSION, "digests": digests, "projections": stats,
        })
        .to_string()
        .into_bytes(),
    );
    let borrowed: BTreeMap<String, Cow<'_, [u8]>> = entries
        .iter()
        .map(|(k, v)| (k.clone(), Cow::Borrowed(v.as_slice())))
        .collect();
    written(&borrowed, pack_cap())
}

pub(crate) fn brief_only_archive(brief: &str) -> Result<Vec<u8>, String> {
    archive_with_manifest(BTreeMap::from([(
        BRIEF_FILE.to_string(),
        brief.as_bytes().to_vec(),
    )]))
}

pub(crate) fn pack_archive_with_brief(pack: &ContextPack, brief: &str) -> Result<Vec<u8>, String> {
    let mut entries = pack.entries();
    entries.remove(MANIFEST);
    entries.insert(BRIEF_FILE.to_string(), brief.as_bytes().to_vec());
    archive_with_manifest(entries)
}

fn absent(task: i64, digest: Sha256, by: &str) -> String {
    format!(
        "the context store does not hold {digest}, which its {by} names: write the contract \
         again (`spawn task contract {task} --contract-file <file>`)"
    )
}

fn restored(task: i64, digest: Sha256, store: Option<&PostgresStore>) -> Result<Vec<u8>, String> {
    let store = store.ok_or_else(|| absent(task, digest, "bundle"))?;
    let record = store
        .context_record(&digest)
        .map_err(|e| format!("read the decision {digest}: {e}"))?;
    let ContextRecord::Decision(decision) = record.ok_or_else(|| absent(task, digest, "bundle"))?
    else {
        return Err(format!("{digest}, which its bundle names, is no decision"));
    };
    let bytes = decision.encode().map_err(|e| e.to_string())?;
    let read = Sha256::of(&bytes);
    if read != digest {
        return Err(format!("the decision {digest} reads back as {read}"));
    }
    Ok(bytes)
}

fn bundled(bundle: &ContextBundle) -> impl Iterator<Item = Sha256> + '_ {
    let lists = bundle.invariants.iter().filter_map(|inv| match inv {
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

fn member_name(name: &str) -> Result<&[u8], String> {
    let bytes = name.as_bytes();
    let refused = |why: &str| Err(format!("the pack's member {name:?} {why}"));
    if bytes.is_empty() || bytes.len() > USTAR_NAME {
        return refused("is not 1 to 100 bytes long");
    }
    if !bytes.iter().all(|b| b.is_ascii_graphic() && *b != b'\\') {
        return refused("is not plain ASCII without `\\`");
    }
    if name
        .split('/')
        .any(|p| p.is_empty() || p == "." || p == "..")
    {
        return refused("is not a relative path of plain components");
    }
    Ok(bytes)
}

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
    block[148..156].copy_from_slice(b"        ");
    let sum: u64 = block.iter().map(|b| u64::from(*b)).sum();
    block[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
    Ok(block)
}

fn archive_bytes(entries: &BTreeMap<String, Cow<'_, [u8]>>) -> usize {
    entries
        .values()
        .map(|b| member_bytes(b.len()))
        .sum::<usize>()
        + 2 * BLOCK
}

fn written(entries: &BTreeMap<String, Cow<'_, [u8]>>, cap: usize) -> Result<Vec<u8>, String> {
    let total = archive_bytes(entries);
    if total > cap {
        return Err(over_cap(total, cap));
    }
    let names: Vec<&[u8]> = entries
        .keys()
        .map(|n| member_name(n))
        .collect::<Result<_, _>>()?;
    let mut archive = Vec::with_capacity(total);
    for (name, bytes) in names.into_iter().zip(entries.values()) {
        let size = u64::try_from(bytes.len()).map_err(|e| e.to_string())?;
        archive.extend_from_slice(&header(name, size)?);
        archive.extend_from_slice(bytes);
        let pad = (BLOCK - bytes.len() % BLOCK) % BLOCK;
        archive.resize(archive.len() + pad, 0);
    }
    archive.resize(archive.len() + 2 * BLOCK, 0);
    Ok(archive)
}

#[cfg(test)]
pub(crate) fn ustar(entries: &BTreeMap<String, Vec<u8>>) -> Result<Vec<u8>, String> {
    let borrowed: BTreeMap<String, Cow<'_, [u8]>> = entries
        .iter()
        .map(|(k, v)| (k.clone(), Cow::Borrowed(v.as_slice())))
        .collect();
    written(&borrowed, usize::MAX)
}

#[cfg(test)]
pub(crate) fn unpack(archive: &[u8]) -> Result<BTreeMap<String, Vec<u8>>, String> {
    let mut members = BTreeMap::new();
    let mut at = 0;
    loop {
        let block = archive.get(at..at + BLOCK).ok_or("a truncated archive")?;
        if block.iter().all(|b| *b == 0) {
            let closing = archive
                .get(at + BLOCK..at + 2 * BLOCK)
                .ok_or("one closing block")?;
            if !closing.iter().all(|b| *b == 0) || archive.len() != at + 2 * BLOCK {
                return Err("not two closing zero blocks at the end".to_string());
            }
            return Ok(members);
        }
        let field = |r: std::ops::Range<usize>| -> Result<u64, String> {
            let text = std::str::from_utf8(&block[r]).map_err(|e| e.to_string())?;
            u64::from_str_radix(text.trim_end_matches(['\0', ' ']), 8).map_err(|e| e.to_string())
        };
        let mut blank = [0u8; BLOCK];
        blank.copy_from_slice(block);
        blank[148..156].copy_from_slice(b"        ");
        if field(148..156)? != blank.iter().map(|b| u64::from(*b)).sum::<u64>() {
            return Err(format!("a bad checksum at {at}"));
        }
        if block[257..263] != *b"ustar\0" || block[263..265] != *b"00" || block[156] != b'0' {
            return Err(format!("no plain ustar file at {at}"));
        }
        let len = block[..USTAR_NAME]
            .iter()
            .position(|b| *b == 0)
            .unwrap_or(USTAR_NAME);
        let name = std::str::from_utf8(&block[..len]).map_err(|e| e.to_string())?;
        let size = usize::try_from(field(124..136)?).map_err(|e| e.to_string())?;
        let data = archive
            .get(at + BLOCK..at + BLOCK + size)
            .ok_or("a truncated member")?;
        members.insert(name.to_string(), data.to_vec());
        at += BLOCK + size.div_ceil(BLOCK) * BLOCK;
    }
}

pub(crate) fn feature_slice(registry: &[u8], leases: &BTreeSet<FileLockLease>) -> Option<Record> {
    let parsed: serde_json::Value = serde_json::from_slice(registry).ok()?;
    let covered = |f: &serde_json::Value| {
        f.as_str()
            .and_then(|t| RepoPath::new(t).ok())
            .is_some_and(|p| leases.iter().any(|l| l.path.covers(&p)))
    };
    let mut features: BTreeMap<String, serde_json::Value> = BTreeMap::new();
    for feat in parsed["features"].as_array()? {
        let files = feat["files"].as_array().cloned().unwrap_or_default();
        if !files.iter().any(covered) {
            continue;
        }
        let Some(id) = feat["id"].as_str() else {
            continue;
        };
        features.insert(
            id.to_string(),
            serde_json::json!({
                "id": id,
                "title": feat["title"],
                "kind": feat["kind"],
                "summary": feat["summary"],
                "files": files,
            }),
        );
    }
    let kept: Vec<serde_json::Value> = features.into_values().collect();
    let empty_len =
        serde_json::json!({"version": PACK_VERSION, "features": Vec::<serde_json::Value>::new()})
            .to_string()
            .len();
    let (mut total, mut take) = (empty_len, 0usize);
    for value in &kept {
        let len = serde_json::to_string(value).ok()?.len();
        let next = total
            .saturating_add(len)
            .saturating_add(usize::from(take > 0));
        if next > RECORD_CAP {
            break;
        }
        total = next;
        take += 1;
    }
    if take == 0 {
        return None;
    }
    let bytes = serde_json::json!({"version": PACK_VERSION, "features": kept[..take].to_vec()})
        .to_string()
        .into_bytes();
    Some(Record::of(bytes))
}

pub(crate) struct RemoteContext {
    pub(crate) pack: Option<ContextPack>,
    pub(crate) memory_seq: i64,
}

pub(crate) fn remote_context(
    store: &PostgresStore,
    root: &Path,
    agent: &str,
    session: &str,
    task: i64,
    held: Option<&HeldContract>,
) -> Result<RemoteContext, String> {
    let sealed = store
        .agent_sealed_handoffs(agent, 1)
        .map_err(|e| format!("agent {agent}'s sealed handoffs: {e}"))?;
    let memory_seq = sealed.latest_seq;
    let folded = ResidentMemory::fold(agent, session, &sealed.records, MEMORY_TOKENS)?;
    let mission = match held {
        Some(held) => Some(held.contract.mission),
        None => store
            .task_mission(task)
            .map_err(|e| format!("task {task}'s mission: {e}"))?,
    };
    let scoped = match super::scoped_memory::default_root() {
        Some(root) => ScopedMemory::load(&root, task, mission)?,
        None => ScopedMemory::default(),
    };
    let scoped_record = scoped.record()?;
    let ledger_record = mission.and_then(|mid| {
        let (episodes, _) = store
            .replay_episodes_in_memory(Some(mid), false, &LEDGER_REPLAY_CACHE)
            .ok()?;
        let focus_obj = episodes
            .iter()
            .find(|ep| ep.task_id == task)
            .and_then(|ep| ep.objective);
        let ledger = spawn_core::control::ExperimentLedger::from_episodes(
            mid, focus_obj, task, &episodes, RECORD_CAP,
        )?;
        ledger.to_json_bytes().ok().map(Record::of)
    });
    if held.is_none() && folded.is_none() && scoped_record.is_none() && ledger_record.is_none() {
        return Ok(RemoteContext {
            pack: None,
            memory_seq,
        });
    }
    let cas = context_store(root);
    let pack = match held {
        Some(h) => ContextPack::contracted_within(
            task,
            h,
            cas.as_ref().map_err(String::clone)?,
            Some(store),
            pack_cap(),
        )?,
        None => ContextPack::default(),
    }
    .with_memory(folded)
    .with_scoped_memory(scoped_record);
    let (pack, _) = pack.with_experiment_ledger_if_fits(ledger_record, pack_cap());
    pack.within_pack_cap()?;
    pack.keep_restored(task, cas.as_ref().map_err(String::clone))?;
    match &cas {
        Ok(cas) if pack.memory().is_some() || pack.scoped_memory().is_some() => {
            let mut pinned = Vec::with_capacity(2 + pack.records().len());
            let kept = (|| -> Result<(), String> {
                for memory in [pack.memory(), pack.scoped_memory()].into_iter().flatten() {
                    pinned.push(cas.put_bytes(&memory.bytes)?);
                }
                for bytes in pack.records().values() {
                    pinned.push(cas.put_bytes(bytes)?);
                }
                cas.pin_task(task, &pinned)
            })();
            if let Err(e) = kept {
                eprintln!("integrate: task {task}: its resident memory is not kept: {e}");
            }
        }
        Err(e) if pack.memory().is_some() || pack.scoped_memory().is_some() => {
            eprintln!("integrate: task {task}: its resident memory is not kept: {e}");
        }
        _ => {}
    }
    Ok(RemoteContext {
        pack: Some(pack),
        memory_seq,
    })
}

#[cfg(test)]
#[rustfmt::skip]
mod tests {
    use super::*;
    use spawn_core::coord::{LeaseMode, LeasePath};
    #[test]
    fn feature_slice_is_linear_and_exact_cap() {
        let lease = BTreeSet::from([FileLockLease { path: LeasePath::Dir(RepoPath::new("crates").unwrap()), mode: LeaseMode::Exclusive }]);
        let feature = |i: usize| serde_json::json!({"id": format!("cap-{i:05}"), "title": "t", "kind": "capability", "summary": "s".repeat(160), "files": ["crates/a.rs"]});
        let registry = serde_json::json!({"schema_version": 1, "features": (0..4000).map(feature).collect::<Vec<_>>()}).to_string();
        let start = std::time::Instant::now(); let record = feature_slice(registry.as_bytes(), &lease).expect("fits");
        let parsed: serde_json::Value = serde_json::from_slice(&record.bytes).unwrap(); let got = parsed["features"].as_array().unwrap().len();
        let mut over = parsed.clone(); over["features"].as_array_mut().unwrap().push(feature(got));
        assert!(start.elapsed() < std::time::Duration::from_secs(2) && record.bytes.len() <= RECORD_CAP);
        assert!(got > 0 && got < 4000 && serde_json::to_string(&over).unwrap().len() > RECORD_CAP);
    }
    #[test]
    fn experiment_ledger_fits_and_unpacks_within_cap() {
        let rec = Record::of(br#"{"schema":"spawn.experiment-ledger.v1","mission_id":1,"entries":[]}"#.to_vec());
        let (pack, ok) = ContextPack::default().with_experiment_ledger_if_fits(Some(rec.clone()), pack_cap());
        assert!(ok);
        let arch = pack.archive().expect("archive");
        let files = unpack(&arch).expect("unpack");
        assert_eq!(files.get(EXPERIMENT_LEDGER).map(Vec::as_slice), Some(rec.bytes.as_slice()));
        let (_, tight) = ContextPack::default().with_experiment_ledger_if_fits(Some(rec), 128);
        assert!(!tight);
    }
}

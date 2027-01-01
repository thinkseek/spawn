//! `spawn backup restore-drill`: restore and verify transcripts, mission repos, controllers, and sync notes.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::time::{Duration, Instant, SystemTime};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::{
    BundleRecord, Key, Settings, bundle_compression, bundle_records, decompress_bundle,
    decrypt_with, elapsed_ms, get_object_to_file, header_value, heads_of, hex, object_key,
    random_hex, reading_key, record_key, run_ok, same_key, sha256_file,
};
use crate::Flags;
use crate::commit_now::CommitNow;
use crate::config::{env_value, open_store};

mod controllers;
mod sync;

const DEFAULT_PARENT: &str = "/data/tmp";
const DRILL_PREFIX: &str = "spawn-restore-drill-";
const NAMED: usize = 20;
const FLOOR_MB: u64 = 40_960;
const TRANSCRIPTS: &str = "transcripts";
const MISSIONS: &str = "missions";
const REASON_CHARS: usize = 500;
/// Pause between the first `fsck` failure and the single retry, giving memory
/// pressure or a racing background git process time to settle.
const FSCK_RETRY_DELAY: Duration = Duration::from_secs(2);
/// Bound the pack/cgroup diagnostic snapshot attached to an fsck failure.
const DIAG_MAX_CHARS: usize = 4000;
/// Bound the whole error returned for a failed fsck, retry included.
const FSCK_ERROR_MAX_CHARS: usize = 9000;

pub(super) fn restore_drill(flags: &Flags) -> Result<i32, String> {
    let Some((only, resources)) = resources_of(flags) else {
        return Ok(2);
    };
    let settings = match Settings::from_env(flags) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("spawn backup restore-drill: {e}");
            return Ok(super::config_exit_code(&e));
        }
    };
    let parent = match parent_of(flags, &settings) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("spawn backup restore-drill: {e}");
            return Ok(2);
        }
    };
    if only == Only::Controllers {
        let live = env_value("SPAWN_LIVE").map_or_else(
            || super::home().join(".local/share/spawn-rsi"),
            PathBuf::from,
        );
        return controllers::drill(&open_store()?, &settings, &parent, &live);
    }
    let started = Instant::now();
    let store = open_store()?;
    let now_ms = store.now_ms().map_err(|e| e.to_string())?;
    let records = bundle_records(&store, &settings.prefix, now_ms)?;
    let chain = match chain_of(&records) {
        Ok(c) => c,
        Err(Chain::None) => {
            eprintln!("spawn backup restore-drill: no backup.bundled record with a stored key");
            return Ok(2);
        }
        Err(Chain::Broken(reason)) => {
            return Ok(unrestorable(&store, &records, &reason, started, resources));
        }
    };
    let newest = chain[chain.len() - 1];
    if let Some(last) = records.last()
        && last.event_id != newest.event_id
    {
        println!(
            "restore-drill: the newest bundle record ({}) stored nothing; drilling the newest stored one ({})",
            last.event_id, newest.event_id
        );
    }
    let seal = match chain_key(&chain) {
        Ok(name) => match reading_key(&name, "the bundle chain") {
            Ok(s) => s,
            Err(reason) => {
                if super::is_credential_error(&reason) {
                    eprintln!("spawn backup restore-drill: {reason}");
                    return Ok(crate::config::CREDENTIAL_EXIT_CODE);
                }
                return Ok(fail_both(&store, &records, &reason, started, 2, resources));
            }
        },
        Err(ChainKey::Refused(reason)) => {
            return Ok(fail_both(&store, &records, &reason, started, 2, resources));
        }
        Err(ChainKey::Crossed(reason)) => {
            return Ok(unrestorable(&store, &records, &reason, started, resources));
        }
    };
    if let Some(refusal) = refused_before_fetch(only, &chain, &parent) {
        eprintln!("spawn backup restore-drill: {refusal}");
        return Ok(2);
    }
    let mut drill = DrillDir::create(&parent)?;
    if matches!(only, Only::Transcripts | Only::Sync) {
        drill.plain_only();
    }
    let result = run(&store, &settings, &chain, &seal, drill.path(), only);
    let (mut code, mut outcomes) = verdicts(result, resources);
    let removed = if flags.switch("keep") {
        println!("restore-drill: kept {}", drill.path().display());
        drill.keep();
        Ok(())
    } else {
        drill.remove()
    };
    if let Err(e) = removed {
        if !matches!(only, Only::Transcripts | Only::Sync) {
            return Err(e);
        }
        code = folder_left(&e, code, &mut outcomes);
    }
    let key = bundle_key(newest);
    let verdict = Verdict {
        key: &key,
        event_id: newest.event_id,
        duration_ms: elapsed_ms(started),
    };
    Ok(record_verdicts(&store, &verdict, &outcomes).unwrap_or(code))
}

fn refused_before_fetch(only: Only, chain: &[&BundleRecord], parent: &Path) -> Option<String> {
    if only == Only::Sync
        && let Some(notes) = sync::named_dir(chain[chain.len() - 1])
        && let Ok(notes) = notes.canonicalize()
        && parent.starts_with(&notes)
    {
        return Some(format!(
            "--into {} is under the notes folder ({}): a drill restores into scratch, never there",
            parent.display(),
            notes.display()
        ));
    }
    let needed = match only {
        Only::Transcripts => transcripts_bytes(chain),
        Only::Sync => sync::bytes(chain),
        Only::Both | Only::Missions | Only::Controllers => return None,
    };
    above_floor(needed, parent).err()
}

fn folder_left(error: &str, code: i32, outcomes: &mut [(&'static str, Outcome)]) -> i32 {
    println!("restore-drill: FAILED: {error}");
    for (_, outcome) in outcomes.iter_mut() {
        if matches!(outcome, Outcome::Passed) {
            *outcome = Outcome::Unrestorable(error.to_string());
        }
    }
    code.max(1)
}

fn resources_of(flags: &Flags) -> Option<(Only, &'static [&'static str])> {
    let only = match only_of(flags.get("only").as_deref()) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("spawn backup restore-drill: {e}");
            return None;
        }
    };
    let (msg, resources): (Option<&str>, &'static [&'static str]) = match only {
        Only::Both => (None, &[TRANSCRIPTS, MISSIONS]),
        Only::Controllers => (None, &[]),
        Only::Missions => (
            Some(
                "restore-drill: --only missions: the mission repositories alone; no transcript unpacked or restored",
            ),
            &[MISSIONS],
        ),
        Only::Transcripts => (
            Some(
                "restore-drill: --only transcripts: the transcript archive alone, judged by the newest record; no repository bundle unpacked, nothing live read",
            ),
            &[TRANSCRIPTS],
        ),
        Only::Sync => (
            Some(
                "restore-drill: --only sync: the fleet's notes folder alone, restored from the bundle chain into the drill's own folder and compared read only with the folder its record names; no transcript or repository bundle unpacked",
            ),
            &[sync::SYNC],
        ),
    };
    if let Some(m) = msg {
        println!("{m}");
    }
    Some((only, resources))
}

pub(super) fn transcripts_bytes(chain: &[&BundleRecord]) -> u64 {
    let fetched = chain.iter().fold(0u64, |sum, link| {
        sum.saturating_add(link.record["stored_bytes"].as_u64().unwrap_or(0))
            .saturating_add(link.record["transcripts"]["bytes"].as_u64().unwrap_or(0))
    });
    let restored = chain.last().map_or(0, |newest| {
        newest.record["transcripts"]["sizes"]
            .as_object()
            .into_iter()
            .flatten()
            .fold(0u64, |sum, (_, s)| {
                sum.saturating_add(s.as_u64().unwrap_or(0))
            })
    });
    fetched.saturating_add(restored)
}

pub(super) fn floor_refusal(
    needed: u64,
    free: u64,
    floor_mb: u64,
    parent: &Path,
) -> Result<(), String> {
    let floor = floor_mb.saturating_mul(1024 * 1024);
    if free.saturating_sub(needed) >= floor && free >= needed {
        return Ok(());
    }
    Err(format!(
        "refused: the chain's ciphertext and slices and the newest record's files are {needed} bytes, and {} has {free} bytes free: that would leave it under the floor of {floor_mb} MB (SPAWN_BACKUP_DRILL_FLOOR_MB); nothing fetched",
        parent.display()
    ))
}

fn above_floor(needed: u64, parent: &Path) -> Result<(), String> {
    let floor_mb = match env_value("SPAWN_BACKUP_DRILL_FLOOR_MB") {
        None => FLOOR_MB,
        Some(v) => v.trim().parse::<u64>().map_err(|_| {
            "refused: SPAWN_BACKUP_DRILL_FLOOR_MB, the floor, is not a whole number of MB"
                .to_string()
        })?,
    };
    let free = crate::disk::free_bytes(parent)
        .map_err(|e| format!("refused: the floor cannot be checked: {e}"))?;
    floor_refusal(needed, free, floor_mb, parent)
}

fn verdicts(
    result: Result<Report, String>,
    resources: &[&'static str],
) -> (i32, Vec<(&'static str, Outcome)>) {
    match result {
        Ok(report) => (
            said(&report),
            outcomes(&report)
                .into_iter()
                .filter(|(r, _)| resources.contains(r))
                .collect(),
        ),
        Err(e) => {
            let reason = format!("the backup cannot be restored: {e}");
            println!("restore-drill: FAILED: {reason}");
            (1, unrestorable_all(resources, &reason))
        }
    }
}

fn unrestorable_all(resources: &[&'static str], reason: &str) -> Vec<(&'static str, Outcome)> {
    resources
        .iter()
        .map(|r| (*r, Outcome::Unrestorable(reason.to_string())))
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Only {
    Both,
    Missions,
    Transcripts,
    Controllers,
    Sync,
}

pub(super) fn only_of(value: Option<&str>) -> Result<Only, String> {
    match value {
        None => Ok(Only::Both),
        Some(MISSIONS) => Ok(Only::Missions),
        Some(TRANSCRIPTS) => Ok(Only::Transcripts),
        Some(controllers::CONTROLLERS) => Ok(Only::Controllers),
        Some(sync::SYNC) => Ok(Only::Sync),
        Some(_) => Err("--only takes missions, controllers, transcripts or sync (the mission repositories, the live controllers, the transcript archive, the fleet's notes folder)".into()),
    }
}

#[derive(Debug, Clone)]
enum Outcome {
    Passed,
    Mismatched(usize, String),
    Unrestorable(String),
}

struct Verdict<'a> {
    key: &'a str,
    event_id: i64,
    duration_ms: i64,
}

fn unrestorable(
    store: &spawn_postgres::PostgresStore,
    records: &[BundleRecord],
    reason: &str,
    started: Instant,
    resources: &[&'static str],
) -> i32 {
    fail_both(
        store,
        records,
        &format!("the backup cannot be restored: {reason}"),
        started,
        1,
        resources,
    )
}

fn fail_both(
    store: &spawn_postgres::PostgresStore,
    records: &[BundleRecord],
    reason: &str,
    started: Instant,
    code: i32,
    resources: &[&'static str],
) -> i32 {
    println!("restore-drill: FAILED: {reason}");
    let (key, event_id) = records
        .iter()
        .rev()
        .find(|r| stored(r))
        .map_or((String::new(), 0), |r| (bundle_key(r), r.event_id));
    let verdict = Verdict {
        key: &key,
        event_id,
        duration_ms: elapsed_ms(started),
    };
    record_verdicts(store, &verdict, &unrestorable_all(resources, reason)).unwrap_or(code)
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum ChainKey {
    Refused(String),
    Crossed(String),
}

pub(super) fn chain_key(chain: &[&BundleRecord]) -> Result<String, ChainKey> {
    let names = chain
        .iter()
        .map(|l| record_key("backup.bundled", l.event_id, &l.record))
        .collect::<Result<Vec<String>, String>>()
        .map_err(ChainKey::Refused)?;
    let (Some(newest), Some(last)) = (names.last(), chain.last()) else {
        return Err(ChainKey::Crossed("the chain has no link".to_string()));
    };
    match chain.iter().zip(&names).find(|(_, n)| *n != newest) {
        None => Ok(newest.clone()),
        Some((link, name)) => Err(ChainKey::Crossed(format!(
            "the chain crosses keys: bundle {} is sealed with {name}, the newest ({}) with {newest}",
            link.event_id, last.event_id
        ))),
    }
}

fn said(report: &Report) -> i32 {
    for line in &report.lines {
        println!("{line}");
    }
    let mismatches: Vec<&String> = report
        .transcripts
        .iter()
        .chain(&report.missions)
        .chain(&report.sync)
        .collect();
    for line in mismatches.iter().take(NAMED) {
        eprintln!("restore-drill: mismatch: {line}");
    }
    if mismatches.len() > NAMED {
        eprintln!(
            "restore-drill: and {} more mismatches",
            mismatches.len() - NAMED
        );
    }
    for line in report.unknown.iter().take(NAMED) {
        eprintln!("restore-drill: unknown commit: {line}");
    }
    if report.unknown.len() > NAMED {
        eprintln!(
            "restore-drill: and {} more unknown commits",
            report.unknown.len() - NAMED
        );
    }
    if mismatches.is_empty() && report.unknown.is_empty() {
        println!(
            "restore-drill: passed: bundle {} (event {}) restored and matches {}",
            report.key, report.event_id, report.against
        );
        0
    } else {
        println!(
            "restore-drill: FAILED: {} older than bundle {} (event {})",
            counted(mismatches.len(), report.unknown.len()),
            report.key,
            report.event_id
        );
        1
    }
}

fn counted(mismatches: usize, unknown: usize) -> String {
    if unknown == 0 {
        format!("{mismatches} mismatch(es)")
    } else {
        format!("{mismatches} mismatch(es) and {unknown} unknown commit(s)")
    }
}

fn outcomes(report: &Report) -> [(&'static str, Outcome); 3] {
    [
        (
            sync::SYNC,
            outcome(sync::SYNC, &report.sync, &[], &report.key),
        ),
        (
            TRANSCRIPTS,
            outcome(TRANSCRIPTS, &report.transcripts, &[], &report.key),
        ),
        (
            MISSIONS,
            outcome(MISSIONS, &report.missions, &report.unknown, &report.key),
        ),
    ]
}

fn outcome(resource: &str, mismatches: &[String], unknown: &[String], key: &str) -> Outcome {
    match mismatches.first().or_else(|| unknown.first()) {
        None => Outcome::Passed,
        Some(first) => Outcome::Mismatched(
            mismatches.len() + unknown.len(),
            format!(
                "{resource}: {} older than bundle {key}; the first: {first}",
                counted(mismatches.len(), unknown.len())
            ),
        ),
    }
}

fn record_verdicts(
    store: &spawn_postgres::PostgresStore,
    verdict: &Verdict<'_>,
    outcomes: &[(&str, Outcome)],
) -> Option<i32> {
    let mut refused = None;
    for (resource, outcome) in outcomes {
        let (ok, reason, mismatches) = match outcome {
            Outcome::Passed => (true, "", 0),
            Outcome::Mismatched(count, r) => (false, r.as_str(), *count),
            Outcome::Unrestorable(r) => (false, r.as_str(), 0),
        };
        let record = json!({
            "type": format!("backup.drilled.{resource}"), "ok": ok,
            "reason": reason.chars().take(REASON_CHARS).collect::<String>(),
            "bundle": verdict.key, "bundle_event_id": verdict.event_id,
            "mismatches": mismatches, "duration_ms": verdict.duration_ms,
        });
        if let Err(e) = store.backup_record(&record) {
            eprintln!(
                "spawn backup restore-drill: backup.drilled.{resource} was not recorded: {e}"
            );
            refused = Some(2);
        }
    }
    refused
}

fn parent_of(flags: &Flags, settings: &Settings) -> Result<PathBuf, String> {
    let parent = flags
        .get("into")
        .map_or_else(|| PathBuf::from(DEFAULT_PARENT), PathBuf::from);
    let guards: Vec<(&str, PathBuf)> = [
        ("$HOME", env_value("HOME").map(PathBuf::from)),
        ("$SPAWN_LIVE", env_value("SPAWN_LIVE").map(PathBuf::from)),
        ("the workspace root", Some(settings.root.clone())),
    ]
    .into_iter()
    .filter_map(|(n, p)| Some((n, p?)))
    .collect();
    drill_parent(&parent, &guards)
}

pub(super) fn drill_parent(parent: &Path, guards: &[(&str, PathBuf)]) -> Result<PathBuf, String> {
    if !parent.is_absolute() {
        return Err(format!(
            "--into {} is not an absolute path",
            parent.display()
        ));
    }
    let resolved = parent
        .canonicalize()
        .map_err(|e| format!("--into {}: {e}", parent.display()))?;
    if !resolved.is_dir() {
        return Err(format!("--into {} is not a directory", parent.display()));
    }
    for (name, guard) in guards {
        if let Ok(guard) = guard.canonicalize()
            && resolved.starts_with(&guard)
        {
            return Err(format!(
                "--into {} is under {name} ({}): a drill restores into scratch, never there",
                parent.display(),
                guard.display()
            ));
        }
    }
    Ok(resolved)
}

pub(super) struct DrillDir {
    path: PathBuf,
    parent: PathBuf,
    #[cfg(unix)]
    identity: (u64, u64),
    plain: bool,
    done: bool,
}

impl DrillDir {
    pub(super) fn create(parent: &Path) -> Result<Self, String> {
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        for _ in 0..10 {
            let path = parent.join(format!(
                "{DRILL_PREFIX}{}-{}",
                std::process::id(),
                random_hex(6)?
            ));
            match builder.create(&path) {
                Ok(()) => {
                    let meta = fs::symlink_metadata(&path)
                        .map_err(|e| format!("{}: {e}", path.display()))?;
                    #[cfg(unix)]
                    let identity = {
                        use std::os::unix::fs::MetadataExt;
                        (meta.dev(), meta.ino())
                    };
                    #[cfg(not(unix))]
                    let _ = meta;
                    return Ok(Self {
                        path,
                        parent: parent.to_path_buf(),
                        #[cfg(unix)]
                        identity,
                        plain: false,
                        done: false,
                    });
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(format!("{}: {e}", path.display())),
            }
        }
        Err(format!(
            "cannot make a scratch directory in {}",
            parent.display()
        ))
    }

    pub(super) fn path(&self) -> &Path {
        &self.path
    }
    pub(super) fn plain_only(&mut self) {
        self.plain = true;
    }
    fn keep(mut self) {
        self.done = true;
    }

    pub(super) fn remove(mut self) -> Result<(), String> {
        self.done = true;
        let named = self
            .path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with(DRILL_PREFIX));
        let meta = fs::symlink_metadata(&self.path)
            .map_err(|e| format!("{}: {e}", self.path.display()))?;
        #[cfg(unix)]
        let same = {
            use std::os::unix::fs::MetadataExt;
            (meta.dev(), meta.ino()) == self.identity
        };
        #[cfg(not(unix))]
        let same = true;
        if !named || self.path.parent() != Some(self.parent.as_path()) || !meta.is_dir() || !same {
            return Err(format!(
                "{} is not the scratch directory this drill made: left as it is",
                self.path.display()
            ));
        }
        if self.plain {
            plain_tree(&self.path)
                .map_err(|e| format!("{e}: the drill folder is left as it is"))?;
        }
        fs::remove_dir_all(&self.path).map_err(|e| format!("{}: {e}", self.path.display()))
    }
}

impl Drop for DrillDir {
    fn drop(&mut self) {
        if !self.done {
            let left = Self {
                path: self.path.clone(),
                parent: self.parent.clone(),
                #[cfg(unix)]
                identity: self.identity,
                plain: self.plain,
                done: false,
            };
            self.done = true;
            if let Err(e) = left.remove() {
                eprintln!("restore-drill: {e}");
            }
        }
    }
}

pub(super) fn plain_tree(root: &Path) -> Result<(), String> {
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir).map_err(|e| format!("{}: {e}", dir.display()))? {
            let entry = entry.map_err(|e| format!("{}: {e}", dir.display()))?;
            let path = entry.path();
            let kind = entry
                .file_type()
                .map_err(|e| format!("{}: {e}", path.display()))?;
            if kind.is_dir() {
                stack.push(path);
            } else if !kind.is_file() {
                let what = if kind.is_symlink() {
                    "a symlink"
                } else {
                    "neither a directory nor a regular file"
                };
                return Err(format!("{} is {what}", path.display()));
            }
        }
    }
    Ok(())
}

fn stored(record: &BundleRecord) -> bool {
    record.record["keys"]
        .as_array()
        .is_some_and(|k| !k.is_empty())
}

fn bundle_key(record: &BundleRecord) -> String {
    record.record["keys"][0]
        .as_str()
        .unwrap_or_default()
        .to_string()
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Chain {
    None,
    Broken(String),
}

pub(super) fn chain_of(records: &[BundleRecord]) -> Result<Vec<&BundleRecord>, Chain> {
    let Some(newest) = records.iter().rev().find(|r| stored(r)) else {
        return Err(Chain::None);
    };
    let by_id: BTreeMap<i64, &BundleRecord> = records.iter().map(|r| (r.event_id, r)).collect();
    let (mut chain, mut at) = (vec![newest], newest);
    while at.record["kind"].as_str() != Some("full") {
        let Some(base) = at.record["base_event_id"].as_i64() else {
            return Err(Chain::Broken(format!(
                "the increment {} names no base",
                at.event_id
            )));
        };
        let Some(next) = by_id.get(&base) else {
            return Err(Chain::Broken(format!(
                "the increment {} has its base {base}, which no record of this prefix is",
                at.event_id
            )));
        };
        if !stored(next) {
            return Err(Chain::Broken(format!(
                "the increment {} has its base {base}, which stored nothing (skipped: {})",
                at.event_id, next.record["skipped"]
            )));
        }
        if chain.len() > records.len() {
            return Err(Chain::Broken("the bases go round in a circle".to_string()));
        }
        chain.push(next);
        at = next;
    }
    chain.reverse();
    Ok(chain)
}

#[derive(Default)]
struct Report {
    key: String,
    event_id: i64,
    lines: Vec<String>,
    transcripts: Vec<String>,
    missions: Vec<String>,
    unknown: Vec<String>,
    sync: Vec<String>,
    against: &'static str,
}

fn run(
    store: &spawn_postgres::PostgresStore,
    settings: &Settings,
    chain: &[&BundleRecord],
    seal: &Key,
    drill: &Path,
    only: Only,
) -> Result<Report, String> {
    let newest = chain[chain.len() - 1];
    if only == Only::Sync
        && let Some(why) = sync::no_part(newest)
    {
        return Err(why);
    }
    let mut unpacked = Vec::new();
    for (i, record) in chain.iter().enumerate() {
        let here = drill.join(format!("bundle-{i}"));
        fs::create_dir(&here).map_err(|e| format!("{}: {e}", here.display()))?;
        let manifest = match only {
            Only::Both | Only::Controllers => fetch_bundle(settings, record, seal, &here)?,
            Only::Missions => fetch_members(settings, record, seal, &here, missions_members)?,
            Only::Transcripts => fetch_members(settings, record, seal, &here, transcripts_members)?,
            Only::Sync => fetch_members(settings, record, seal, &here, sync::members)?,
        };
        unpacked.push((here.join("unpacked"), manifest));
    }
    let chain_text = chain
        .iter()
        .map(|r| {
            format!(
                "{} {}",
                r.record["kind"].as_str().unwrap_or("?"),
                r.event_id
            )
        })
        .collect::<Vec<_>>()
        .join(", ");
    let mut report = Report {
        key: bundle_key(newest),
        event_id: newest.event_id,
        against: "live",
        ..Report::default()
    };

    match only {
        Only::Transcripts => {
            report.lines.push(format!(
                "restore-drill: chain {chain_text}: {} bundle(s) fetched, decrypted in a pipe, sha256 as recorded; manifest.json and transcripts/* alone unpacked",
                chain.len()
            ));
            let restored = drill.join("transcripts");
            fs::create_dir(&restored).map_err(|e| format!("{}: {e}", restored.display()))?;
            restore_transcripts(&unpacked, &restored)?;
            let (judged, found) = judge_alone(&restored, &newest.record["transcripts"])?;
            report.lines.extend(judged);
            plain_tree(drill)?;
            report.transcripts = found;
            report.against = "the newest record";
        }
        Only::Sync => {
            report.lines.push(format!(
                "restore-drill: chain {chain_text}: {} bundle(s) fetched, decrypted in a pipe, sha256 as recorded; manifest.json, sync/manifest.json and sync/files/* alone unpacked",
                chain.len()
            ));
            let restored_dir = drill.join(sync::SYNC);
            fs::create_dir(&restored_dir)
                .map_err(|e| format!("{}: {e}", restored_dir.display()))?;
            let restored = sync::restore(chain, &unpacked, &restored_dir)?;
            report.lines.push(restored.line());
            plain_tree(drill)?;
            let live = sync::named_dir(newest).ok_or("the newest record names no notes folder")?;
            let start_ms = unpacked[unpacked.len() - 1].1["created_at_ms"]
                .as_i64()
                .unwrap_or(newest.at_ms);
            let compared = sync::compare(&restored, &live, start_ms);
            report.lines.push(compared.line(&live));
            report.sync = compared.mismatches;
        }
        Only::Missions => {
            report.lines.push(format!(
                "restore-drill: chain {chain_text}: {} bundle(s) fetched, decrypted in a pipe, sha256 as recorded; manifest.json and repos/* alone unpacked",
                chain.len()
            ));
            let found = Found {
                lines: &mut report.lines,
                mismatches: &mut report.missions,
                unknown: &mut report.unknown,
            };
            restore_repos(store, &settings.root, newest, &unpacked, drill, found)?;
        }
        Only::Both | Only::Controllers => {
            report.lines.push(format!(
                "restore-drill: chain {chain_text}: {} bundle(s) fetched, sha256 as recorded, decrypted",
                chain.len()
            ));
            let restored = drill.join("transcripts");
            fs::create_dir(&restored).map_err(|e| format!("{}: {e}", restored.display()))?;
            restore_transcripts(&unpacked, &restored)?;
            for (path, size) in newest.record["transcripts"]["sizes"]
                .as_object()
                .into_iter()
                .flatten()
            {
                let want = size.as_u64().unwrap_or(0);
                match fs::metadata(restored.join(path)) {
                    Ok(meta) if meta.len() == want => {}
                    Ok(meta) => report.transcripts.push(format!(
                        "transcripts/{path}: the chain restores {} bytes; the newest record says {want}",
                        meta.len()
                    )),
                    Err(_) => report.transcripts.push(format!(
                        "transcripts/{path}: the newest record names it ({want} bytes); the chain restores none"
                    )),
                }
            }
            let (record_line, against_record) =
                judge_by_record(&restored, &newest.record["transcripts"])?;
            report.lines.push(record_line);
            report.transcripts.extend(against_record);
            let live = settings.root.join(".transcripts");
            let transcripts = compare_transcripts(
                &restored,
                &live,
                newest.at_ms,
                settings.transcript_days.saturating_mul(86_400_000),
            )?;
            report.lines.push(transcripts.line(&live));
            report.transcripts.extend(transcripts.mismatches);
            let found = Found {
                lines: &mut report.lines,
                mismatches: &mut report.missions,
                unknown: &mut report.unknown,
            };
            restore_repos(store, &settings.root, newest, &unpacked, drill, found)?;
        }
    }
    Ok(report)
}

fn parse_heads(value: &Value) -> BTreeMap<String, String> {
    value
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(n, c)| Some((n.clone(), c.as_str()?.to_string())))
        .collect()
}

/// True when the live source repo is gone and no non-dropped mission still
/// references it: the bundle merely archives a dropped mission.
fn archived_dropped_source(source: &str, missions: &Value) -> bool {
    !Path::new(source).exists()
        && !missions.as_array().into_iter().flatten().any(|mission| {
            mission["state"].as_str() != Some("dropped")
                && mission["sources"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .any(|s| s.as_str() == Some(source))
        })
}

fn skip_archived_dropped(
    store: &spawn_postgres::PostgresStore,
    source: &str,
    mirror: &Path,
    lines: &mut Vec<String>,
    mismatches: &mut Vec<String>,
) -> bool {
    if Path::new(source).exists()
        || !store
            .mission_board(i64::MAX)
            .is_ok_and(|board| archived_dropped_source(source, &board["missions"]))
    {
        return false;
    }
    if let Err(e) = run_fsck(mirror) {
        let e = cap_chars(&e, 2000);
        lines.push(format!(
            "restore-drill: missions {source}: archived dropped mission mirror is not fsck-clean: {e}"
        ));
        mismatches.push(format!(
            "{source}: archived dropped mission mirror is not fsck-clean: {e}"
        ));
        return true;
    }
    lines.push(format!(
        "restore-drill: missions {source}: archived dropped mission (clean fsck, skipped live ref comparison)"
    ));
    true
}

fn restore_repos(
    store: &spawn_postgres::PostgresStore,
    root: &Path,
    newest: &BundleRecord,
    unpacked: &[(PathBuf, Value)],
    drill: &Path,
    found: Found<'_>,
) -> Result<(), String> {
    let Found {
        lines,
        mismatches,
        unknown,
    } = found;
    let repos = drill.join("repos");
    fs::create_dir(&repos).map_err(|e| format!("{}: {e}", repos.display()))?;
    for (index, repo) in newest.record["repos"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
    {
        let Some(source) = repo["source"].as_str() else {
            continue;
        };
        let heads = parse_heads(&repo["heads"]);
        let mirror = repos.join(format!("repo-{index}.git"));
        let restored = match restore_repo_with_note(source, unpacked, &heads, &mirror) {
            Ok(note) => note,
            Err(e) => {
                lines.push(format!(
                    "restore-drill: missions {source}: not restored: {e}"
                ));
                mismatches.push(format!("{source}: not restored: {e}"));
                continue;
            }
        };
        if let Some(note) = restored {
            lines.push(format!("restore-drill: missions {source}: {note}"));
        }
        if skip_archived_dropped(store, source, &mirror, lines, mismatches) {
            continue;
        }
        let live_read = super::recoverable::prepare_source_for_bundle(store, root, source)
            .and_then(|prepared| {
                let live_heads = heads_of(prepared.git_dir())?;
                Ok((prepared, live_heads))
            });
        let (prepared, live_heads) = match live_read {
            Ok(pair) => pair,
            Err(e) => {
                lines.push(format!(
                    "restore-drill: missions {source}: {} refs restored; live cannot be read: {e}",
                    heads.len()
                ));
                mismatches.push(format!("{source}: live cannot be read: {e}"));
                continue;
            }
        };
        let live_git_dir = prepared.git_dir();
        let refs = match compare_refs(
            &heads,
            &live_heads,
            |c| {
                crate::commit_now::commit_now(store, Path::new(source), c)
                    .map_err(|e| e.to_string())
            },
            |old, new| descends(live_git_dir, old, new),
        ) {
            Ok(r) => r,
            Err(e) => {
                lines.push(format!(
                    "restore-drill: missions {source}: {} refs restored; the commit map cannot be read: {e}",
                    heads.len()
                ));
                mismatches.push(format!("{source}: the commit map cannot be read: {e}"));
                continue;
            }
        };
        lines.push(refs.line(source));
        lines.extend(
            refs.dropped
                .iter()
                .map(|d| format!("restore-drill: missions {source}: {d}")),
        );
        mismatches.extend(refs.mismatches.iter().map(|m| format!("{source}: {m}")));
        unknown.extend(refs.unknown.iter().map(|h| format!("{source}: {h}")));
    }
    for source in newest.record["missing"].as_array().into_iter().flatten() {
        mismatches.push(format!(
            "{}: the bundle could not read it, so it holds none of it",
            source.as_str().unwrap_or("?")
        ));
    }
    Ok(())
}

#[derive(Debug, Clone, Default)]
pub(super) struct Bundle {
    pub(super) key: String,
    pub(super) event_id: i64,
}

pub(super) type Mirrors = BTreeMap<String, Result<PathBuf, String>>;

pub(super) fn restore_sources(
    store: &spawn_postgres::PostgresStore,
    settings: &Settings,
    sources: &BTreeSet<String>,
    drill: &Path,
) -> Result<(Bundle, Mirrors), (Bundle, String)> {
    let now_ms = store
        .now_ms()
        .map_err(|e| (Bundle::default(), e.to_string()))?;
    let records =
        bundle_records(store, &settings.prefix, now_ms).map_err(|e| (Bundle::default(), e))?;
    let bundle = records
        .iter()
        .rev()
        .find(|r| stored(r))
        .map_or_else(Bundle::default, |r| Bundle {
            key: bundle_key(r),
            event_id: r.event_id,
        });
    let fail = |reason: String| (bundle.clone(), reason);
    let chain = match chain_of(&records) {
        Ok(c) => c,
        Err(Chain::None) => return Err(fail("no backup.bundled record with a stored key".into())),
        Err(Chain::Broken(r)) => return Err(fail(r)),
    };
    let seal = match chain_key(&chain) {
        Ok(name) => reading_key(&name, "the bundle chain").map_err(fail)?,
        Err(ChainKey::Refused(r) | ChainKey::Crossed(r)) => return Err(fail(r)),
    };
    let mut unpacked = Vec::new();
    for (i, record) in chain.iter().enumerate() {
        let here = drill.join(format!("bundle-{i}"));
        fs::create_dir(&here).map_err(|e| fail(format!("{}: {e}", here.display())))?;
        let manifest =
            fetch_members(settings, record, &seal, &here, missions_members).map_err(fail)?;
        unpacked.push((here.join("unpacked"), manifest));
    }
    let newest = chain[chain.len() - 1];
    let repos = drill.join("repos");
    fs::create_dir(&repos).map_err(|e| fail(format!("{}: {e}", repos.display())))?;
    let mut mirrors = Mirrors::new();
    for (i, source) in sources.iter().enumerate() {
        let named = newest.record["repos"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|r| r["source"].as_str() == Some(source.as_str()));
        let restored = match named {
            None => Err(format!(
                "the newest bundle ({}) holds no repository of {source}",
                bundle.key
            )),
            Some(repo) => {
                let mirror = repos.join(format!("repo-{i}.git"));
                restore_repo(source, &unpacked, &parse_heads(&repo["heads"]), &mirror)
                    .map(|()| mirror)
            }
        };
        mirrors.insert(source.clone(), restored);
    }
    Ok((bundle, mirrors))
}

fn fetch_bundle(
    settings: &Settings,
    record: &BundleRecord,
    seal: &Key,
    here: &Path,
) -> Result<Value, String> {
    let key = record.record["keys"][0].as_str().unwrap_or_default();
    let expected = record.record["sha256"].as_str().unwrap_or_default();
    let encrypted = fetch_ciphertext(settings, record, seal, here)?;
    let raw = here.join("bundle.raw");
    decrypt_with(seal, &encrypted, &raw)?;
    let found = sha256_file(&raw)?;
    if found != expected {
        return Err(format!(
            "{key} decrypts to sha256 {found}, not the record's {expected}"
        ));
    }
    fs::remove_file(&encrypted).map_err(|e| format!("{}: {e}", encrypted.display()))?;
    let (tar, compression) = decompress_bundle(here, &raw)?;
    fs::remove_file(&raw).map_err(|e| format!("{}: {e}", raw.display()))?;
    let unpacked = here.join("unpacked");
    fs::create_dir(&unpacked).map_err(|e| format!("{}: {e}", unpacked.display()))?;
    let mut cmd = Command::new("tar");
    cmd.arg("-xf").arg(&tar).arg("-C").arg(&unpacked);
    run_ok(
        cmd,
        "tar -xf",
        &format!("{key} is no tar archive ({compression})"),
    )?;
    fs::remove_file(&tar).map_err(|e| format!("{}: {e}", tar.display()))?;
    unpacked_manifest(key, record, &unpacked)
}

fn fetch_ciphertext(
    settings: &Settings,
    record: &BundleRecord,
    seal: &Key,
    here: &Path,
) -> Result<PathBuf, String> {
    let key = record.record["keys"][0].as_str().unwrap_or_default();
    let expected = record.record["sha256"].as_str().unwrap_or_default();
    // The object is downloaded straight to disk (resumable curl into a
    // scratch dir next to `here`, then renamed): the archive can be larger
    // than the cgroup's memory headroom, so it is never buffered as a whole
    // `Vec` here. Decryption and sha256 verification stay streaming.
    let encrypted = here.join("bundle.gpg");
    let Some(headers) = get_object_to_file(settings, key, &encrypted)? else {
        return Err(format!("the bucket does not hold {key}"));
    };
    if let Some(meta) = header_value(&headers, "x-amz-meta-sha256")
        && meta != expected
    {
        return Err(format!(
            "{key}'s x-amz-meta-sha256 {meta} is not the record's {expected}"
        ));
    }
    same_key(&seal.name, &object_key(key, &headers)?)?;
    Ok(encrypted)
}

fn unpacked_manifest(key: &str, record: &BundleRecord, unpacked: &Path) -> Result<Value, String> {
    plain_tree(unpacked).map_err(|why| format!("{key}: {why}"))?;
    read_manifest(key, record, unpacked)
}

fn read_manifest(key: &str, record: &BundleRecord, unpacked: &Path) -> Result<Value, String> {
    let bytes = read_plain_file(&unpacked.join("manifest.json"))
        .map_err(|why| format!("{key}'s manifest.json: {why}"))?;
    let manifest: Value =
        serde_json::from_slice(&bytes).map_err(|e| format!("{key}'s manifest.json: {e}"))?;
    let kind = record.record["kind"].as_str().unwrap_or_default();
    if manifest["kind"].as_str() != Some(kind) {
        return Err(format!(
            "{key}'s manifest says {}; its record says {kind:?}",
            manifest["kind"]
        ));
    }
    Ok(manifest)
}

fn read_plain_file(path: &Path) -> Result<Vec<u8>, String> {
    use rustix::fs::{FileType, Mode, OFlags};
    use rustix::io::Errno;
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let fd = rustix::fs::open(path, flags, Mode::empty()).map_err(|e| match e {
        Errno::LOOP => "a symlink, never followed".to_string(),
        Errno::NOENT => "not in the bundle".to_string(),
        other => other.to_string(),
    })?;
    let stat = rustix::fs::fstat(&fd).map_err(|e| e.to_string())?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
        return Err("not a regular file, never read".to_string());
    }
    let mut bytes = Vec::new();
    File::from(fd)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    Ok(bytes)
}

fn fetch_members(
    settings: &Settings,
    record: &BundleRecord,
    seal: &Key,
    here: &Path,
    choose: fn(&str) -> Result<Vec<String>, String>,
) -> Result<Value, String> {
    let key = record.record["keys"][0].as_str().unwrap_or_default();
    let expected = record.record["sha256"].as_str().unwrap_or_default();
    let encrypted = fetch_ciphertext(settings, record, seal, here)?;
    let mut list = Command::new("tar");
    list.args(["-tf", "-"]);
    let listed = stream_into_tar(seal, &encrypted, list)?;
    listed.judge(key, expected, "tar -t")?;
    let members = choose(&listed.stdout).map_err(|e| format!("{key}: {e}"))?;
    let names = here.join("names");
    fs::write(&names, members.join("\n") + "\n")
        .map_err(|e| format!("{}: {e}", names.display()))?;
    let unpacked = here.join("unpacked");
    fs::create_dir(&unpacked).map_err(|e| format!("{}: {e}", unpacked.display()))?;
    let mut extract = Command::new("tar");
    extract
        .args(["-xf", "-", "-C"])
        .arg(&unpacked)
        .args(["--no-wildcards", "--verbatim-files-from", "-T"])
        .arg(&names);
    stream_into_tar(seal, &encrypted, extract)?.judge(key, expected, "tar -x")?;
    fs::remove_file(&encrypted).map_err(|e| format!("{}: {e}", encrypted.display()))?;
    fs::remove_file(&names).map_err(|e| format!("{}: {e}", names.display()))?;
    unpacked_manifest(key, record, &unpacked)
}

pub(super) fn missions_members(listing: &str) -> Result<Vec<String>, String> {
    members_of(listing, |n| {
        n.strip_prefix("repos/")
            .is_some_and(|f| plain_part(f) && !f.contains('/'))
    })
}

pub(super) fn transcripts_members(listing: &str) -> Result<Vec<String>, String> {
    members_of(listing, |n| {
        n.strip_prefix("transcripts/")
            .is_some_and(|f| f.split('/').all(plain_part))
    })
}

fn plain_part(part: &str) -> bool {
    !part.is_empty()
        && part != "."
        && part != ".."
        && !part.contains('\\')
        && !part.chars().any(char::is_control)
}

fn members_of(listing: &str, wanted: impl Fn(&str) -> bool) -> Result<Vec<String>, String> {
    let (mut members, mut manifest) = (Vec::<String>::new(), false);
    for line in listing.lines() {
        let name = line.strip_prefix("./").unwrap_or(line);
        let take = if name == "manifest.json" {
            manifest = true;
            true
        } else {
            wanted(name)
        };
        if take && !members.iter().any(|m| m == line) {
            members.push(line.to_string());
        }
    }
    if !manifest {
        return Err("the bundle lists no manifest.json".to_string());
    }
    Ok(members)
}

struct Ran {
    ok: bool,
    stderr: String,
}

struct Streamed {
    sha256: String,
    compression: &'static str,
    gpg: Ran,
    decompressor: Option<(&'static str, Ran)>,
    tar: Ran,
    stdout: String,
}

impl Streamed {
    fn judge(&self, key: &str, expected: &str, what: &str) -> Result<(), String> {
        if !self.gpg.ok {
            return Err(format!("gpg: {}", self.gpg.stderr.trim()));
        }
        if self.sha256 != expected {
            return Err(format!(
                "{key} decrypts to sha256 {}, not the record's {expected}",
                self.sha256
            ));
        }
        if let Some((program, ran)) = &self.decompressor
            && !ran.ok
        {
            return Err(format!("{program}: {}", ran.stderr.trim()));
        }
        if !self.tar.ok {
            return Err(format!(
                "{key}: {what} ({}): {}",
                self.compression,
                self.tar.stderr.trim()
            ));
        }
        Ok(())
    }
}

fn drain<R: Read + Send + 'static>(reader: Option<R>) -> std::thread::JoinHandle<Vec<u8>> {
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        if let Some(mut r) = reader {
            let _ = r.read_to_end(&mut bytes);
        }
        bytes
    })
}

fn drained(handle: std::thread::JoinHandle<Vec<u8>>) -> String {
    String::from_utf8_lossy(&handle.join().unwrap_or_default()).into_owned()
}

struct Running(Vec<Child>);
impl Drop for Running {
    fn drop(&mut self) {
        for c in &mut self.0 {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

fn start_gpg(seal: &Key, encrypted: &Path) -> Result<Child, String> {
    let key = super::private_file(&seal.file, "the backup key")?;
    Command::new("gpg")
        .args([
            "--batch",
            "--quiet",
            "--no-tty",
            "--pinentry-mode",
            "loopback",
            "--no-symkey-cache",
            "--passphrase-fd",
            "0",
        ])
        .arg("--decrypt")
        .arg(encrypted)
        .stdin(Stdio::from(key))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("gpg: {e}"))
}

struct TarPipes {
    sink: Option<ChildStdin>,
    decompressor: Option<(&'static str, std::thread::JoinHandle<Vec<u8>>)>,
    stdout: std::thread::JoinHandle<Vec<u8>>,
    stderr: std::thread::JoinHandle<Vec<u8>>,
}

fn start_tar(
    compression: &str,
    mut tar: Command,
    running: &mut Running,
) -> Result<TarPipes, String> {
    let program = match compression {
        "gzip" => Some(("gzip", &["-dc"][..])),
        "zstd" => Some(("zstd", &["-q", "-dc"][..])),
        _ => None,
    };
    let (mut sink, mut decompressor) = (None, None);
    if let Some((name, args)) = program {
        let mut child = Command::new(name)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("{name}: {e}"))?;
        sink = child.stdin.take();
        let out = child.stdout.take();
        decompressor = Some((name, drain(child.stderr.take())));
        running.0.push(child);
        tar.stdin(out.map_or_else(Stdio::null, Stdio::from));
    } else {
        tar.stdin(Stdio::piped());
    }
    let mut child = tar
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("tar: {e}"))?;
    if sink.is_none() {
        sink = child.stdin.take();
    }
    let (stdout, stderr) = (drain(child.stdout.take()), drain(child.stderr.take()));
    running.0.push(child);
    Ok(TarPipes {
        sink,
        decompressor,
        stdout,
        stderr,
    })
}

fn feed(sink: &mut Option<ChildStdin>, bytes: &[u8]) {
    if let Some(pipe) = sink
        && pipe.write_all(bytes).is_err()
    {
        *sink = None;
    }
}

fn stream_into_tar(seal: &Key, encrypted: &Path, tar: Command) -> Result<Streamed, String> {
    let mut running = Running(Vec::new());
    let mut gpg = start_gpg(seal, encrypted)?;
    let (plain, gpg_err) = (gpg.stdout.take(), drain(gpg.stderr.take()));
    running.0.push(gpg);
    let mut plain = plain.ok_or("gpg: no stdout")?;
    let mut head = Vec::with_capacity(4);
    (&mut plain)
        .take(4)
        .read_to_end(&mut head)
        .map_err(|e| format!("gpg: {e}"))?;
    let compression = bundle_compression(&head);
    let pipes = start_tar(compression, tar, &mut running)?;
    let (mut sink, mut hasher, mut buf) = (pipes.sink, Sha256::new(), vec![0u8; 64 * 1024]);
    hasher.update(&head);
    feed(&mut sink, &head);
    loop {
        match plain.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                hasher.update(&buf[..n]);
                feed(&mut sink, &buf[..n]);
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(format!("gpg: {e}")),
        }
    }
    drop(sink);
    drop(plain);
    let statuses: Vec<bool> = std::mem::take(&mut running.0)
        .into_iter()
        .map(|mut c| {
            c.wait()
                .map(|s| s.success())
                .map_err(|e| format!("wait: {e}"))
        })
        .collect::<Result<_, _>>()?;
    let ok = |i: usize| statuses.get(i).copied().unwrap_or(false);
    Ok(Streamed {
        sha256: hex(&hasher.finalize()),
        compression,
        gpg: Ran {
            ok: ok(0),
            stderr: drained(gpg_err),
        },
        decompressor: pipes.decompressor.map(|(n, s)| {
            (
                n,
                Ran {
                    ok: ok(1),
                    stderr: drained(s),
                },
            )
        }),
        tar: Ran {
            ok: ok(statuses.len().saturating_sub(1)),
            stderr: drained(pipes.stderr),
        },
        stdout: drained(pipes.stdout),
    })
}

fn relative(path: &str) -> Option<PathBuf> {
    let p = Path::new(path);
    (!p.as_os_str().is_empty() && p.components().all(|c| matches!(c, Component::Normal(_))))
        .then(|| p.to_path_buf())
}

fn restore_transcripts(unpacked: &[(PathBuf, Value)], restored: &Path) -> Result<(), String> {
    for (dir, manifest) in unpacked {
        for entry in manifest["transcripts"].as_array().into_iter().flatten() {
            let named = entry["path"].as_str().unwrap_or_default();
            let path = relative(named)
                .ok_or_else(|| format!("the manifest names the transcript path {named:?}"))?;
            let offset = entry["offset"].as_u64().unwrap_or(0);
            let target = restored.join(&path);
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
            }
            let mut out = if offset == 0 {
                File::create(&target)
            } else {
                let held = fs::metadata(&target).map_or(0, |m| m.len());
                if held != offset {
                    return Err(format!(
                        "transcripts/{named}: an increment appends at {offset}, but the chain restored {held} bytes before it"
                    ));
                }
                OpenOptions::new().append(true).open(&target)
            }
            .map_err(|e| format!("{}: {e}", target.display()))?;
            let mut input = File::open(dir.join("transcripts").join(&path))
                .map_err(|_| format!("the bundle holds no transcripts/{named}"))?;
            std::io::copy(&mut input, &mut out)
                .and_then(|_| out.flush())
                .map_err(|e| format!("{}: {e}", target.display()))?;
        }
    }
    Ok(())
}

#[derive(Debug, Default)]
pub(super) struct Transcripts {
    pub(super) restored: u64,
    pub(super) restored_bytes: u64,
    pub(super) same: u64,
    pub(super) grown: u64,
    pub(super) new: u64,
    pub(super) outside: u64,
    pub(super) outside_bytes: u64,
    pub(super) mismatches: Vec<String>,
}

impl Transcripts {
    fn line(&self, live: &Path) -> String {
        format!(
            "restore-drill: transcripts: {} files ({} bytes) restored; against {}: {} the same, {} grown since (their start the same), {} new since the bundle, {} in no bundle (last written before its window, {} bytes: no off-host copy once older bundles expire), {} mismatch(es)",
            self.restored,
            self.restored_bytes,
            live.display(),
            self.same,
            self.grown,
            self.new,
            self.outside,
            self.outside_bytes,
            self.mismatches.len()
        )
    }
}

fn files_under(root: &Path) -> Result<Vec<PathBuf>, String> {
    let (mut files, mut stack) = (Vec::new(), vec![root.to_path_buf()]);
    while let Some(dir) = stack.pop() {
        let entries = match fs::read_dir(&dir) {
            Ok(e) => e,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(format!("{}: {e}", dir.display())),
        };
        for entry in entries {
            let entry = entry.map_err(|e| format!("{}: {e}", dir.display()))?;
            let kind = entry
                .file_type()
                .map_err(|e| format!("{}: {e}", entry.path().display()))?;
            if kind.is_dir() {
                stack.push(entry.path());
            } else if kind.is_file()
                && let Ok(p) = entry.path().strip_prefix(root)
            {
                files.push(p.to_path_buf());
            }
        }
    }
    files.sort();
    Ok(files)
}

pub(super) fn judge_by_record(
    restored: &Path,
    transcripts: &Value,
) -> Result<(String, Vec<String>), String> {
    let Some(hashes) = transcripts["sha256"].as_object() else {
        return Ok((
            "restore-drill: transcripts: the newest record names no per-file sha256 (bundled before objective 149): judged against live only".into(),
            Vec::new(),
        ));
    };
    let sizes = transcripts["sizes"]
        .as_object()
        .cloned()
        .unwrap_or_default();
    let (mut same, mut mismatches) = (0usize, Vec::new());
    for (path, size) in &sizes {
        let Some(want) = hashes.get(path).and_then(Value::as_str) else {
            mismatches.push(format!(
                "transcripts/{path}: the newest record sizes it ({} bytes) and names no sha256",
                size.as_u64().unwrap_or(0)
            ));
            continue;
        };
        let file = restored.join(path);
        if !file.is_file() {
            continue;
        }
        if sha256_file(&file)? == want {
            same += 1;
        } else {
            mismatches.push(format!(
                "transcripts/{path}: the restored bytes are not the sha256 the newest record names"
            ));
        }
    }
    Ok((
        format!(
            "restore-drill: transcripts: {same} of {} files as the newest record's sha256",
            sizes.len()
        ),
        mismatches,
    ))
}

pub(super) fn judge_alone(
    restored: &Path,
    transcripts: &Value,
) -> Result<(Vec<String>, Vec<String>), String> {
    let files = files_under(restored)?;
    let mut bytes = 0u64;
    for f in &files {
        bytes = bytes.saturating_add(super::file_len(&restored.join(f))?);
    }
    let mut lines = vec![format!(
        "restore-drill: transcripts: {} files ({bytes} bytes) restored into the drill's own folder; judged by the newest record alone, nothing live read",
        files.len()
    )];
    let sizes = transcripts["sizes"]
        .as_object()
        .cloned()
        .unwrap_or_default();
    let hashes = transcripts["sha256"].as_object();
    if hashes.is_none() {
        lines.push("restore-drill: transcripts: the newest record names no per-file sha256 (bundled before objective 149): no file can be judged by it".into());
    }
    let (mut same, mut mismatches) = (0usize, Vec::new());
    for (named, size) in &sizes {
        let want_size = size.as_u64().unwrap_or(0);
        let Some(path) = relative(named) else {
            mismatches.push(format!(
                "the newest record names the transcript path {named:?}"
            ));
            continue;
        };
        let Some(want) = hashes.and_then(|h| h.get(named)).and_then(Value::as_str) else {
            mismatches.push(format!(
                "transcripts/{named}: the newest record sizes it ({want_size} bytes) and names no sha256"
            ));
            continue;
        };
        let file = restored.join(path);
        match fs::symlink_metadata(&file) {
            Ok(m) if m.is_file() && m.len() == want_size => {}
            Ok(m) if m.is_file() => {
                mismatches.push(format!(
                    "transcripts/{named}: the chain restores {} bytes; the newest record says {want_size}",
                    m.len()
                ));
                continue;
            }
            _ => {
                mismatches.push(format!(
                    "transcripts/{named}: the newest record names it ({want_size} bytes); the chain restores none"
                ));
                continue;
            }
        }
        if sha256_file(&file)? == want {
            same += 1;
        } else {
            mismatches.push(format!(
                "transcripts/{named}: the restored bytes are not the sha256 the newest record names"
            ));
        }
    }
    lines.push(format!(
        "restore-drill: transcripts: {same} of {} files as the newest record's sha256",
        sizes.len()
    ));
    Ok((lines, mismatches))
}

pub(super) fn sha256_prefix(path: &Path, bytes: u64) -> Result<String, String> {
    super::stream_sha256(path, None, Some(bytes))
        .map(|(h, _)| h)
        .map_err(|e| format!("{}: {e}", path.display()))
}

fn millis(time: std::io::Result<SystemTime>) -> Option<i64> {
    i64::try_from(
        time.ok()?
            .duration_since(SystemTime::UNIX_EPOCH)
            .ok()?
            .as_millis(),
    )
    .ok()
}

pub(super) fn compare_transcripts(
    restored: &Path,
    live: &Path,
    bundle_ms: i64,
    window_ms: i64,
) -> Result<Transcripts, String> {
    let mut out = Transcripts::default();
    let restored_files = files_under(restored)?;
    let held: BTreeSet<&PathBuf> = restored_files.iter().collect();
    for path in &restored_files {
        let ours = restored.join(path);
        let size = super::file_len(&ours)?;
        out.restored += 1;
        out.restored_bytes = out.restored_bytes.saturating_add(size);
        let name = path.display();
        let theirs = live.join(path);
        let Ok(meta) = fs::metadata(&theirs) else {
            out.mismatches.push(format!(
                "transcripts/{name}: restored ({size} bytes), gone from live"
            ));
            continue;
        };
        let live_size = meta.len();
        if live_size < size {
            out.mismatches.push(format!(
                "transcripts/{name}: live is {live_size} bytes, shorter than its restored {size}"
            ));
            continue;
        }
        if sha256_prefix(&theirs, size)? != sha256_file(&ours)? {
            out.mismatches.push(format!(
                "transcripts/{name}: live's first {size} bytes are not the restored file's"
            ));
        } else if live_size == size {
            out.same += 1;
        } else {
            out.grown += 1;
        }
    }
    for path in files_under(live)? {
        if held.contains(&path) {
            continue;
        }
        let full = live.join(&path);
        let meta = fs::metadata(&full).map_err(|e| format!("{}: {e}", full.display()))?;
        let modified = millis(meta.modified()).unwrap_or(i64::MAX);
        let born = millis(meta.created()).unwrap_or(modified);
        if born >= bundle_ms {
            out.new += 1;
        } else if modified < bundle_ms.saturating_sub(window_ms) || modified >= bundle_ms {
            out.outside += 1;
            out.outside_bytes = out.outside_bytes.saturating_add(meta.len());
        } else {
            out.mismatches.push(format!(
                "transcripts/{}: live, written within the bundle's window, and not in the backup",
                path.display()
            ));
        }
    }
    Ok(out)
}

fn git() -> Command {
    crate::sources::controller_git()
}

fn run_git(command: Command, what: &str) -> Result<String, String> {
    crate::sources::git_command_checked(command, what)
}

fn git_dir_run(mirror: &Path, args: &[&str], what: &str) -> Result<String, String> {
    crate::sources::git_checked(mirror, args, what)
}

/// Config applied to every git command that writes or verifies a restored
/// mirror. `gc.auto=0` and `maintenance.auto=false` stop a background repack
/// from rewriting/deleting a pack while `fsck` reads it (the intermittent
/// "packfile ... cannot be accessed" failure under memory pressure);
/// `fetch.writeCommitGraph=false` avoids a commit-graph write;
/// `pack.writeReverseIndex=false` avoids writing the `.rev` files that a
/// truncated or corrupt reverse index makes `fsck` reject. Older git versions
/// ignore unknown `-c` keys, so the reverse-index setting is safe to pass
/// even where the key is not understood.
const GIT_HARDENING: &[(&str, &str)] = &[
    ("gc.auto", "0"),
    ("maintenance.auto", "false"),
    ("fetch.writeCommitGraph", "false"),
    ("pack.writeReverseIndex", "false"),
];

/// Memory bounds for the clone/fetch pack path. A bundle clone/fetch runs
/// `git index-pack`, which honors `pack.threads`: without it the default
/// auto thread count multiplies each thread's delta-window buffers on
/// many-core hosts. `pack.windowMemory` caps that window for
/// `git pack-objects` (not spawned by the bundle transport today, but kept as
/// a bound in case git repacks); git 2.52 accepts both keys.
const GIT_PACK_MEMORY: &[(&str, &str)] = &[("pack.threads", "1"), ("pack.windowMemory", "64m")];

/// Memory bounds for read-only pack traversal (`git fsck --full`). On 64-bit
/// git 2.52 `core.packedGitWindowSize` defaults to 1 GiB and
/// `core.packedGitLimit` is effectively unlimited, so fsck can map a whole
/// multi-GiB pack set at once; the 256 MiB simultaneous-map limit and 32 MiB
/// windows bound that, and `core.deltaBaseCacheLimit` caps cached
/// decompressed bases. Measured on the gate's git 2.52.0 with a 1 GiB pack:
/// peak RSS ~1006 MiB with the defaults vs ~258 MiB with these settings.
/// `core.bigFileThreshold` is deliberately left alone: it only affects
/// delta compression during packing, which this restore never performs.
const GIT_READ_MEMORY: &[(&str, &str)] = &[
    ("core.packedGitLimit", "256m"),
    ("core.packedGitWindowSize", "32m"),
    ("core.deltaBaseCacheLimit", "32m"),
];

fn apply_git_config(command: &mut Command, config: &[(&str, &str)]) {
    for (key, value) in config {
        command.arg("-c").arg(format!("{key}={value}"));
    }
}

fn harden_git(command: &mut Command) {
    apply_git_config(command, GIT_HARDENING);
    apply_git_config(command, GIT_PACK_MEMORY);
}

/// Harden a read-only command that walks packs (`fsck`): everything clone/
/// fetch gets, plus the mmap/base-cache bounds.
fn harden_read_git(command: &mut Command) {
    harden_git(command);
    apply_git_config(command, GIT_READ_MEMORY);
}

fn clone_command(bundle: &Path, mirror: &Path) -> Command {
    let mut command = git();
    harden_git(&mut command);
    command
        .args(["clone", "-q", "--mirror"])
        .arg(bundle)
        .arg(mirror);
    command
}

fn fetch_command(mirror: &Path, bundle: &Path) -> Command {
    let mut command = git();
    harden_git(&mut command);
    command
        .arg("--git-dir")
        .arg(mirror)
        .args(["fetch", "-q"])
        .arg(bundle)
        .arg("+refs/*:refs/*");
    command
}

fn fsck_command(mirror: &Path) -> Command {
    let mut command = git();
    harden_read_git(&mut command);
    command
        .arg("--git-dir")
        .arg(mirror)
        .args(["fsck", "--full", "--no-dangling", "--no-progress"]);
    command
}

fn restore_repo(
    source: &str,
    unpacked: &[(PathBuf, Value)],
    heads: &BTreeMap<String, String>,
    mirror: &Path,
) -> Result<(), String> {
    restore_repo_with_note(source, unpacked, heads, mirror).map(|_| ())
}

/// Restore one repository from its bundle chain. Returns a non-empty note
/// when the fsck retry path recovered from a transient pack/rev-index error.
fn restore_repo_with_note(
    source: &str,
    unpacked: &[(PathBuf, Value)],
    heads: &BTreeMap<String, String>,
    mirror: &Path,
) -> Result<Option<String>, String> {
    let mut bundles = Vec::new();
    for (dir, manifest) in unpacked {
        if let Some(file) = manifest["repos"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|r| r["source"].as_str() == Some(source))
            .and_then(|r| r["file"].as_str())
        {
            let rel = relative(file)
                .ok_or_else(|| format!("the manifest names the bundle file {file:?}"))?;
            bundles.push(dir.join(rel));
        }
    }
    if heads.is_empty() {
        let mut init = git();
        init.args(["init", "-q", "--bare"]).arg(mirror);
        run_git(init, "git init --bare")?;
        return Ok(None);
    }
    let Some((first, rest)) = bundles.split_first() else {
        return Err("no bundle of the chain holds it".to_string());
    };
    let clone = clone_command(first, mirror);
    run_git(clone, "git clone --mirror")?;
    for bundle in rest {
        let fetch = fetch_command(mirror, bundle);
        run_git(fetch, "git fetch (an increment's bundle)")?;
    }
    let listed = git_dir_run(
        mirror,
        &["for-each-ref", "--format=%(refname)"],
        "git for-each-ref",
    )?;
    for name in listed.lines().filter(|n| !heads.contains_key(*n)) {
        git_dir_run(mirror, &["update-ref", "-d", name], "git update-ref -d")?;
    }
    for (name, commit) in heads {
        git_dir_run(mirror, &["update-ref", name, commit], "git update-ref")
            .map_err(|e| format!("{name} at {commit}: the restored objects lack it ({e})"))?;
    }
    fsck_restored_mirror(mirror, FSCK_RETRY_DELAY)
}

fn run_fsck(mirror: &Path) -> Result<(), String> {
    let fsck = fsck_command(mirror);
    run_git(fsck, "git fsck --full")
        .map(|_| ())
        .map_err(|e| cap_chars(&e, 2000))
}

/// fsck a restored mirror, retrying once for pack/rev-index access failures.
///
/// A failure matching a pack or reverse-index message is usually transient
/// (memory pressure, a background repack) or caused by a derived `.rev` file;
/// those files are regenerable and missing ones are tolerated, so remove them,
/// wait briefly, and run fsck once more. A genuine corrupt bundle fails the
/// retry too and is returned with diagnostics; the retry is never used to
/// silence a real object error.
fn fsck_restored_mirror(mirror: &Path, pause: Duration) -> Result<Option<String>, String> {
    let first = match run_fsck(mirror) {
        Ok(()) => return Ok(None),
        Err(err) => err,
    };
    let diagnostics = pack_diagnostics(mirror, &first);
    if !is_pack_rev_index_error(&first) {
        return Err(cap_chars(
            &format!("{first}\n{diagnostics}"),
            FSCK_ERROR_MAX_CHARS,
        ));
    }
    let cleanup = remove_reverse_indexes(mirror);
    if !pause.is_zero() {
        std::thread::sleep(pause);
    }
    match run_fsck(mirror) {
        Ok(()) => {
            let reason = cap_chars(first.lines().next().unwrap_or("git fsck failed"), 300);
            Ok(Some(format!(
                "fsck --full first failed ({reason}); {cleanup}, waited {pause:?}, and the retry passed"
            )))
        }
        Err(retry) => Err(cap_chars(
            &format!(
                "git fsck --full failed on the first attempt and again after a single retry ({cleanup}, waited {pause:?}).\n\
                 first attempt: {first}\n\
                 retry: {retry}\n\
                 {diagnostics}"
            ),
            FSCK_ERROR_MAX_CHARS,
        )),
    }
}

fn is_pack_rev_index_error(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    [
        "reverse-index",
        "rev-index",
        "packfile",
        "index not opened",
        "cannot be accessed",
        "does not match index",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

/// Remove every `*.rev` reverse-index file under `objects/pack`, returning a
/// human-readable summary (including unlink errors, e.g. a read-only dir).
fn remove_reverse_indexes(mirror: &Path) -> String {
    let dir = mirror.join("objects").join("pack");
    let Ok(entries) = fs::read_dir(&dir) else {
        return format!("could not list {}", dir.display());
    };
    let mut removed = 0usize;
    let mut errors = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if Path::new(&name)
            .extension()
            .is_none_or(|ext| !ext.eq_ignore_ascii_case("rev"))
        {
            continue;
        }
        match fs::remove_file(entry.path()) {
            Ok(()) => removed += 1,
            Err(e) => errors.push(format!("{name}: {e}")),
        }
    }
    let mut summary = format!("removed {removed} .rev file(s)");
    if !errors.is_empty() {
        let _ = write!(summary, "; could not remove: {}", errors.join("; "));
    }
    summary
}

/// Collect a bounded snapshot of the mirror's pack directory, `count-objects`,
/// free memory and the cgroup memory limit/current usage. Entries for the
/// pack named in the fsck error are listed first.
fn pack_diagnostics(mirror: &Path, error: &str) -> String {
    let dir = mirror.join("objects").join("pack");
    let mentioned = pack_hashes(error);
    let mut rows: Vec<(bool, String)> = Vec::new();
    let mut header = format!("objects/pack entries under {}", dir.display());
    match fs::read_dir(&dir) {
        Ok(entries) => {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                let focus = mentioned.iter().any(|hash| name.contains(hash));
                let detail = match fs::symlink_metadata(entry.path()) {
                    Ok(meta) => pack_entry_line(&name, &meta),
                    Err(e) => format!("{name}: stat failed: {e}"),
                };
                rows.push((focus, detail));
            }
        }
        Err(e) => {
            let _ = write!(header, ": readdir failed: {e}");
        }
    }
    rows.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));

    let tail = pack_tail(mirror);
    let budget = DIAG_MAX_CHARS.saturating_sub(header.chars().count() + tail.chars().count() + 64);
    let mut out = header;
    let mut used = 0usize;
    let mut shown = 0usize;
    for (_, row) in &rows {
        let line = format!("  {row}");
        if used + line.chars().count() > budget {
            break;
        }
        out.push('\n');
        out.push_str(&line);
        used += line.chars().count() + 1;
        shown += 1;
    }
    if shown < rows.len() {
        let _ = write!(
            out,
            "\n  ... {} more pack entries omitted",
            rows.len() - shown
        );
    }
    if !tail.is_empty() {
        out.push('\n');
        out.push_str(&tail);
    }
    cap_chars(&out, DIAG_MAX_CHARS)
}

fn pack_entry_line(name: &str, meta: &fs::Metadata) -> String {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        format!(
            "{name} size={} mode={:04o} nlink={}",
            meta.len(),
            meta.mode() & 0o7777,
            meta.nlink()
        )
    }
    #[cfg(not(unix))]
    {
        format!("{name} size={}", meta.len())
    }
}

fn pack_tail(mirror: &Path) -> String {
    let mut tail = String::new();
    match git_dir_run(mirror, &["count-objects", "-v"], "git count-objects -v") {
        Ok(out) => {
            tail.push_str("git count-objects -v:\n");
            for line in out.lines() {
                tail.push_str("  ");
                tail.push_str(line);
                tail.push('\n');
            }
        }
        Err(e) => {
            let _ = writeln!(tail, "git count-objects -v failed: {e}");
        }
    }
    let memory = memory_diagnostics();
    if !memory.is_empty() {
        tail.push_str("memory (MemAvailable / cgroup):\n");
        for line in memory.lines() {
            tail.push_str("  ");
            tail.push_str(line);
            tail.push('\n');
        }
    }
    cap_chars(&tail, 1200)
}

/// Free memory from `/proc/meminfo` plus the cgroup v1/v2 memory current and
/// limit for the drill process (parsed from `/proc/self/cgroup`).
fn memory_diagnostics() -> String {
    let mut lines = Vec::new();
    if let Ok(meminfo) = fs::read_to_string("/proc/meminfo") {
        for key in ["MemAvailable:", "MemFree:"] {
            if let Some(line) = meminfo.lines().find(|l| l.starts_with(key)) {
                lines.push(line.trim().to_string());
            }
        }
    }
    for dir in cgroup_memory_dirs() {
        let v2 = dir.join("memory.current").is_file();
        let v1 = dir.join("memory.usage_in_bytes").is_file();
        if !v2 && !v1 {
            continue;
        }
        let (usage_name, limit_name, peak_name) = if v2 {
            ("memory.current", "memory.max", "memory.peak")
        } else {
            (
                "memory.usage_in_bytes",
                "memory.limit_in_bytes",
                "memory.max_usage_in_bytes",
            )
        };
        let usage_path = dir.join(usage_name);
        let Ok(usage) = fs::read_to_string(&usage_path) else {
            continue;
        };
        let limit = fs::read_to_string(dir.join(limit_name))
            .map_or_else(|_| "unreadable".to_string(), |s| s.trim().to_string());
        let peak = fs::read_to_string(dir.join(peak_name))
            .map_or_else(|_| "unreadable".to_string(), |s| s.trim().to_string());
        lines.push(format!(
            "{}={} limit {} peak {} (cgroup {})",
            usage_path.display(),
            usage.trim(),
            limit,
            peak,
            dir.display()
        ));
    }
    lines.join("\n")
}

fn cgroup_memory_dirs() -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    let mut push = |dir: PathBuf| {
        if !dirs.contains(&dir) {
            dirs.push(dir);
        }
    };
    if let Ok(cgroup) = fs::read_to_string("/proc/self/cgroup") {
        for line in cgroup.lines() {
            // Format: "<hierarchy-id>:<controllers>:<path>" (v1) or
            // "0::<path>" (v2 unified).
            let parts: Vec<&str> = line.splitn(3, ':').collect();
            if parts.len() != 3 {
                continue;
            }
            let controllers = parts[1];
            let relative = parts[2].trim_start_matches('/');
            if controllers.split(',').any(|c| c == "memory") {
                push(PathBuf::from("/sys/fs/cgroup/memory").join(relative));
            } else if controllers.is_empty() {
                push(PathBuf::from("/sys/fs/cgroup").join(relative));
            }
        }
    }
    push(PathBuf::from("/sys/fs/cgroup/memory"));
    push(PathBuf::from("/sys/fs/cgroup"));
    dirs
}

/// Extract every `pack-<40-or-64-hex>` name mentioned in a git error.
fn pack_hashes(text: &str) -> BTreeSet<String> {
    let bytes = text.as_bytes();
    let mut found = BTreeSet::new();
    let mut i = 0usize;
    while i + 5 < bytes.len() {
        if &bytes[i..i + 5] == b"pack-" {
            let rest = &bytes[i + 5..];
            let len = rest.iter().take_while(|b| b.is_ascii_hexdigit()).count();
            if (len == 40 || len == 64) && i + 5 + len <= bytes.len() {
                if let Ok(hash) = std::str::from_utf8(&rest[..len]) {
                    found.insert(hash.to_string());
                }
                i += 5 + len;
                continue;
            }
        }
        i += 1;
    }
    found
}

fn cap_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut capped: String = text.chars().take(max).collect();
    capped.push_str("\n... truncated");
    capped
}

fn descends(source: &str, old: &str, new: &str) -> bool {
    git()
        .args(["-C", source, "merge-base", "--is-ancestor", old, new])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

struct Found<'a> {
    lines: &'a mut Vec<String>,
    mismatches: &'a mut Vec<String>,
    unknown: &'a mut Vec<String>,
}

#[derive(Debug, Default)]
pub(super) struct Refs {
    pub(super) restored: usize,
    pub(super) same: usize,
    pub(super) newer: usize,
    pub(super) added: usize,
    pub(super) removed: usize,
    pub(super) mismatches: Vec<String>,
    pub(super) dropped: Vec<String>,
    pub(super) unknown: Vec<String>,
}

impl Refs {
    fn line(&self, source: &str) -> String {
        let mut line = format!(
            "restore-drill: missions {source}: {} refs restored (clone --mirror, fsck --full clean); against live: {} the same, {} moved on since (descendants), {} added since, {} removed since, {} mismatch(es)",
            self.restored,
            self.same,
            self.newer,
            self.added,
            self.removed,
            self.mismatches.len()
        );
        if !self.dropped.is_empty() || !self.unknown.is_empty() {
            let _ = write!(
                line,
                ", {} dropped by the history rewrite, {} unknown commit(s)",
                self.dropped.len(),
                self.unknown.len()
            );
        }
        line
    }
}

pub(super) fn compare_refs(
    restored: &BTreeMap<String, String>,
    live: &BTreeMap<String, String>,
    now: impl Fn(&str) -> Result<CommitNow, String>,
    descends: impl Fn(&str, &str) -> bool,
) -> Result<Refs, String> {
    let mut out = Refs {
        restored: restored.len(),
        ..Refs::default()
    };
    for (name, commit) in restored {
        let Some(live_at) = live.get(name) else {
            out.removed += 1;
            continue;
        };
        let current = match now(commit)? {
            CommitNow::Commit(c) => c,
            CommitNow::Dropped => {
                out.dropped
                    .push(format!("{name}: {}", why(CommitNow::Dropped, commit)));
                continue;
            }
            CommitNow::Unknown => {
                out.unknown
                    .push(format!("{name}: {}", why(CommitNow::Unknown, commit)));
                continue;
            }
        };
        if *live_at == current {
            out.same += 1;
        } else if descends(&current, live_at) {
            out.newer += 1;
        } else if current == *commit {
            out.mismatches.push(format!(
                "{name}: restored at {commit}; live is at {live_at}, which does not descend from it"
            ));
        } else {
            out.mismatches.push(format!(
                "{name}: restored at {commit} (now {current}); live is at {live_at}, which does not descend from it"
            ));
        }
    }
    out.added = live.keys().filter(|n| !restored.contains_key(*n)).count();
    Ok(out)
}

fn why(now: CommitNow, commit: &str) -> String {
    now.id_or_why("restored at", commit).unwrap_or_else(|w| w)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::disallowed_methods)]
    use super::{
        Chain, ChainKey, DrillDir, GIT_HARDENING, GIT_PACK_MEMORY, GIT_READ_MEMORY, Only, Outcome,
        archived_dropped_source, chain_key, chain_of, clone_command, compare_refs,
        compare_transcripts, drill_parent, fetch_command, floor_refusal, fsck_command,
        fsck_restored_mirror, is_pack_rev_index_error, judge_by_record, memory_diagnostics,
        missions_members, only_of, outcome, pack_hashes, restore_repo, run_fsck, sha256_prefix,
        transcripts_bytes, transcripts_members,
    };
    use crate::backup::BundleRecord;
    use crate::commit_now::CommitNow;
    use serde_json::json;
    use std::collections::BTreeMap;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    struct Own(PathBuf);
    impl Own {
        fn new(name: &str) -> Self {
            for _ in 0..10 {
                let p = std::env::temp_dir().join(format!(
                    "spawn-restore-drill-test-{name}-{}-{}",
                    std::process::id(),
                    crate::backup::random_hex(6).unwrap()
                ));
                if fs::create_dir(&p).is_ok() {
                    return Self(p.canonicalize().unwrap());
                }
            }
            panic!("no fresh dir for {name}");
        }
    }
    impl Drop for Own {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn write(path: &Path, bytes: &[u8]) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
    }

    fn record(event_id: i64, kind: &str, base: Option<i64>, stored: bool) -> BundleRecord {
        BundleRecord {
            event_id,
            at_ms: event_id * 1000,
            record: json!({
                "kind": kind, "base_event_id": base,
                "keys": if stored { json!([format!("bundles/k{event_id}")]) } else { json!([]) },
                "skipped": [],
            }),
        }
    }

    fn digest(bytes: &[u8]) -> String {
        use sha2::{Digest, Sha256};
        crate::backup::hex(&Sha256::digest(bytes))
    }

    #[test]
    fn drill_chain_key_isolation_and_scratch_guards_contract() {
        use std::os::unix::fs::PermissionsExt;

        // Key isolation across chains
        let sealed = |id: i64, base: Option<i64>, name: Option<&str>| {
            let mut r = record(
                id,
                if base.is_some() {
                    "incremental"
                } else {
                    "full"
                },
                base,
                true,
            );
            if let Some(n) = name {
                r.record["sealed_with"] = json!(n);
            }
            r
        };
        let (old, incr, full2, incr2, crossed) = (
            sealed(1, None, None),
            sealed(2, Some(1), Some("k1")),
            sealed(3, None, Some("k2")),
            sealed(4, Some(3), Some("k2")),
            sealed(5, Some(2), Some("k2")),
        );
        assert_eq!(chain_key(&[&old, &incr]), Ok("k1".into()));
        assert_eq!(chain_key(&[&full2, &incr2]), Ok("k2".into()));
        assert!(
            matches!(chain_key(&[&old, &incr, &crossed]), Err(ChainKey::Crossed(r)) if r.starts_with("the chain crosses keys"))
        );
        assert!(
            matches!(chain_key(&[&sealed(6, None, Some("bb-made-up-passphrase-0123456789"))]), Err(ChainKey::Refused(r)) if !r.contains("passphrase"))
        );

        // Chain resolution: newest stored back to full, broken/orphan/none
        let recs = [
            record(1, "full", None, true),
            record(2, "incremental", Some(1), true),
            record(3, "incremental", Some(2), true),
            record(4, "incremental", Some(3), false),
        ];
        assert_eq!(
            chain_of(&recs)
                .unwrap()
                .iter()
                .map(|r| r.event_id)
                .collect::<Vec<_>>(),
            [1, 2, 3]
        );
        assert!(
            matches!(chain_of(&[record(1, "full", None, true), record(2, "incremental", Some(1), false), record(3, "incremental", Some(2), true)]), Err(Chain::Broken(r)) if r.contains("stored nothing"))
        );
        assert!(matches!(
            chain_of(&[record(5, "incremental", Some(4), true)]),
            Err(Chain::Broken(_))
        ));
        assert!(matches!(
            chain_of(&[record(1, "full", None, false)]),
            Err(Chain::None)
        ));

        // Scratch parent guards & DrillDir mode/symlink-swap safety
        let own = Own::new("guards");
        let (home, live, root, elsewhere) = (
            own.0.join("home"),
            own.0.join("home/.local/share/spawn-rsi"),
            own.0.join("ws"),
            own.0.join("data-tmp"),
        );
        for d in [&live, &root, &elsewhere] {
            fs::create_dir_all(d).unwrap();
        }
        let guards = vec![
            ("$HOME", home.clone()),
            ("$SPAWN_LIVE", live.clone()),
            ("the workspace root", root.clone()),
        ];
        for bad in [&home, &live, &live.join(".."), &root] {
            assert!(drill_parent(bad, &guards).unwrap_err().contains("is under"));
        }
        std::os::unix::fs::symlink(&home, own.0.join("into-home")).unwrap();
        assert!(drill_parent(&own.0.join("into-home"), &guards).is_err());
        assert!(
            drill_parent(Path::new("relative"), &guards).is_err()
                && drill_parent(&own.0.join("missing"), &guards).is_err()
        );
        assert_eq!(drill_parent(&elsewhere, &guards), Ok(elsewhere));

        let drill = DrillDir::create(&own.0).unwrap();
        let dp = drill.path().to_path_buf();
        assert_eq!(
            fs::metadata(&dp).unwrap().permissions().mode() & 0o777,
            0o700
        );
        write(&dp.join("a/b"), b"x");
        drill.remove().unwrap();
        assert!(!dp.exists());

        let drill = DrillDir::create(&own.0).unwrap();
        let dp = drill.path().to_path_buf();
        let precious = own.0.join("precious");
        write(&precious.join("keep"), b"keep");
        fs::remove_dir(&dp).unwrap();
        std::os::unix::fs::symlink(&precious, &dp).unwrap();
        assert!(
            drill.remove().unwrap_err().contains("left as it is") && precious.join("keep").exists()
        );
    }

    #[test]
    fn drill_transcript_prefix_and_git_ref_comparison_contract() {
        let own = Own::new("compare");
        let restored = own.0.join("restored");
        write(&restored.join("a/one.jsonl"), b"one\n");
        write(&restored.join("b/two.jsonl"), b"two\ntwo\n");
        let sizes = json!({"a/one.jsonl": 4, "b/two.jsonl": 8});

        let (line, mm) = judge_by_record(&restored, &json!({"sizes": sizes, "sha256": {"a/one.jsonl": digest(b"one\n"), "b/two.jsonl": digest(b"two\ntwo\n")}})).unwrap();
        assert!(line.contains("2 of 2") && mm.is_empty());
        let (line, mm) = judge_by_record(&restored, &json!({"sizes": sizes, "sha256": {"a/one.jsonl": digest(b"ONE\n"), "b/two.jsonl": digest(b"two\ntwo\n")}})).unwrap();
        assert!(line.contains("1 of 2") && mm.len() == 1 && mm[0].contains("a/one.jsonl"));
        let (_, mm) = judge_by_record(
            &restored,
            &json!({"sizes": sizes, "sha256": {"a/one.jsonl": digest(b"one\n")}}),
        )
        .unwrap();
        assert!(mm.len() == 1 && mm[0].contains("names no sha256"));
        let (line, mm) =
            judge_by_record(&restored, &json!({"files": 2, "bytes": 12, "sizes": sizes})).unwrap();
        assert!(line.contains("before objective 149") && mm.is_empty());

        let grown = own.0.join("grown.jsonl");
        write(&grown, b"bundled\nappended since\n");
        assert_eq!(sha256_prefix(&grown, 8).unwrap(), digest(b"bundled\n"));
        assert_eq!(
            sha256_prefix(&grown, 1 << 20).unwrap(),
            digest(b"bundled\nappended since\n")
        );

        // Live transcript comparison
        let (r2, l2) = (own.0.join("r2"), own.0.join("l2"));
        for (p, b) in [
            ("a/same.jsonl", &b"one\n"[..]),
            ("a/grown.jsonl", b"one\n"),
            ("changed.jsonl", b"one\n"),
            ("shorter.jsonl", b"one\ntwo\n"),
            ("gone.jsonl", b"one\n"),
        ] {
            write(&r2.join(p), b);
        }
        for (p, b) in [
            ("a/same.jsonl", &b"one\n"[..]),
            ("a/grown.jsonl", b"one\ntwo\n"),
            ("changed.jsonl", b"ONE\n"),
            ("shorter.jsonl", b"one\n"),
            ("new.jsonl", b"new\n"),
            ("old.jsonl", b"old\n"),
            ("missed.jsonl", b"missed\n"),
        ] {
            write(&l2.join(p), b);
        }
        let now = std::time::SystemTime::now();
        for (f, days) in [("old.jsonl", 30u64), ("missed.jsonl", 3)] {
            fs::File::options()
                .write(true)
                .open(l2.join(f))
                .unwrap()
                .set_modified(now - std::time::Duration::from_secs(days * 86_400))
                .unwrap();
        }
        let now_ms = i64::try_from(
            now.duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis(),
        )
        .unwrap();
        let rep = compare_transcripts(&r2, &l2, now_ms + 3_600_000, 14 * 86_400_000).unwrap();
        assert_eq!(
            (
                rep.restored,
                rep.same,
                rep.grown,
                rep.new,
                rep.outside,
                rep.mismatches.len()
            ),
            (5, 1, 1, 0, 1, 5)
        );
        if fs::metadata(l2.join("new.jsonl"))
            .and_then(|m| m.created())
            .is_ok()
        {
            let early = compare_transcripts(&r2, &l2, now_ms - 3_600_000, 14 * 86_400_000).unwrap();
            assert_eq!((early.new, early.outside), (3, 0));
        }
    }

    #[test]
    fn drill_missions_archived_dropped_source_contract() {
        let own = Own::new("dropped-source");
        let missing = own.0.join("game-10001.git").display().to_string();
        let dropped = json!([
            {"id": 17, "state": "dropped", "sources": [missing]},
            {"id": 3, "state": "done", "sources": ["/srv/other.git"]},
        ]);
        assert!(archived_dropped_source(&missing, &dropped));

        // No mission references it at all: also archived.
        assert!(archived_dropped_source(&missing, &json!([])));

        // A live (open/active/paused/done) mission referencing a missing source
        // keeps the strict live comparison.
        for state in ["open", "active", "done", "paused"] {
            let live = json!([{"id": 18, "state": state, "sources": [missing]}]);
            assert!(
                !archived_dropped_source(&missing, &live),
                "state {state} must not be treated as an archived dropped mission"
            );
        }
        let dropped_other =
            json!([{"id": 19, "state": "dropped", "sources": [missing, "/other.git"]}]);
        assert!(archived_dropped_source(&missing, &dropped_other));

        // An existing live source path is never archived, even when its only
        // mission is dropped.
        let present = own.0.join("game-10002.git");
        fs::create_dir(&present).unwrap();
        let present_s = present.display().to_string();
        let only_dropped = json!([{"id": 20, "state": "dropped", "sources": [present_s]}]);
        assert!(!archived_dropped_source(&present_s, &only_dropped));
    }

    #[test]
    fn drill_git_ref_comparison_and_commit_map_contract() {
        // Git ref comparison + commit-map (dropped, unknown, mismatch, outcome, store err)
        let bmap = |pairs: &[(&str, &str)]| {
            pairs
                .iter()
                .map(|(k, v)| ((*k).into(), (*v).into()))
                .collect::<BTreeMap<String, String>>()
        };
        let r_basic = compare_refs(
            &bmap(&[
                ("refs/heads/main", "c1"),
                ("refs/heads/moved", "c1"),
                ("refs/heads/gone", "c1"),
                ("refs/heads/rewritten", "c1"),
            ]),
            &bmap(&[
                ("refs/heads/main", "c1"),
                ("refs/heads/moved", "c2"),
                ("refs/heads/rewritten", "x9"),
                ("refs/tags/v1", "c2"),
            ]),
            |c| Ok(CommitNow::Commit(c.into())),
            |o, n| o == "c1" && n == "c2",
        )
        .unwrap();
        assert_eq!(
            (
                r_basic.restored,
                r_basic.same,
                r_basic.newer,
                r_basic.added,
                r_basic.removed,
                r_basic.mismatches.len()
            ),
            (4, 1, 1, 1, 1, 1)
        );

        let rr = bmap(&[
            ("refs/heads/same", "o1"),
            ("refs/heads/newer", "o1"),
            ("refs/heads/e", "oe"),
            ("refs/heads/lost", "ol"),
            ("refs/heads/rewritten", "o2"),
        ]);
        let ll = bmap(&[
            ("refs/heads/same", "n1"),
            ("refs/heads/newer", "n2"),
            ("refs/heads/e", "n1"),
            ("refs/heads/lost", "n1"),
            ("refs/heads/rewritten", "n9"),
        ]);
        let map = |c: &str| {
            let e = match c {
                "o1" => Some(Some("n1".into())),
                "o2" => Some(Some("n3".into())),
                "oe" => Some(None),
                _ => None,
            };
            Ok(CommitNow::of(c, e.as_ref(), || c.starts_with('n')))
        };
        let cm = compare_refs(&rr, &ll, map, |o, n| o == "n1" && n == "n2").unwrap();
        assert_eq!(
            (
                cm.restored,
                cm.same,
                cm.newer,
                cm.dropped.len(),
                cm.unknown.len(),
                cm.mismatches.len()
            ),
            (5, 1, 1, 1, 1, 1)
        );
        assert!(
            cm.line("/src")
                .contains("1 dropped by the history rewrite, 1 unknown commit(s)")
        );
        assert!(
            matches!(outcome("missions", &[], &cm.unknown, "k"), Outcome::Mismatched(1, ref r) if r.contains("0 mismatch(es) and 1 unknown commit(s)"))
        );
        assert!(matches!(
            outcome("missions", &cm.mismatches, &[], "k"),
            Outcome::Mismatched(1, _)
        ));
        assert!(matches!(
            outcome("missions", &[], &[], "k"),
            Outcome::Passed
        ));
        assert_eq!(
            compare_refs(&rr, &ll, |_| Err("gone".into()), |_, _| false)
                .err()
                .as_deref(),
            Some("gone")
        );
    }

    #[test]
    fn drill_selective_extraction_floor_and_plain_manifest_safety_contract() {
        // Missions & transcripts selective member filters + --only parser
        assert_eq!(
            missions_members(
                "./\n./manifest.json\n./repos/repo-0.bundle\n./repos/deeper/x.bundle\n./repos/../transcripts/a.jsonl\n./repos/odd\\nname\n../repos/escape.bundle\n./repos/repo-0.bundle\n"
            ),
            Ok(vec![
                "./manifest.json".into(),
                "./repos/repo-0.bundle".into()
            ])
        );
        assert!(missions_members("./repos/a.bundle\n").is_err() && missions_members("").is_err());
        assert_eq!(
            (
                only_of(None),
                only_of(Some("missions")),
                only_of(Some("transcripts")),
                only_of(Some("controllers"))
            ),
            (
                Ok(Only::Both),
                Ok(Only::Missions),
                Ok(Only::Transcripts),
                Ok(Only::Controllers)
            )
        );
        for bad in ["repos", "", "Missions", "missions,transcripts"] {
            assert!(only_of(Some(bad)).is_err());
        }

        assert_eq!(
            transcripts_members(
                "./\n./manifest.json\n./repos/repo-0.bundle\n./transcripts/agent/a.jsonl\n./transcripts/agent/sub/b.jsonl\n./transcripts/../escape\n./transcripts/agent/./c.jsonl\n./transcripts//d.jsonl\n./transcripts/agent/a.jsonl\n./other/transcripts/e.jsonl\n"
            ),
            Ok(vec![
                "./manifest.json".into(),
                "./transcripts/agent/a.jsonl".into(),
                "./transcripts/agent/sub/b.jsonl".into()
            ])
        );
        assert_eq!(
            transcripts_members("./manifest.json\n./repos/a.bundle\n"),
            Ok(vec!["./manifest.json".into()])
        );
        assert!(transcripts_members("./transcripts/a/b.jsonl\n").is_err());

        // Transcripts byte estimation & floor refusal
        let mut full = record(1, "full", None, true);
        full.record["stored_bytes"] = json!(1000);
        full.record["transcripts"] = json!({"bytes": 300, "sizes": {"a": 100, "b": 200}});
        let mut incr = record(2, "incremental", Some(1), true);
        incr.record["stored_bytes"] = json!(50);
        incr.record["transcripts"] = json!({"bytes": 20, "sizes": {"a": 120, "b": 200}});
        assert_eq!(
            (
                transcripts_bytes(&[&full, &incr]),
                transcripts_bytes(&[&full])
            ),
            (1690, 1600)
        );
        let mib = 1024 * 1024;
        assert_eq!(
            floor_refusal(1_000, 40 * mib + 1_000, 40, Path::new("/data/tmp")),
            Ok(())
        );
        let err = floor_refusal(1_001, 40 * mib + 1_000, 40, Path::new("/data/tmp")).unwrap_err();
        assert!(
            err.contains("floor of 40 MB")
                && err.contains("SPAWN_BACKUP_DRILL_FLOOR_MB")
                && !err.contains('\n')
        );
        assert!(floor_refusal(2_000, 1_000, 0, Path::new("/data/tmp")).is_err());
        assert!(
            floor_refusal(0, 40_960 * mib - 1, super::FLOOR_MB, Path::new("/data/tmp")).is_err()
        );
        assert_eq!(
            floor_refusal(0, 40_960 * mib, super::FLOOR_MB, Path::new("/data/tmp")),
            Ok(())
        );
    }

    #[test]
    fn drill_plain_tree_and_linux_fifo_manifest_contract() {
        // Plain-tree guard + Linux FIFO no-follow/non-blocking manifest guard
        #[cfg(unix)]
        {
            let own = Own::new("plain");
            let tree = own.0.join("tree");
            write(&tree.join("transcripts/agent/a.jsonl"), b"{}\n");
            assert_eq!(super::plain_tree(&tree), Ok(()));
            let outside = own.0.join("outside.jsonl");
            write(&outside, b"never\n");
            std::os::unix::fs::symlink(&outside, tree.join("transcripts/agent/b.jsonl")).unwrap();
            assert!(super::plain_tree(&tree).unwrap_err().contains("a symlink"));

            let mut drill = DrillDir::create(&own.0).unwrap();
            drill.plain_only();
            let dp = drill.path().to_path_buf();
            std::os::unix::fs::symlink(&outside, dp.join("c.jsonl")).unwrap();
            assert!(drill.remove().unwrap_err().contains("left") && dp.is_dir());
            fs::remove_file(dp.join("c.jsonl")).unwrap();
            let mut d2 = DrillDir::create(&own.0).unwrap();
            d2.plain_only();
            let dp2 = d2.path().to_path_buf();
            write(&dp2.join("transcripts/a.jsonl"), b"{}\n");
            d2.remove().unwrap();
            assert!(!dp2.exists());
        }
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn drill_linux_fifo_manifest_safety_contract() {
        {
            use super::{read_manifest, unpacked_manifest};
            use rustix::fs::{CWD, FileType, Mode, OFlags};
            use std::sync::{
                Arc,
                atomic::{AtomicBool, Ordering},
            };
            let own = Own::new("fifo");
            let target = own.0.join("fifo");
            rustix::fs::mknodat(CWD, &target, FileType::Fifo, Mode::from_raw_mode(0o600), 0)
                .unwrap();
            let opened = Arc::new(AtomicBool::new(false));
            let w_t = target.clone();
            let w_o = Arc::clone(&opened);
            let witness = std::thread::spawn(move || {
                let f = fs::OpenOptions::new().write(true).open(&w_t);
                w_o.store(true, Ordering::SeqCst);
                drop(f);
            });

            let unpacked = own.0.join("unpacked");
            fs::create_dir_all(&unpacked).unwrap();
            let manifest = unpacked.join("manifest.json");
            std::os::unix::fs::symlink(&target, &manifest).unwrap();
            let full = record(1, "full", None, true);
            assert!(
                unpacked_manifest("bundles/k1", &full, &unpacked)
                    .unwrap_err()
                    .contains("a symlink")
            );
            assert_eq!(
                read_manifest("bundles/k1", &full, &unpacked).unwrap_err(),
                "bundles/k1's manifest.json: a symlink, never followed"
            );
            assert!(!opened.load(Ordering::SeqCst));

            fs::remove_file(&manifest).unwrap();
            rustix::fs::mknodat(
                CWD,
                &manifest,
                FileType::Fifo,
                Mode::from_raw_mode(0o600),
                0,
            )
            .unwrap();
            assert!(
                unpacked_manifest("bundles/k1", &full, &unpacked)
                    .unwrap_err()
                    .contains("neither a directory nor a regular file")
            );
            assert_eq!(
                read_manifest("bundles/k1", &full, &unpacked).unwrap_err(),
                "bundles/k1's manifest.json: not a regular file, never read"
            );

            fs::remove_file(&manifest).unwrap();
            write(&manifest, br#"{"kind":"full"}"#);
            assert_eq!(
                unpacked_manifest("bundles/k1", &full, &unpacked).unwrap()["kind"],
                "full"
            );
            assert_eq!(
                read_manifest("bundles/k1", &full, &unpacked).unwrap()["kind"],
                "full"
            );
            fs::create_dir(unpacked.join("repos")).unwrap();
            std::os::unix::fs::symlink(&target, unpacked.join("repos/x.bundle")).unwrap();
            assert!(
                unpacked_manifest("bundles/k1", &full, &unpacked)
                    .unwrap_err()
                    .contains("repos/x.bundle")
            );
            assert!(!opened.load(Ordering::SeqCst));
            let _r = rustix::fs::open(
                &target,
                OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .unwrap();
            witness.join().unwrap();
        }
    }

    fn git_in(dir: &Path, args: &[&str]) -> String {
        let output = super::git()
            .args([
                "-c",
                "user.name=spawn-test",
                "-c",
                "user.email=spawn@localhost",
            ])
            .args(args)
            .current_dir(dir)
            .output()
            .expect("git runs");
        assert!(
            output.status.success(),
            "git {:?} in {} failed: {}",
            args,
            dir.display(),
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    /// Build a source repo with a full bundle and an incremental bundle,
    /// laid out as the drill's selective unpack (`bundle-i/unpacked/repos/`).
    fn bundle_chain(
        own: &Own,
    ) -> (
        Vec<(PathBuf, serde_json::Value)>,
        BTreeMap<String, String>,
        PathBuf,
    ) {
        let root = &own.0;
        let work = root.join("work");
        fs::create_dir_all(&work).unwrap();
        git_in(&work, &["init", "-q", "-b", "main"]);
        git_in(&work, &["commit", "--allow-empty", "-qm", "first"]);
        let full = root.join("full.bundle");
        git_in(
            &work,
            &[
                "bundle",
                "create",
                full.to_str().unwrap(),
                "--branches",
                "--tags",
            ],
        );
        let base = git_in(&work, &["rev-parse", "HEAD"]);
        write(&work.join("note.txt"), b"second\n");
        git_in(&work, &["add", "note.txt"]);
        git_in(&work, &["commit", "-qm", "second"]);
        let incr = root.join("incr.bundle");
        git_in(
            &work,
            &[
                "bundle",
                "create",
                incr.to_str().unwrap(),
                "--branches",
                "--tags",
                "--not",
                &base,
            ],
        );
        let head = git_in(&work, &["rev-parse", "HEAD"]);

        let mut unpacked = Vec::new();
        for (i, bundle) in [full, incr].into_iter().enumerate() {
            let dir = root.join(format!("bundle-{i}")).join("unpacked");
            let repos = dir.join("repos");
            fs::create_dir_all(&repos).unwrap();
            let file = "repos/oge.git.bundle";
            fs::copy(&bundle, repos.join("oge.git.bundle")).unwrap();
            let manifest = json!({
                "kind": if i == 0 { "full" } else { "incremental" },
                "repos": [{"source": "oge.git", "file": file}]
            });
            write(
                &dir.join("manifest.json"),
                &serde_json::to_vec(&manifest).unwrap(),
            );
            unpacked.push((dir, manifest));
        }
        let mirror = root.join("repos").join("repo-0.git");
        fs::create_dir_all(mirror.parent().unwrap()).unwrap();
        let heads = BTreeMap::from([("refs/heads/main".to_string(), head)]);
        (unpacked, heads, mirror)
    }

    fn first_pack(mirror: &Path) -> PathBuf {
        fs::read_dir(mirror.join("objects/pack"))
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .find(|p| p.extension().is_some_and(|x| x == "pack"))
            .expect("a packfile was written")
    }

    #[test]
    fn drill_git_hardening_disables_background_gc_and_rev_index() {
        let args: Vec<String> = GIT_HARDENING
            .iter()
            .flat_map(|(key, value)| ["-c".to_string(), format!("{key}={value}")])
            .collect();
        for (key, value) in [
            ("gc.auto", "0"),
            ("maintenance.auto", "false"),
            ("fetch.writeCommitGraph", "false"),
            ("pack.writeReverseIndex", "false"),
        ] {
            let assignment = format!("{key}={value}");
            assert!(
                args.windows(2).any(|w| w == ["-c", assignment.as_str()]),
                "expected `-c {key}={value}` in clone/fetch hardening"
            );
        }
    }

    fn command_args(command: &std::process::Command) -> Vec<String> {
        command
            .get_args()
            .map(|arg| {
                arg.to_str()
                    .expect("git args are UTF-8 paths/values")
                    .to_string()
            })
            .collect()
    }

    fn assert_git_config(args: &[String], key: &str, value: &str) {
        let assignment = format!("{key}={value}");
        let at = args
            .windows(2)
            .position(|w| w == ["-c", assignment.as_str()])
            .unwrap_or_else(|| panic!("expected `-c {assignment}` in {args:?}"));
        // Every `-c` pair must precede the subcommand it configures.
        let subcommand = args
            .iter()
            .position(|a| matches!(a.as_str(), "clone" | "fetch" | "fsck"))
            .expect("a git subcommand");
        assert!(
            at + 1 < subcommand,
            "`-c {assignment}` must precede the subcommand in {args:?}"
        );
    }

    #[test]
    fn drill_git_memory_bounds_are_wired_into_clone_fetch_and_fsck() {
        let own = Own::new("mem-flags");
        let bundle = own.0.join("oge.git.bundle");
        let mirror = own.0.join("repo-0.git");
        let clone = command_args(&clone_command(&bundle, &mirror));
        let fetch = command_args(&fetch_command(&mirror, &bundle));
        let fsck = command_args(&fsck_command(&mirror));

        // index-pack/repack thread and window bounds on the write path.
        for args in [&clone, &fetch, &fsck] {
            assert_git_config(args, "pack.threads", "1");
            assert_git_config(args, "pack.windowMemory", "64m");
        }
        // Read-only pack mmap and delta-cache bounds for fsck.
        assert_git_config(&fsck, "core.packedGitLimit", "256m");
        assert_git_config(&fsck, "core.packedGitWindowSize", "32m");
        assert_git_config(&fsck, "core.deltaBaseCacheLimit", "32m");
        // The #1802 hardening stays on every builder, unchanged.
        for args in [&clone, &fetch, &fsck] {
            for (key, value) in GIT_HARDENING {
                assert_git_config(args, key, value);
            }
        }
        // The constants the builders iterate must carry exactly these pairs.
        assert_eq!(
            GIT_PACK_MEMORY,
            &[("pack.threads", "1"), ("pack.windowMemory", "64m")]
        );
        assert_eq!(
            GIT_READ_MEMORY,
            &[
                ("core.packedGitLimit", "256m"),
                ("core.packedGitWindowSize", "32m"),
                ("core.deltaBaseCacheLimit", "32m"),
            ]
        );
        // The actual subcommands and flags are still the ones the contract
        // tests exercise.
        assert!(clone.windows(2).any(|w| w == ["clone", "-q"]));
        assert!(clone.contains(&"--mirror".to_string()));
        assert!(fetch.windows(2).any(|w| w == ["fetch", "-q"]));
        assert!(fetch.contains(&"+refs/*:refs/*".to_string()));
        assert!(fsck.windows(2).any(|w| w == ["fsck", "--full"]));
        assert!(fsck.contains(&"--no-dangling".to_string()));
    }

    #[test]
    fn drill_restore_repo_full_plus_incremental_bundle_contract() {
        let own = Own::new("bundle-restore");
        let (unpacked, heads, mirror) = bundle_chain(&own);
        restore_repo("oge.git", &unpacked, &heads, &mirror).unwrap();
        let head = heads["refs/heads/main"].clone();
        let got = super::git_dir_run(&mirror, &["rev-parse", "refs/heads/main"], "git rev-parse")
            .unwrap();
        assert_eq!(got, head);
        let mut rev_files = Vec::new();
        for entry in fs::read_dir(mirror.join("objects/pack")).unwrap() {
            let name = entry.unwrap().file_name().to_string_lossy().into_owned();
            if Path::new(&name)
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("rev"))
            {
                rev_files.push(name);
            }
        }
        assert!(
            rev_files.is_empty(),
            "hardened clone/fetch must not write .rev files: {rev_files:?}"
        );
        run_fsck(&mirror).unwrap();
    }

    #[test]
    fn drill_fsck_recovers_from_stray_truncated_rev_index() {
        let own = Own::new("rev-recover");
        let (unpacked, heads, mirror) = bundle_chain(&own);
        restore_repo("oge.git", &unpacked, &heads, &mirror).unwrap();

        // Simulate the Dec-23 failure: a truncated reverse-index file that
        // exists despite the hardening (e.g. left by an earlier git version).
        let rev = first_pack(&mirror).with_extension("rev");
        write(&rev, b"xx");

        let note = fsck_restored_mirror(&mirror, Duration::ZERO)
            .expect("a stray truncated .rev is removed and fsck retried clean")
            .expect("recovery reports a note");
        assert!(note.contains("retry passed"), "note was: {note}");
        assert!(!rev.exists(), "the stray .rev must be removed");
        run_fsck(&mirror).unwrap();
    }

    #[test]
    fn drill_fsck_error_classification_and_pack_hash_scan() {
        assert!(is_pack_rev_index_error(
            "error: unable to load rev-index for pack '/x/pack-abc.pack'"
        ));
        assert!(is_pack_rev_index_error(
            "error: reverse-index file /x/pack-abc.rev is too small"
        ));
        assert!(is_pack_rev_index_error(
            "error: packfile /x/pack-abc.pack cannot be accessed"
        ));
        assert!(is_pack_rev_index_error(
            "error: packfile /x/pack-abc.pack index not opened"
        ));
        // A genuine missing object is not a pack-access race: no point retrying.
        assert!(!is_pack_rev_index_error(
            "error: missing object 0123456789abcdef"
        ));
        let hashes =
            pack_hashes("pack-273b6f7068a0bbb5ea414cb95815ef8eee1cf938.pack and pack-deadbeef");
        assert!(hashes.contains("273b6f7068a0bbb5ea414cb95815ef8eee1cf938"));
        assert!(!hashes.contains("deadbeef"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn drill_memory_diagnostics_reads_meminfo_and_cgroup() {
        let mem = memory_diagnostics();
        assert!(mem.contains("MemAvailable:"), "{mem}");
        assert!(
            mem.contains("memory.current") || mem.contains("memory.usage_in_bytes"),
            "cgroup usage missing: {mem}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn drill_fsck_passes_with_read_only_pack_dir() {
        use std::os::unix::fs::PermissionsExt;
        let own = Own::new("ro-pack");
        let (unpacked, heads, mirror) = bundle_chain(&own);
        restore_repo("oge.git", &unpacked, &heads, &mirror).unwrap();
        let pack_dir = mirror.join("objects/pack");
        fs::set_permissions(&pack_dir, fs::Permissions::from_mode(0o555)).unwrap();
        let result = run_fsck(&mirror);
        // Restore owner write so Own::drop can remove the scratch tree.
        fs::set_permissions(&pack_dir, fs::Permissions::from_mode(0o755)).unwrap();
        result.expect("read-only pack directory does not stop a read-only fsck");
    }

    #[cfg(unix)]
    #[test]
    fn drill_fsck_does_not_hide_a_corrupt_pack_and_attaches_diagnostics() {
        use std::os::unix::fs::PermissionsExt;
        let own = Own::new("corrupt-pack");
        let (unpacked, heads, mirror) = bundle_chain(&own);
        restore_repo("oge.git", &unpacked, &heads, &mirror).unwrap();

        let pack = first_pack(&mirror);
        let mut perms = fs::metadata(&pack).unwrap().permissions();
        perms.set_mode(0o644);
        fs::set_permissions(&pack, perms).unwrap();
        let file = fs::OpenOptions::new().write(true).open(&pack).unwrap();
        file.set_len(32).unwrap();
        drop(file);

        let err = fsck_restored_mirror(&mirror, Duration::ZERO)
            .expect_err("a genuinely truncated pack must fail both attempts");
        assert!(err.contains("first attempt"), "retry not reported: {err}");
        assert!(err.contains("retry"), "retry not reported: {err}");
        assert!(err.contains("objects/pack"), "pack listing missing: {err}");
        assert!(
            err.contains("count-objects"),
            "count-objects missing: {err}"
        );
        assert!(err.contains("memory"), "memory diagnostics missing: {err}");
        assert!(
            err.chars().count() <= super::FSCK_ERROR_MAX_CHARS + 200,
            "error must stay bounded ({} chars)",
            err.chars().count()
        );
    }
}

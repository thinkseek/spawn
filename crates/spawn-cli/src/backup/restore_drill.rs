//! `spawn backup restore-drill`: the transcript archive and the mission
//! repositories restored from R2 into scratch, and compared with live
//! (core (ii); sync/recovery.md's two "NONE" rows).
//!
//! `spawn backup verify` proves the newest bundle opens: its manifest, its
//! file sizes, its git bundles' heads. This proves the backup gives the
//! resources back. It takes the newest stored bundle and the chain of
//! increments back to its full bundle (each record's `base_event_id`), and
//! applies them in order into a scratch directory of its own:
//!
//! - every transcript slice at its offset (a whole file at offset 0, an
//!   append at the size the chain has restored so far), each file then the
//!   size the newest record names for it;
//! - every mission source as a `git clone --mirror` of its full bundle, each
//!   increment's bundle fetched on top, its refs set to the newest record's
//!   heads and `git fsck --full` run on it (every object read whole).
//!
//! `--only missions` (objective 186) drills the mission repositories alone:
//! from each bundle it unpacks by name only `manifest.json` and the files
//! directly under `repos/`, never a transcript, and records
//! `backup.drilled.missions` alone. The bundle is never written in the
//! clear: gpg decrypts the stored ciphertext into a pipe, and the stream is
//! hashed on its way through the decompressor its magic names into tar,
//! twice: `tar -t` first, whose sha256 must be the record's before anything
//! is extracted, then `tar -x` of the names chosen from that listing, whose
//! sha256 must be the same. A run killed part way leaves the ciphertext,
//! the list of names and what it has extracted: no transcript.
//!
//! `--only controllers` (objective 198, [`controllers`]) checks that each
//! live controller an open or active mission's gate names, current and
//! previous, is `git archive` of its commit from the live source, and
//! records one `backup.drilled.controllers` per controller. It also
//! (objective 199) restores those sources from the newest bundle chain
//! through the same pipe as `--only missions` (the manifest and `repos/*`
//! alone, never a transcript: [`restore_sources`]) and checks that the
//! newest commit of each controller's history the backup holds extracts
//! from the restored mirror as from the live source.
//!
//! `--only transcripts` (objective 200) drills the transcript archive
//! alone, through the same pipe: from each bundle it unpacks by name only
//! `manifest.json` and the files under `transcripts/` (no directory, no
//! empty, `.` or `..` part, no name tar had to quote), never a repository
//! bundle, and each unpacked tree must hold only directories and regular
//! files (a symlink in a bundle is never followed). The chain's slices are
//! restored into the drill's folder and each file is judged by the newest
//! record alone: the size it names and its sha256 in `transcripts.sha256`
//! (a record bundled before objective 149 names none, and fails). Nothing
//! live is read: the archive, `~/.claude` and every path outside the folder
//! stay unopened. Before anything is fetched it refuses (exit 2, nothing
//! recorded, nothing made) when the chain's ciphertext and slices and the
//! newest record's files, counted from the records, would leave the
//! folder's file system under `SPAWN_BACKUP_DRILL_FLOOR_MB` (default 40960,
//! 40 GB). It records `backup.drilled.transcripts` alone; its folder is
//! removed, after the identity check below, only when everything in it is
//! a directory or a regular file, else the drill fails and the folder is
//! left, said.
//!
//! `--only sync` (objective 217, [`sync`]) drills the fleet's notes folder
//! alone, through the same chain, key rules and pipe: from each bundle it
//! unpacks by name only `manifest.json`, `sync/manifest.json` and the files
//! under `sync/files/`, never a transcript slice or a repository bundle.
//! Each link's notes manifest must be its record's sha256, every file of
//! the newest manifest is restored under the drill's `sync/` from the
//! newest link that took it, at the newest manifest's size and sha256 (a
//! newest record with no notes part, or a dropped one, cannot be
//! restored); then the folder the newest record names is compared with it,
//! read only, against the newest bundle's start (its manifest's
//! `created_at_ms`): changed, removed, made, moved or copied since is
//! expected, other bytes with an earlier mtime or an older file whose
//! bytes the backup lacks under any path is a mismatch. Its folder is plain only, never under the notes folder (exit
//! 2), and the floor counts each link's ciphertext and taken notes and the
//! newest record's notes bytes. It records `backup.drilled.sync` alone, in
//! the drill record's shape.
//!
//! Each restored transcript is first judged against the newest record
//! itself (objective 149): `transcripts.sha256` names the sha256 of every
//! window file as bundled, so a restored file whose sha256 is not the
//! record's, or a file the record sizes without one, is a mismatch, and the
//! drill says "<n> of <m> files as the newest record's sha256". A record
//! bundled before 149 names no map: that is said, and its files are judged
//! against live only, with no mismatch of the record's own.
//!
//! Then each is compared with live, read-only:
//!
//! - a transcript file is the same size and sha256 as the live one, or the
//!   live one is longer and its first bytes are the restored file (it grew
//!   since the bundle: expected). A live file the backup lacks was made
//!   after the bundle (expected), or was last written before the bundle's
//!   window (`SPAWN_BACKUP_TRANSCRIPT_DAYS`): in no bundle, so with no
//!   off-host copy once the bundles that held it expire, said apart and
//!   counted, not a failure (the window is the owner's question). Anything
//!   else is a mismatch: a live file shorter than its restored copy, with
//!   other bytes, gone, or written within the window and not in the backup;
//! - a ref is at the same commit as live, or live moved it to a descendant
//!   (newer: expected); a live ref the backup lacks was made since, and a
//!   restored ref live no longer has was removed since (both said, both
//!   expected). A live ref at a commit that does not descend from the
//!   restored one is a mismatch. Each restored head is first read through
//!   the history rewrite's commit map (objective 178), so a head bundled
//!   before the rewrite is compared by its new id; a head the rewrite
//!   dropped is said on its own line and counted on the source's, never a
//!   failure; a head in neither the map nor live is an "unknown commit": it
//!   fails the drill (counted in the record's `mismatches`), never as a
//!   mismatch.
//!
//! One summary line per resource, then the verdict: exit 0 when nothing
//! older than the bundle differs, 1 on any such mismatch (or a backup that
//! cannot be restored: a broken chain, a sha256 that is not the record's), 2
//! when the drill cannot run.
//!
//! Once it ran (exit 0 or 1) it records its verdict per resource through
//! `spawn_backup_record` (objective 104): `backup.drilled.transcripts` and
//! `backup.drilled.missions`, each exactly `{type, ok, reason, bundle,
//! bundle_event_id, mismatches, duration_ms}`: the newest stored bundle's
//! key and record, that resource's count of mismatches older than it, ok
//! with reason "" when it has none, else a reason of at most 500
//! characters. A backup that cannot be restored (a broken chain included)
//! fails both, with its reason and no count. A drill that cannot run (exit
//! 2) records nothing; a record the store refuses is said and exits 2. The
//! Core lines recovery rows read them (`record`). Otherwise it writes
//! nothing live: no lock, git and the files read only.
//!
//! The chain is read with the key its records name (objective 114): every
//! link must name the newest link's key (a chain that crosses keys cannot
//! be restored, exit 1), and each object's `x-amz-meta-spawn-seal` must say
//! it too (absent: k1). A link whose `sealed_with` is not a key name, or a
//! chain key whose file is not on this host, fails both resources with that
//! reason, exit 2. The key file is given to gpg by path (mode 600) and
//! nothing of it is printed; a refused name is never echoed. The scratch
//! directory is made with mode 700 under `--into`
//! (default `/data/tmp`), which may not be under `$HOME`, `$SPAWN_LIVE` or
//! the workspace root; it is removed at the end (kept with `--keep`), and
//! only once it is checked to be the directory this run made.
//!
//! deploy/systemd/spawn-backup-restore-drill.{service,timer} run it daily
//! (05:30) with the bundle unit's environment, so it reads the bundle
//! records from, and records into, the store the bundle writes to. The
//! removal above is by name after a check: until objective 149b empties
//! the directory through the fd held from its creation, the drill runs
//! only by hand, attended, and the timer is not installed
//! (deploy/backup/README.md).

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::time::{Instant, SystemTime};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::{
    BundleRecord, Key, Settings, bundle_compression, bundle_records, decompress_bundle,
    decrypt_with, get_object_bytes, header_value, heads_of, hex, object_key, output, random_hex,
    reading_key, record_key, same_key, sha256_file,
};
use crate::Flags;
use crate::commit_now::CommitNow;
use crate::config::{env_value, open_store};

mod controllers;
mod sync;

/// Where the scratch directory goes when `--into` is not given.
const DEFAULT_PARENT: &str = "/data/tmp";

/// The scratch directory's name starts with this.
const DRILL_PREFIX: &str = "spawn-restore-drill-";

/// How many mismatches are named one by one.
const NAMED: usize = 20;

/// `spawn backup restore-drill [--root <dir>] [--into <dir>] [--keep]
/// [--only missions|controllers|transcripts|sync]`.
pub(super) fn restore_drill(flags: &Flags) -> Result<i32, String> {
    let Some((only, resources)) = resources_of(flags) else {
        return Ok(2);
    };
    let settings = match Settings::from_env(flags) {
        Ok(settings) => settings,
        Err(error) => {
            eprintln!("spawn backup restore-drill: {error}");
            return Ok(super::config_exit_code(&error));
        }
    };
    let parent = match parent_of(flags, &settings) {
        Ok(parent) => parent,
        Err(error) => {
            eprintln!("spawn backup restore-drill: {error}");
            return Ok(2);
        }
    };
    if only == Only::Controllers {
        let live = env_value("SPAWN_LIVE").map_or_else(
            || super::home().join(".local/share/spawn-rsi"),
            PathBuf::from,
        );
        let store = open_store()?;
        return controllers::drill(&store, &settings, &parent, &live);
    }
    let started = Instant::now();
    let store = open_store()?;
    let now_ms = store.now_ms().map_err(|error| error.to_string())?;
    let records = bundle_records(&store, &settings.prefix, now_ms)?;
    let chain = match chain_of(&records) {
        Ok(chain) => chain,
        Err(Chain::None) => {
            eprintln!("spawn backup restore-drill: no backup.bundled record with a stored key");
            return Ok(2);
        }
        Err(Chain::Broken(reason)) => {
            return Ok(unrestorable(&store, &records, &reason, started, resources));
        }
    };
    if let Some(newest) = records.last()
        && newest.event_id != chain[chain.len() - 1].event_id
    {
        println!(
            "restore-drill: the newest bundle record ({}) stored nothing; drilling the newest \
             stored one ({})",
            newest.event_id,
            chain[chain.len() - 1].event_id
        );
    }
    // One key reads the whole chain, and its file must be here.
    let seal = match chain_key(&chain) {
        Ok(name) => match reading_key(&name, "the bundle chain") {
            Ok(seal) => seal,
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
    let newest = chain[chain.len() - 1];
    let (mut code, mut outcomes) = verdicts(result, resources);
    let removed = if flags.switch("keep") {
        println!("restore-drill: kept {}", drill.path().display());
        drill.keep();
        Ok(())
    } else {
        drill.remove()
    };
    if let Err(error) = removed {
        if !matches!(only, Only::Transcripts | Only::Sync) {
            return Err(error);
        }
        code = folder_left(&error, code, &mut outcomes);
    }
    let key = bundle_key(newest);
    let verdict = Verdict {
        key: &key,
        event_id: newest.event_id,
        duration_ms: elapsed_ms(started),
    };
    Ok(record_verdicts(&store, &verdict, &outcomes).unwrap_or(code))
}

/// Why a drill is refused before anything is fetched (exit 2, nothing
/// recorded, nothing made): the notes drill's folder under the notes folder
/// (objective 217), or the transcripts or the notes drill's bytes that would
/// leave its file system under the floor.
fn refused_before_fetch(only: Only, chain: &[&BundleRecord], parent: &Path) -> Option<String> {
    if only == Only::Sync
        && let Some(notes) = sync::named_dir(chain[chain.len() - 1])
        && let Ok(notes) = notes.canonicalize()
        && parent.starts_with(&notes)
    {
        return Some(format!(
            "--into {} is under the notes folder ({}): a drill restores into scratch, never \
             there",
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

/// The transcripts drill's folder left (not plain, or no longer the one
/// made): said, and the drill fails; each passed outcome is failed with
/// `error`. The exit, at least 1.
fn folder_left(error: &str, code: i32, outcomes: &mut [(&'static str, Outcome)]) -> i32 {
    println!("restore-drill: FAILED: {error}");
    for (_, outcome) in outcomes.iter_mut() {
        if matches!(outcome, Outcome::Passed) {
            *outcome = Outcome::Unrestorable(error.to_string());
        }
    }
    code.max(1)
}

/// `--only`'s drill and the resources it proves, its line said; `None`
/// (said) when `--only`'s value is refused: exit 2, nothing recorded.
fn resources_of(flags: &Flags) -> Option<(Only, &'static [&'static str])> {
    let only = match only_of(flags.get("only").as_deref()) {
        Ok(only) => only,
        Err(error) => {
            eprintln!("spawn backup restore-drill: {error}");
            return None;
        }
    };
    let resources: &'static [&'static str] = match only {
        Only::Both => &[TRANSCRIPTS, MISSIONS],
        // Its own drill says its line and records its own resource.
        Only::Controllers => &[],
        Only::Missions => {
            println!(
                "restore-drill: --only missions: the mission repositories alone; no transcript \
                 unpacked or restored"
            );
            &[MISSIONS]
        }
        Only::Transcripts => {
            println!(
                "restore-drill: --only transcripts: the transcript archive alone, judged by the \
                 newest record; no repository bundle unpacked, nothing live read"
            );
            &[TRANSCRIPTS]
        }
        Only::Sync => {
            println!(
                "restore-drill: --only sync: the fleet's notes folder alone, restored from the \
                 bundle chain into the drill's own folder and compared read only with the folder \
                 its record names; no transcript or repository bundle unpacked"
            );
            &[sync::SYNC]
        }
    };
    Some((only, resources))
}

/// The free space a transcripts drill must leave on its folder's file
/// system: `SPAWN_BACKUP_DRILL_FLOOR_MB`, in MiB.
const FLOOR_MB: u64 = 40_960;

/// The bytes a transcripts drill writes, from the chain's records alone:
/// each link's ciphertext (`stored_bytes`) and transcript slices
/// (`transcripts.bytes`), and the newest record's files
/// (`transcripts.sizes`), which the chain's slices are restored into.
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
            .fold(0u64, |sum, (_, size)| {
                sum.saturating_add(size.as_u64().unwrap_or(0))
            })
    });
    fetched.saturating_add(restored)
}

/// The refusal, one line naming the floor, when writing `needed` bytes
/// into `parent` with `free` bytes free would leave under `floor_mb` MiB.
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
        "refused: the chain's ciphertext and slices and the newest record's files are {needed} \
         bytes, and {} has {free} bytes free: that would leave it under the floor of {floor_mb} \
         MB (SPAWN_BACKUP_DRILL_FLOOR_MB); nothing fetched",
        parent.display()
    ))
}

/// A drill's bytes (`transcripts_bytes`, or the notes drill's
/// `sync::bytes`) against the free space of `parent`'s file system and the
/// floor.
fn above_floor(needed: u64, parent: &Path) -> Result<(), String> {
    let floor_mb = match env_value("SPAWN_BACKUP_DRILL_FLOOR_MB") {
        None => FLOOR_MB,
        Some(value) => value.trim().parse::<u64>().map_err(|_| {
            "refused: SPAWN_BACKUP_DRILL_FLOOR_MB, the floor, is not a whole number of MB"
                .to_string()
        })?,
    };
    let free = crate::disk::free_bytes(parent)
        .map_err(|error| format!("refused: the floor cannot be checked: {error}"))?;
    floor_refusal(needed, free, floor_mb, parent)
}

/// A drill's result said, and its exit and the outcome of each resource
/// it proves (`resources`): a report's own, or each unrestorable.
fn verdicts(
    result: Result<Report, String>,
    resources: &[&'static str],
) -> (i32, Vec<(&'static str, Outcome)>) {
    match result {
        Ok(report) => (
            said(&report),
            outcomes(&report)
                .into_iter()
                .filter(|(resource, _)| resources.contains(resource))
                .collect(),
        ),
        Err(error) => {
            let reason = format!("the backup cannot be restored: {error}");
            println!("restore-drill: FAILED: {reason}");
            (1, unrestorable_all(resources, &reason))
        }
    }
}

/// Each of `resources` unrestorable, for `reason`.
fn unrestorable_all(resources: &[&'static str], reason: &str) -> Vec<(&'static str, Outcome)> {
    resources
        .iter()
        .map(|resource| (*resource, Outcome::Unrestorable(reason.to_string())))
        .collect()
}

/// The two resources a drill proves, each recorded as `backup.drilled.<name>`.
const TRANSCRIPTS: &str = "transcripts";
const MISSIONS: &str = "missions";

/// What a drill proves: both resources, or one alone (`--only`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Only {
    /// No `--only`: the transcripts and the missions, against live.
    Both,
    /// `--only missions` (objective 186): the mission repositories alone.
    Missions,
    /// `--only transcripts` (objective 200): the transcript archive alone,
    /// judged by the newest record, nothing live read.
    Transcripts,
    /// `--only controllers` (objectives 198 and 199, [`controllers`]): the
    /// live controllers, and their sources restored from the bundle chain;
    /// it records `backup.drilled.controllers` per controller.
    Controllers,
    /// `--only sync` (objective 217, [`sync`]): the fleet's notes folder
    /// restored from the bundle chain and compared with live, read only.
    Sync,
}

/// `--only`'s value: absent, both resources; `missions`, `controllers` or
/// `transcripts`, that one alone. Anything else (`repos`, an empty value)
/// is refused.
pub(super) fn only_of(value: Option<&str>) -> Result<Only, String> {
    match value {
        None => Ok(Only::Both),
        Some(MISSIONS) => Ok(Only::Missions),
        Some(TRANSCRIPTS) => Ok(Only::Transcripts),
        Some(controllers::CONTROLLERS) => Ok(Only::Controllers),
        Some(sync::SYNC) => Ok(Only::Sync),
        Some(_) => Err(
            "--only takes missions, controllers, transcripts or sync (the mission repositories, \
             the live controllers, the transcript archive, the fleet's notes folder)"
                .to_string(),
        ),
    }
}

/// The longest reason a drill record takes (`spawn_backup_record`).
const REASON_CHARS: usize = 500;

/// One resource's outcome.
#[derive(Debug, Clone)]
enum Outcome {
    /// Restored, and nothing older than the bundle differs.
    Passed,
    /// Restored, with this many mismatches; the reason names the first.
    Mismatched(usize, String),
    /// The backup cannot be restored, for this reason.
    Unrestorable(String),
}

/// What every record of one drill names.
struct Verdict<'a> {
    key: &'a str,
    event_id: i64,
    duration_ms: i64,
}

/// A chain that lacks a link: said, and the drilled resources recorded
/// failed against the newest stored record (`chain_of` found one); exit 1,
/// or 2 when the store refused a record.
fn unrestorable(
    store: &spawn_postgres::PostgresStore,
    records: &[BundleRecord],
    reason: &str,
    started: Instant,
    resources: &[&'static str],
) -> i32 {
    let reason = format!("the backup cannot be restored: {reason}");
    fail_both(store, records, &reason, started, 1, resources)
}

/// Each resource the drill proves (both, or the one `--only` names)
/// recorded failed with `reason`, as it is, against the
/// newest stored record; said once. Exit `code`, or 2 when the store
/// refused a record. Called for a chain that cannot be restored (exit 1,
/// through `unrestorable`) and for one that cannot be read (exit 2;
/// objective 114: a link's key name refused, the chain key's file not on
/// this host).
fn fail_both(
    store: &spawn_postgres::PostgresStore,
    records: &[BundleRecord],
    reason: &str,
    started: Instant,
    code: i32,
    resources: &[&'static str],
) -> i32 {
    let reason = reason.to_string();
    println!("restore-drill: FAILED: {reason}");
    let newest = records.iter().rev().find(|record| stored(record));
    let (key, event_id) = newest.map_or((String::new(), 0), |record| {
        (bundle_key(record), record.event_id)
    });
    let verdict = Verdict {
        key: &key,
        event_id,
        duration_ms: elapsed_ms(started),
    };
    record_verdicts(store, &verdict, &unrestorable_all(resources, &reason)).unwrap_or(code)
}

/// Why a chain has no one key to be read with.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum ChainKey {
    /// A link's `sealed_with` is not a key name: the reason names the
    /// record, never the value.
    Refused(String),
    /// Two links name two keys.
    Crossed(String),
}

/// The one key every link of `chain` (oldest first) names, the newest
/// link's (objective 114).
pub(super) fn chain_key(chain: &[&BundleRecord]) -> Result<String, ChainKey> {
    let names = chain
        .iter()
        .map(|link| record_key("backup.bundled", link.event_id, &link.record))
        .collect::<Result<Vec<String>, String>>()
        .map_err(ChainKey::Refused)?;
    let (Some(newest), Some(last)) = (names.last(), chain.last()) else {
        return Err(ChainKey::Crossed("the chain has no link".to_string()));
    };
    match chain.iter().zip(&names).find(|(_, name)| *name != newest) {
        None => Ok(newest.clone()),
        Some((link, name)) => Err(ChainKey::Crossed(format!(
            "the chain crosses keys: bundle {} is sealed with {name}, the newest ({}) with {newest}",
            link.event_id, last.event_id
        ))),
    }
}

/// The report said: its lines, its first mismatches, the verdict; the exit.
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

/// "N mismatch(es)", and " and M unknown commit(s)" when there is one.
fn counted(mismatches: usize, unknown: usize) -> String {
    if unknown == 0 {
        format!("{mismatches} mismatch(es)")
    } else {
        format!("{mismatches} mismatch(es) and {unknown} unknown commit(s)")
    }
}

/// Each resource's outcome from a drill that ran.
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

/// A resource's outcome from its mismatches and its unknown commits
/// (objective 178: a restored head in neither the commit map nor live):
/// none passes; any fails, its count both, its reason each count (an
/// unknown commit never called a mismatch) and the first.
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

/// One `backup.drilled.<resource>` record per outcome (objective 104).
/// `Some(2)` when the store refused one (said on stderr), else `None`.
fn record_verdicts(
    store: &spawn_postgres::PostgresStore,
    verdict: &Verdict<'_>,
    outcomes: &[(&str, Outcome)],
) -> Option<i32> {
    let mut refused = None;
    for (resource, outcome) in outcomes {
        let record = drill_record(resource, outcome, verdict);
        if let Err(error) = store.backup_record(&record) {
            eprintln!(
                "spawn backup restore-drill: backup.drilled.{resource} was not recorded: {error}"
            );
            refused = Some(2);
        }
    }
    refused
}

/// A drill record, exactly `{type, ok, reason, bundle, bundle_event_id,
/// mismatches, duration_ms}`: ok with reason "" when the resource has no
/// mismatch; a backup that cannot be restored counts none.
fn drill_record(resource: &str, outcome: &Outcome, verdict: &Verdict<'_>) -> Value {
    let (ok, reason, mismatches) = match outcome {
        Outcome::Passed => (true, "", 0),
        Outcome::Mismatched(count, reason) => (false, reason.as_str(), *count),
        Outcome::Unrestorable(reason) => (false, reason.as_str(), 0),
    };
    json!({
        "type": format!("backup.drilled.{resource}"),
        "ok": ok,
        "reason": reason.chars().take(REASON_CHARS).collect::<String>(),
        "bundle": verdict.key,
        "bundle_event_id": verdict.event_id,
        "mismatches": mismatches,
        "duration_ms": verdict.duration_ms,
    })
}

/// The scratch directory's parent (`--into`, else [`DEFAULT_PARENT`]),
/// resolved and checked to be under none of `$HOME`, `$SPAWN_LIVE` and the
/// workspace root ([`drill_parent`]).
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
    .filter_map(|(name, path)| Some((name, path?)))
    .collect();
    drill_parent(&parent, &guards)
}

/// The parent of the scratch directory, resolved: an existing directory
/// under none of `guards` (each resolved too, so a symlink into one is
/// refused). A guard that does not exist guards nothing.
pub(super) fn drill_parent(parent: &Path, guards: &[(&str, PathBuf)]) -> Result<PathBuf, String> {
    if !parent.is_absolute() {
        return Err(format!(
            "--into {} is not an absolute path",
            parent.display()
        ));
    }
    let resolved = parent
        .canonicalize()
        .map_err(|error| format!("--into {}: {error}", parent.display()))?;
    if !resolved.is_dir() {
        return Err(format!("--into {} is not a directory", parent.display()));
    }
    for (name, guard) in guards {
        let Ok(guard) = guard.canonicalize() else {
            continue;
        };
        if resolved.starts_with(&guard) {
            return Err(format!(
                "--into {} is under {name} ({}): a drill restores into scratch, never there",
                parent.display(),
                guard.display()
            ));
        }
    }
    Ok(resolved)
}

/// The directory this run made, and what it was when made: it is removed
/// only while it is still that directory.
pub(super) struct DrillDir {
    path: PathBuf,
    parent: PathBuf,
    #[cfg(unix)]
    identity: (u64, u64),
    /// Removed only when every entry under it is a directory or a regular
    /// file (the transcripts drill's, objective 200).
    plain: bool,
    done: bool,
}

impl DrillDir {
    /// A new directory `<parent>/spawn-restore-drill-<pid>-<hex>`, mode 700,
    /// made here (never one that was there).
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
                        .map_err(|error| format!("{}: {error}", path.display()))?;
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
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(format!("{}: {error}", path.display())),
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

    /// Removed only when it holds nothing but directories and regular
    /// files ([`plain_tree`]): anything else is left, and said.
    pub(super) fn plain_only(&mut self) {
        self.plain = true;
    }

    /// Left as it is, for a person to look at.
    fn keep(mut self) {
        self.done = true;
    }

    /// Removed, once checked: its parent is the one it was made in, its
    /// name is a drill's, and it is still the directory made then (not a
    /// symlink, the same device and inode). Anything else is left, and
    /// said.
    pub(super) fn remove(mut self) -> Result<(), String> {
        self.done = true;
        let named = self
            .path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with(DRILL_PREFIX));
        let meta = fs::symlink_metadata(&self.path)
            .map_err(|error| format!("{}: {error}", self.path.display()))?;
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
                .map_err(|error| format!("{error}: the drill folder is left as it is"))?;
        }
        fs::remove_dir_all(&self.path).map_err(|error| format!("{}: {error}", self.path.display()))
    }
}

impl Drop for DrillDir {
    fn drop(&mut self) {
        if !self.done {
            // An error left it before the end: removed with the same checks.
            let left = Self {
                path: self.path.clone(),
                parent: self.parent.clone(),
                #[cfg(unix)]
                identity: self.identity,
                plain: self.plain,
                done: false,
            };
            self.done = true;
            if let Err(error) = left.remove() {
                eprintln!("restore-drill: {error}");
            }
        }
    }
}

/// `root` holds only directories and regular files, read without
/// following anything: else the first other entry, named (a symlink in a
/// bundle is never followed).
pub(super) fn plain_tree(root: &Path) -> Result<(), String> {
    let mut stack = vec![root.to_path_buf()];
    while let Some(directory) = stack.pop() {
        let entries = fs::read_dir(&directory)
            .map_err(|error| format!("{}: {error}", directory.display()))?;
        for entry in entries {
            let entry = entry.map_err(|error| format!("{}: {error}", directory.display()))?;
            let path = entry.path();
            let kind = entry
                .file_type()
                .map_err(|error| format!("{}: {error}", path.display()))?;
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

/// Whether a bundle record stored something (a key in the bucket).
fn stored(record: &BundleRecord) -> bool {
    record.record["keys"]
        .as_array()
        .is_some_and(|keys| !keys.is_empty())
}

/// A bundle record's key in the bucket (its first).
fn bundle_key(record: &BundleRecord) -> String {
    record.record["keys"][0]
        .as_str()
        .unwrap_or_default()
        .to_string()
}

/// The milliseconds since `started`.
fn elapsed_ms(started: Instant) -> i64 {
    i64::try_from(started.elapsed().as_millis()).unwrap_or(i64::MAX)
}

/// Why there is no chain to restore.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Chain {
    /// No record stored anything.
    None,
    /// The newest stored bundle's chain lacks a link.
    Broken(String),
}

/// The newest stored bundle and its bases back to a full one, oldest first.
pub(super) fn chain_of(records: &[BundleRecord]) -> Result<Vec<&BundleRecord>, Chain> {
    let Some(newest) = records.iter().rev().find(|record| stored(record)) else {
        return Err(Chain::None);
    };
    let by_id: BTreeMap<i64, &BundleRecord> = records
        .iter()
        .map(|record| (record.event_id, record))
        .collect();
    let mut chain = vec![newest];
    let mut at = newest;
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

/// What the drill found.
struct Report {
    key: String,
    event_id: i64,
    lines: Vec<String>,
    /// The transcript archive's mismatches.
    transcripts: Vec<String>,
    /// The mission repositories' mismatches.
    missions: Vec<String>,
    /// The mission repositories' restored heads in neither the commit map
    /// nor live (objective 178): they fail the drill, never as mismatches.
    unknown: Vec<String>,
    /// The notes folder's mismatches (`--only sync`, objective 217).
    sync: Vec<String>,
    /// What a passed drill matches: live, or the newest record alone (the
    /// transcripts drill).
    against: &'static str,
}

/// Fetch, check and unpack every bundle of the chain, restore, compare.
/// With `--only missions`, each bundle's manifest and repository bundles
/// alone are unpacked, through a pipe, and the transcripts are neither
/// unpacked nor restored nor compared. With `--only transcripts`, each
/// bundle's manifest and transcript slices alone are unpacked the same way
/// (every drill's unpacked tree plain: [`unpacked_manifest`]), restored into the drill's
/// folder and judged by the newest record alone ([`judge_alone`]); nothing
/// live is read.
fn run(
    store: &spawn_postgres::PostgresStore,
    settings: &Settings,
    chain: &[&BundleRecord],
    seal: &Key,
    drill: &Path,
    only: Only,
) -> Result<Report, String> {
    let newest = chain[chain.len() - 1];
    // A newest bundle with no notes part cannot give the folder back:
    // nothing is fetched.
    if only == Only::Sync
        && let Some(why) = sync::no_part(newest)
    {
        return Err(why);
    }
    let mut unpacked: Vec<(PathBuf, Value)> = Vec::new();
    for (index, record) in chain.iter().enumerate() {
        let here = drill.join(format!("bundle-{index}"));
        fs::create_dir(&here).map_err(|error| format!("{}: {error}", here.display()))?;
        let manifest = match only {
            // `--only controllers` never comes here (its own drill, above).
            Only::Both | Only::Controllers => fetch_bundle(settings, record, seal, &here)?,
            Only::Missions => fetch_members(settings, record, seal, &here, missions_members)?,
            Only::Transcripts => fetch_members(settings, record, seal, &here, transcripts_members)?,
            Only::Sync => fetch_members(settings, record, seal, &here, sync::members)?,
        };
        unpacked.push((here.join("unpacked"), manifest));
    }
    let key = bundle_key(newest);
    let bundle_ms = newest.at_ms;
    let mut lines = Vec::new();
    let mut mismatches = Vec::new();
    let mut missions = Vec::new();
    let chain_text = chain
        .iter()
        .map(|record| {
            format!(
                "{} {}",
                record.record["kind"].as_str().unwrap_or("?"),
                record.event_id
            )
        })
        .collect::<Vec<_>>()
        .join(", ");
    if only == Only::Transcripts {
        lines.push(format!(
            "restore-drill: chain {chain_text}: {} bundle(s) fetched, decrypted in a pipe, \
             sha256 as recorded; manifest.json and transcripts/* alone unpacked",
            chain.len()
        ));
        let restored = drill.join("transcripts");
        fs::create_dir(&restored).map_err(|error| format!("{}: {error}", restored.display()))?;
        restore_transcripts(&unpacked, &restored)?;
        let (judged, found) = judge_alone(&restored, &newest.record["transcripts"])?;
        lines.extend(judged);
        // Everything the drill wrote is plain, or it fails (and its folder
        // is left).
        plain_tree(drill)?;
        return Ok(Report {
            key,
            event_id: newest.event_id,
            lines,
            transcripts: found,
            missions,
            unknown: Vec::new(),
            sync: Vec::new(),
            against: "the newest record",
        });
    }
    if only == Only::Sync {
        lines.push(format!(
            "restore-drill: chain {chain_text}: {} bundle(s) fetched, decrypted in a pipe, \
             sha256 as recorded; manifest.json, sync/manifest.json and sync/files/* alone \
             unpacked",
            chain.len()
        ));
        let restored_dir = drill.join(sync::SYNC);
        fs::create_dir(&restored_dir)
            .map_err(|error| format!("{}: {error}", restored_dir.display()))?;
        let restored = sync::restore(chain, &unpacked, &restored_dir)?;
        lines.push(restored.line());
        // Everything the drill wrote is plain, or it fails (and its folder
        // is left).
        plain_tree(drill)?;
        let live = sync::named_dir(newest).ok_or("the newest record names no notes folder")?;
        // The bundle's start: a file it read was read at or after it.
        let start_ms = unpacked[unpacked.len() - 1].1["created_at_ms"]
            .as_i64()
            .unwrap_or(newest.at_ms);
        let compared = sync::compare(&restored, &live, start_ms);
        lines.push(compared.line(&live));
        return Ok(Report {
            key,
            event_id: newest.event_id,
            lines,
            transcripts: mismatches,
            missions,
            unknown: Vec::new(),
            sync: compared.mismatches,
            against: "live",
        });
    }
    if only == Only::Missions {
        lines.push(format!(
            "restore-drill: chain {chain_text}: {} bundle(s) fetched, decrypted in a pipe, \
             sha256 as recorded; manifest.json and repos/* alone unpacked",
            chain.len()
        ));
        let mut unknown = Vec::new();
        let found = Found {
            lines: &mut lines,
            mismatches: &mut missions,
            unknown: &mut unknown,
        };
        restore_repos(store, &settings.root, newest, &unpacked, drill, found)?;
        return Ok(Report {
            key,
            event_id: newest.event_id,
            lines,
            transcripts: mismatches,
            missions,
            unknown,
            sync: Vec::new(),
            against: "live",
        });
    }
    lines.push(format!(
        "restore-drill: chain {chain_text}: {} bundle(s) fetched, sha256 as recorded, decrypted",
        chain.len()
    ));

    let restored = drill.join("transcripts");
    fs::create_dir(&restored).map_err(|error| format!("{}: {error}", restored.display()))?;
    restore_transcripts(&unpacked, &restored)?;
    let sizes = newest.record["transcripts"]["sizes"]
        .as_object()
        .cloned()
        .unwrap_or_default();
    for (path, size) in &sizes {
        let want = size.as_u64().unwrap_or(0);
        match fs::metadata(restored.join(path)) {
            Ok(meta) if meta.len() == want => {}
            Ok(meta) => mismatches.push(format!(
                "transcripts/{path}: the chain restores {} bytes; the newest record says {want}",
                meta.len()
            )),
            Err(_) => mismatches.push(format!(
                "transcripts/{path}: the newest record names it ({want} bytes); the chain restores none"
            )),
        }
    }
    let (record_line, against_record) = judge_by_record(&restored, &newest.record["transcripts"])?;
    lines.push(record_line);
    mismatches.extend(against_record);
    let window_ms = settings.transcript_days.saturating_mul(86_400_000);
    let live = settings.root.join(".transcripts");
    let transcripts = compare_transcripts(&restored, &live, bundle_ms, window_ms)?;
    lines.push(transcripts.line(&live));
    mismatches.extend(transcripts.mismatches);

    let mut unknown = Vec::new();
    let found = Found {
        lines: &mut lines,
        mismatches: &mut missions,
        unknown: &mut unknown,
    };
    restore_repos(store, &settings.root, newest, &unpacked, drill, found)?;
    Ok(Report {
        key,
        event_id: newest.event_id,
        lines,
        transcripts: mismatches,
        missions,
        unknown,
        sync: Vec::new(),
        against: "live",
    })
}

/// Every mission source of the newest record restored under `drill/repos`
/// and compared with live: a line each, and the mismatches. A source the
/// newest bundle could not read (`missing`) is one: the backup holds none
/// of it. Each restored head is read through the commit map (objective
/// 178): one the rewrite dropped is said on its own line, one in neither
/// the map nor live is an unknown commit.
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
    fs::create_dir(&repos).map_err(|error| format!("{}: {error}", repos.display()))?;
    let newest_repos = newest.record["repos"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    for (index, repo) in newest_repos.iter().enumerate() {
        let Some(source) = repo["source"].as_str() else {
            continue;
        };
        let heads: BTreeMap<String, String> = repo["heads"]
            .as_object()
            .into_iter()
            .flatten()
            .filter_map(|(name, commit)| Some((name.clone(), commit.as_str()?.to_string())))
            .collect();
        let mirror = repos.join(format!("repo-{index}.git"));
        if let Err(error) = restore_repo(source, unpacked, &heads, &mirror) {
            lines.push(format!(
                "restore-drill: missions {source}: not restored: {error}"
            ));
            mismatches.push(format!("{source}: not restored: {error}"));
            continue;
        }
        let prepared = match super::recoverable::prepare_source_for_bundle(store, root, source) {
            Ok(prepared) => prepared,
            Err(error) => {
                lines.push(format!(
                    "restore-drill: missions {source}: {} refs restored; live cannot be read: {error}",
                    heads.len()
                ));
                mismatches.push(format!("{source}: live cannot be read: {error}"));
                continue;
            }
        };
        let live_git_dir = prepared.git_dir();
        let live_heads = match heads_of(live_git_dir) {
            Ok(live_heads) => live_heads,
            Err(error) => {
                lines.push(format!(
                    "restore-drill: missions {source}: {} refs restored; live cannot be read: {error}",
                    heads.len()
                ));
                mismatches.push(format!("{source}: live cannot be read: {error}"));
                continue;
            }
        };
        let refs = compare_refs(
            &heads,
            &live_heads,
            |commit| {
                crate::commit_now::commit_now(store, Path::new(source), commit)
                    .map_err(|error| error.to_string())
            },
            |old, new| descends(live_git_dir, old, new),
        );
        let refs = match refs {
            Ok(refs) => refs,
            Err(error) => {
                lines.push(format!(
                    "restore-drill: missions {source}: {} refs restored; the commit map cannot \
                     be read: {error}",
                    heads.len()
                ));
                mismatches.push(format!("{source}: the commit map cannot be read: {error}"));
                continue;
            }
        };
        lines.push(refs.line(source));
        lines.extend(
            refs.dropped
                .iter()
                .map(|dropped| format!("restore-drill: missions {source}: {dropped}")),
        );
        mismatches.extend(
            refs.mismatches
                .iter()
                .map(|mismatch| format!("{source}: {mismatch}")),
        );
        unknown.extend(refs.unknown.iter().map(|head| format!("{source}: {head}")));
    }
    for source in newest.record["missing"].as_array().into_iter().flatten() {
        mismatches.push(format!(
            "{}: the bundle could not read it, so it holds none of it",
            source.as_str().unwrap_or("?")
        ));
    }
    Ok(())
}

/// The bundle a controllers drill restored from (objective 199): the newest
/// stored one's key and record, or "" and 0 when there is none.
#[derive(Debug, Clone, Default)]
pub(super) struct Bundle {
    pub(super) key: String,
    pub(super) event_id: i64,
}

/// Each source's restored mirror, or why it could not be restored.
pub(super) type Mirrors = BTreeMap<String, Result<PathBuf, String>>;

/// The controllers' sources (objective 199) restored from the newest stored
/// bundle chain into `drill`, as `--only missions` restores the mission
/// repositories: each bundle fetched and unpacked through the pipe
/// ([`fetch_members`] with [`missions_members`]: the manifest and
/// `repos/*` alone, never a transcript), then each of `sources` the newest
/// record names restored as [`restore_repo`] does, into
/// `drill/repos/repo-<n>.git`. A source the newest record does not name is
/// one the backup holds no commit of. The bundle and each source's mirror;
/// or the bundle and why the chain cannot be restored (no stored bundle, a
/// broken chain, its key, a bundle that cannot be fetched or opened).
pub(super) fn restore_sources(
    store: &spawn_postgres::PostgresStore,
    settings: &Settings,
    sources: &BTreeSet<String>,
    drill: &Path,
) -> Result<(Bundle, Mirrors), (Bundle, String)> {
    let now_ms = store
        .now_ms()
        .map_err(|error| (Bundle::default(), error.to_string()))?;
    let records = bundle_records(store, &settings.prefix, now_ms)
        .map_err(|error| (Bundle::default(), error))?;
    let bundle = records
        .iter()
        .rev()
        .find(|record| stored(record))
        .map_or_else(Bundle::default, |record| Bundle {
            key: bundle_key(record),
            event_id: record.event_id,
        });
    let fail = |reason: String| (bundle.clone(), reason);
    let chain = match chain_of(&records) {
        Ok(chain) => chain,
        Err(Chain::None) => {
            return Err(fail(
                "no backup.bundled record with a stored key".to_string(),
            ));
        }
        Err(Chain::Broken(reason)) => return Err(fail(reason)),
    };
    let seal = match chain_key(&chain) {
        Ok(name) => reading_key(&name, "the bundle chain").map_err(fail)?,
        Err(ChainKey::Refused(reason) | ChainKey::Crossed(reason)) => return Err(fail(reason)),
    };
    let mut unpacked: Vec<(PathBuf, Value)> = Vec::new();
    for (index, record) in chain.iter().enumerate() {
        let here = drill.join(format!("bundle-{index}"));
        fs::create_dir(&here).map_err(|error| fail(format!("{}: {error}", here.display())))?;
        let manifest =
            fetch_members(settings, record, &seal, &here, missions_members).map_err(fail)?;
        unpacked.push((here.join("unpacked"), manifest));
    }
    let newest = chain[chain.len() - 1];
    let repos = drill.join("repos");
    fs::create_dir(&repos).map_err(|error| fail(format!("{}: {error}", repos.display())))?;
    let mut mirrors = Mirrors::new();
    for (index, source) in sources.iter().enumerate() {
        let named = newest.record["repos"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|repo| repo["source"].as_str() == Some(source.as_str()));
        let restored = match named {
            None => Err(format!(
                "the newest bundle ({}) holds no repository of {source}",
                bundle.key
            )),
            Some(repo) => {
                let heads: BTreeMap<String, String> = repo["heads"]
                    .as_object()
                    .into_iter()
                    .flatten()
                    .filter_map(|(name, commit)| Some((name.clone(), commit.as_str()?.to_string())))
                    .collect();
                let mirror = repos.join(format!("repo-{index}.git"));
                restore_repo(source, &unpacked, &heads, &mirror).map(|()| mirror)
            }
        };
        mirrors.insert(source.clone(), restored);
    }
    Ok((bundle, mirrors))
}

/// One stored bundle: fetched into `here`, its sha256 the record's (the
/// object's metadata and the decrypted bytes), decompressed by its magic
/// and unpacked into `here/unpacked`; its manifest's kind the record's. It
/// is opened with `seal`, the chain's key, which its object must say too.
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
    fs::remove_file(&encrypted).map_err(|error| format!("{}: {error}", encrypted.display()))?;
    let (tar, compression) = decompress_bundle(here, &raw)?;
    fs::remove_file(&raw).map_err(|error| format!("{}: {error}", raw.display()))?;
    let unpacked = here.join("unpacked");
    fs::create_dir(&unpacked).map_err(|error| format!("{}: {error}", unpacked.display()))?;
    let (ok, _stdout, stderr) = output(
        {
            let mut command = Command::new("tar");
            command.arg("-xf").arg(&tar).arg("-C").arg(&unpacked);
            command
        },
        "tar -xf",
    )?;
    if !ok {
        return Err(format!(
            "{key} is no tar archive ({compression}): {}",
            stderr.trim()
        ));
    }
    fs::remove_file(&tar).map_err(|error| format!("{}: {error}", tar.display()))?;
    unpacked_manifest(key, record, &unpacked)
}

/// One stored bundle's ciphertext fetched into `here/bundle.gpg`: the
/// object's `x-amz-meta-sha256` the record's, its seal `seal`'s. Only the
/// ciphertext is written; the caller decrypts it.
fn fetch_ciphertext(
    settings: &Settings,
    record: &BundleRecord,
    seal: &Key,
    here: &Path,
) -> Result<PathBuf, String> {
    let key = record.record["keys"][0].as_str().unwrap_or_default();
    let expected = record.record["sha256"].as_str().unwrap_or_default();
    let Some((bytes, headers)) = get_object_bytes(settings, key)? else {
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
    let encrypted = here.join("bundle.gpg");
    fs::write(&encrypted, &bytes).map_err(|error| format!("{}: {error}", encrypted.display()))?;
    Ok(encrypted)
}

/// Every drill's way into a bundle's unpacked tree (objective 203): the
/// tree judged first ([`plain_tree`]: only directories and regular files,
/// nothing followed), so nothing of a bundle (its manifest, a transcript
/// slice, a repository bundle) is read before then; then its manifest.
fn unpacked_manifest(key: &str, record: &BundleRecord, unpacked: &Path) -> Result<Value, String> {
    plain_tree(unpacked).map_err(|why| format!("{key}: {why}"))?;
    read_manifest(key, record, unpacked)
}

/// A file's bytes, opened without following a symlink and without waiting
/// (`O_NOFOLLOW | O_NONBLOCK`), and read only when the open file is a
/// regular one: a symlink, a FIFO, a device or a directory is refused,
/// never read nor waited on.
fn read_plain_file(path: &Path) -> Result<Vec<u8>, String> {
    use rustix::fs::{FileType, Mode, OFlags};
    use rustix::io::Errno;
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let fd = rustix::fs::open(path, flags, Mode::empty()).map_err(|error| match error {
        Errno::LOOP => "a symlink, never followed".to_string(),
        Errno::NOENT => "not in the bundle".to_string(),
        other => other.to_string(),
    })?;
    let stat = rustix::fs::fstat(&fd).map_err(|error| error.to_string())?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
        return Err("not a regular file, never read".to_string());
    }
    let mut bytes = Vec::new();
    fs::File::from(fd)
        .read_to_end(&mut bytes)
        .map_err(|error| error.to_string())?;
    Ok(bytes)
}

/// The manifest unpacked into `unpacked`, read through [`read_plain_file`]
/// (never through a symlink), its kind the record's.
fn read_manifest(key: &str, record: &BundleRecord, unpacked: &Path) -> Result<Value, String> {
    let bytes = read_plain_file(&unpacked.join("manifest.json"))
        .map_err(|why| format!("{key}'s manifest.json: {why}"))?;
    let manifest: Value = serde_json::from_slice(&bytes)
        .map_err(|error| format!("{key}'s manifest.json: {error}"))?;
    let kind = record.record["kind"].as_str().unwrap_or_default();
    if manifest["kind"].as_str() != Some(kind) {
        return Err(format!(
            "{key}'s manifest says {}; its record says {kind:?}",
            manifest["kind"]
        ));
    }
    Ok(manifest)
}

/// One stored bundle for `--only missions` (objective 186) or `--only
/// transcripts` (objective 200): its ciphertext fetched into `here` as
/// `fetch_bundle` does, then never decrypted to a file. The decrypted
/// stream goes through a pipe into `tar -t`, and its sha256 must be the
/// record's before anything is extracted; the names `choose` takes from
/// that listing (`missions_members`: the manifest and the files directly
/// under `repos/`; `transcripts_members`: the manifest and the files under
/// `transcripts/`) are written to `here/names`, and a second
/// stream goes into `tar -x` of those names alone into `here/unpacked`, its
/// sha256 the same. The manifest's kind is then the record's.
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
    let members = choose(&listed.stdout).map_err(|error| format!("{key}: {error}"))?;
    let names = here.join("names");
    let mut text = String::new();
    for member in &members {
        text.push_str(member);
        text.push('\n');
    }
    fs::write(&names, text).map_err(|error| format!("{}: {error}", names.display()))?;
    let unpacked = here.join("unpacked");
    fs::create_dir(&unpacked).map_err(|error| format!("{}: {error}", unpacked.display()))?;
    let mut extract = Command::new("tar");
    extract
        .args(["-xf", "-", "-C"])
        .arg(&unpacked)
        .args(["--no-wildcards", "--verbatim-files-from", "-T"])
        .arg(&names);
    let extracted = stream_into_tar(seal, &encrypted, extract)?;
    extracted.judge(key, expected, "tar -x")?;
    fs::remove_file(&encrypted).map_err(|error| format!("{}: {error}", encrypted.display()))?;
    fs::remove_file(&names).map_err(|error| format!("{}: {error}", names.display()))?;
    unpacked_manifest(key, record, &unpacked)
}

/// What a bundle's listing names that `--only missions` extracts: the
/// manifest and each file directly under `repos/`, as listed (`./` and
/// all), once each; never a transcript slice, a deeper path, a directory,
/// `.` or `..`, nor a name tar had to quote. A listing without the manifest
/// is refused: an empty list of names would make `tar -x` extract every
/// member.
pub(super) fn missions_members(listing: &str) -> Result<Vec<String>, String> {
    members_of(listing, |name| {
        name.strip_prefix("repos/")
            .is_some_and(|file| plain_part(file) && !file.contains('/'))
    })
}

/// What a bundle's listing names that `--only transcripts` extracts: the
/// manifest and each file under `transcripts/`, at any depth, as listed,
/// once each; never a repository bundle, a directory (a name ending in
/// `/`), a name with an empty, `.` or `..` part, nor a name tar had to
/// quote. A listing without the manifest is refused.
pub(super) fn transcripts_members(listing: &str) -> Result<Vec<String>, String> {
    members_of(listing, |name| {
        name.strip_prefix("transcripts/")
            .is_some_and(|file| file.split('/').all(plain_part))
    })
}

/// A part of a member's name as taken: not empty, `.` or `..`, and nothing
/// tar quotes (a backslash, a control character).
fn plain_part(part: &str) -> bool {
    !part.is_empty()
        && part != "."
        && part != ".."
        && !part.contains('\\')
        && !part.chars().any(char::is_control)
}

/// The manifest and the names `wanted` takes (each without its leading
/// `./`), as listed, once each; refused without the manifest.
fn members_of(listing: &str, wanted: impl Fn(&str) -> bool) -> Result<Vec<String>, String> {
    let mut members: Vec<String> = Vec::new();
    let mut manifest = false;
    for line in listing.lines() {
        let name = line.strip_prefix("./").unwrap_or(line);
        let wanted = if name == "manifest.json" {
            manifest = true;
            true
        } else {
            wanted(name)
        };
        if wanted && !members.iter().any(|member| member == line) {
            members.push(line.to_string());
        }
    }
    if !manifest {
        return Err("the bundle lists no manifest.json".to_string());
    }
    Ok(members)
}

/// One step of a stream: whether it exited 0, and its stderr.
struct Ran {
    ok: bool,
    stderr: String,
}

/// A decrypted stream run through tar: its sha256, what its magic said it
/// is, what each step said, and tar's stdout.
struct Streamed {
    sha256: String,
    compression: &'static str,
    gpg: Ran,
    decompressor: Option<(&'static str, Ran)>,
    tar: Ran,
    stdout: String,
}

impl Streamed {
    /// The stream judged: gpg opened it, its sha256 is `expected`, then the
    /// decompressor and tar (`what`) read it.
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

/// A reader drained on a thread of its own.
fn drain<R: Read + Send + 'static>(reader: Option<R>) -> std::thread::JoinHandle<Vec<u8>> {
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        if let Some(mut reader) = reader {
            let _ = reader.read_to_end(&mut bytes);
        }
        bytes
    })
}

/// A drained reader's bytes, as text.
fn drained(handle: std::thread::JoinHandle<Vec<u8>>) -> String {
    String::from_utf8_lossy(&handle.join().unwrap_or_default()).into_owned()
}

/// The children of one stream, killed and reaped if it stops part way.
struct Running(Vec<Child>);

impl Drop for Running {
    fn drop(&mut self) {
        for child in &mut self.0 {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// gpg decrypting `encrypted` to its stdout, a pipe: never to a file.
fn start_gpg(seal: &Key, encrypted: &Path) -> Result<Child, String> {
    Command::new("gpg")
        .args([
            "--batch",
            "--quiet",
            "--no-tty",
            "--pinentry-mode",
            "loopback",
            "--no-symkey-cache",
        ])
        .arg("--passphrase-file")
        .arg(&seal.file)
        .arg("--decrypt")
        .arg(encrypted)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| format!("gpg: {error}"))
}

/// The decompressor `compression` names (none for a plain tar) and `tar`
/// after it, started into `running`: the pipe the stream is written to,
/// and the drained stderr of each and tar's stdout.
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
    let mut sink = None;
    let mut decompressor = None;
    if let Some((name, arguments)) = program {
        let mut child = Command::new(name)
            .args(arguments)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|error| format!("{name}: {error}"))?;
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
        .map_err(|error| format!("tar: {error}"))?;
    if sink.is_none() {
        sink = child.stdin.take();
    }
    let stdout = drain(child.stdout.take());
    let stderr = drain(child.stderr.take());
    running.0.push(child);
    Ok(TarPipes {
        sink,
        decompressor,
        stdout,
        stderr,
    })
}

/// Bytes written on to the next step while it reads; once it stops (a
/// broken pipe) nothing more is written to it, and the stream is still
/// read through and hashed.
fn feed(sink: &mut Option<ChildStdin>, bytes: &[u8]) {
    if let Some(pipe) = sink
        && pipe.write_all(bytes).is_err()
    {
        *sink = None;
    }
}

/// `encrypted` decrypted by gpg into a pipe, never a file: the stream
/// hashed as it passes, decompressed by the program its magic names (zstd,
/// gzip, or none) and fed into `tar`, whose stdout is kept. Nothing is
/// judged here (`Streamed::judge`).
fn stream_into_tar(seal: &Key, encrypted: &Path, tar: Command) -> Result<Streamed, String> {
    let mut running = Running(Vec::new());
    let mut gpg = start_gpg(seal, encrypted)?;
    let plain = gpg.stdout.take();
    let gpg_err = drain(gpg.stderr.take());
    running.0.push(gpg);
    let mut plain = plain.ok_or("gpg: no stdout")?;
    let mut head = Vec::with_capacity(4);
    (&mut plain)
        .take(4)
        .read_to_end(&mut head)
        .map_err(|error| format!("gpg: {error}"))?;
    let compression = bundle_compression(&head);
    let pipes = start_tar(compression, tar, &mut running)?;
    let mut sink = pipes.sink;
    let mut hasher = Sha256::new();
    hasher.update(&head);
    feed(&mut sink, &head);
    let mut buffer = vec![0_u8; 64 * 1024];
    loop {
        let read = match plain.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => read,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(format!("gpg: {error}")),
        };
        hasher.update(&buffer[..read]);
        feed(&mut sink, &buffer[..read]);
    }
    drop(sink);
    drop(plain);
    let mut statuses = Vec::new();
    for mut child in std::mem::take(&mut running.0) {
        statuses.push(
            child
                .wait()
                .map_err(|error| format!("wait: {error}"))?
                .success(),
        );
    }
    let ok = |index: usize| statuses.get(index).copied().unwrap_or(false);
    let decompressor = pipes.decompressor.map(|(name, stderr)| {
        (
            name,
            Ran {
                ok: ok(1),
                stderr: drained(stderr),
            },
        )
    });
    Ok(Streamed {
        sha256: hex(&hasher.finalize()),
        compression,
        gpg: Ran {
            ok: ok(0),
            stderr: drained(gpg_err),
        },
        decompressor,
        tar: Ran {
            ok: ok(statuses.len().saturating_sub(1)),
            stderr: drained(pipes.stderr),
        },
        stdout: drained(pipes.stdout),
    })
}

/// A path the manifest names, as a relative path with no `..`: what a
/// restore may write under its own directory.
fn relative(path: &str) -> Option<PathBuf> {
    let path = Path::new(path);
    path.components()
        .all(|component| matches!(component, Component::Normal(_)))
        .then(|| path.to_path_buf())
        .filter(|path| !path.as_os_str().is_empty())
}

/// Every transcript slice of the chain, in order, into `restored`: a slice
/// at offset 0 is the whole file, any other an append at exactly the size
/// restored so far.
fn restore_transcripts(unpacked: &[(PathBuf, Value)], restored: &Path) -> Result<(), String> {
    for (directory, manifest) in unpacked {
        for entry in manifest["transcripts"].as_array().into_iter().flatten() {
            let named = entry["path"].as_str().unwrap_or_default();
            let path = relative(named)
                .ok_or_else(|| format!("the manifest names the transcript path {named:?}"))?;
            let offset = entry["offset"].as_u64().unwrap_or(0);
            let source = directory.join("transcripts").join(&path);
            let target = restored.join(&path);
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent)
                    .map_err(|error| format!("{}: {error}", parent.display()))?;
            }
            let mut out = if offset == 0 {
                File::create(&target)
            } else {
                let held = fs::metadata(&target).map_or(0, |meta| meta.len());
                if held != offset {
                    return Err(format!(
                        "transcripts/{named}: an increment appends at {offset}, but the chain \
                         restored {held} bytes before it"
                    ));
                }
                OpenOptions::new().append(true).open(&target)
            }
            .map_err(|error| format!("{}: {error}", target.display()))?;
            let mut input = File::open(&source)
                .map_err(|_| format!("the bundle holds no transcripts/{named}"))?;
            std::io::copy(&mut input, &mut out)
                .map_err(|error| format!("{}: {error}", target.display()))?;
            out.flush()
                .map_err(|error| format!("{}: {error}", target.display()))?;
        }
    }
    Ok(())
}

/// The transcript archive restored and live, compared.
#[derive(Debug, Default)]
pub(super) struct Transcripts {
    pub(super) restored: u64,
    pub(super) restored_bytes: u64,
    /// Same size and sha256.
    pub(super) same: u64,
    /// Live is longer, and begins with the restored bytes.
    pub(super) grown: u64,
    /// Live only, made since the bundle.
    pub(super) new: u64,
    /// Live only, last written before the bundle's window: in no bundle.
    pub(super) outside: u64,
    pub(super) outside_bytes: u64,
    pub(super) mismatches: Vec<String>,
}

impl Transcripts {
    fn line(&self, live: &Path) -> String {
        format!(
            "restore-drill: transcripts: {} files ({} bytes) restored; against {}: {} the same, \
             {} grown since (their start the same), {} new since the bundle, {} in no bundle \
             (last written before its window, {} bytes: no off-host copy once older bundles \
             expire), {} mismatch(es)",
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

/// Every regular file under `root`, relative, sorted.
fn files_under(root: &Path) -> Result<Vec<PathBuf>, String> {
    let mut files = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(directory) = stack.pop() {
        let entries = match fs::read_dir(&directory) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(format!("{}: {error}", directory.display())),
        };
        for entry in entries {
            let entry = entry.map_err(|error| format!("{}: {error}", directory.display()))?;
            let kind = entry
                .file_type()
                .map_err(|error| format!("{}: {error}", entry.path().display()))?;
            if kind.is_dir() {
                stack.push(entry.path());
            } else if kind.is_file()
                && let Ok(path) = entry.path().strip_prefix(root)
            {
                files.push(path.to_path_buf());
            }
        }
    }
    files.sort();
    Ok(files)
}

/// The restored transcripts judged against the newest record's own
/// `transcripts.sha256` (objective 149), before live is looked at: its
/// line, and a mismatch for each restored file whose sha256 is not the one
/// the record names, and for each file the record sizes without a sha256.
/// A file the chain did not restore is the size check's mismatch, not this
/// one's. A record bundled before 149 names no map: said, no mismatch, and
/// the files are judged against live only.
pub(super) fn judge_by_record(
    restored: &Path,
    transcripts: &Value,
) -> Result<(String, Vec<String>), String> {
    let Some(hashes) = transcripts["sha256"].as_object() else {
        return Ok((
            "restore-drill: transcripts: the newest record names no per-file sha256 \
             (bundled before objective 149): judged against live only"
                .to_string(),
            Vec::new(),
        ));
    };
    let sizes = transcripts["sizes"]
        .as_object()
        .cloned()
        .unwrap_or_default();
    let mut same = 0usize;
    let mut mismatches = Vec::new();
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

/// The restored transcripts judged by the newest record alone (`--only
/// transcripts`, objective 200), nothing live read: its lines (the files
/// and bytes restored, and "<k> of <n> files as the newest record's
/// sha256") and a mismatch for each file the record names that is not
/// restored at its size and its sha256 in `transcripts.sha256`. A record
/// bundled before objective 149 names no sha256: that fails each file. A
/// path the record names that is not a plain relative one is a mismatch,
/// never opened.
pub(super) fn judge_alone(
    restored: &Path,
    transcripts: &Value,
) -> Result<(Vec<String>, Vec<String>), String> {
    let files = files_under(restored)?;
    let mut bytes = 0u64;
    for file in &files {
        let path = restored.join(file);
        let meta = fs::metadata(&path).map_err(|error| format!("{}: {error}", path.display()))?;
        bytes = bytes.saturating_add(meta.len());
    }
    let mut lines = vec![format!(
        "restore-drill: transcripts: {} files ({bytes} bytes) restored into the drill's own \
         folder; judged by the newest record alone, nothing live read",
        files.len()
    )];
    let sizes = transcripts["sizes"]
        .as_object()
        .cloned()
        .unwrap_or_default();
    let hashes = transcripts["sha256"].as_object();
    if hashes.is_none() {
        lines.push(
            "restore-drill: transcripts: the newest record names no per-file sha256 (bundled \
             before objective 149): no file can be judged by it"
                .to_string(),
        );
    }
    let mut same = 0usize;
    let mut mismatches = Vec::new();
    for (named, size) in &sizes {
        let want_size = size.as_u64().unwrap_or(0);
        let Some(path) = relative(named) else {
            mismatches.push(format!(
                "the newest record names the transcript path {named:?}"
            ));
            continue;
        };
        let Some(want) = hashes
            .and_then(|hashes| hashes.get(named))
            .and_then(Value::as_str)
        else {
            mismatches.push(format!(
                "transcripts/{named}: the newest record sizes it ({want_size} bytes) and names \
                 no sha256"
            ));
            continue;
        };
        let file = restored.join(path);
        match fs::symlink_metadata(&file) {
            Ok(meta) if meta.is_file() && meta.len() == want_size => {}
            Ok(meta) if meta.is_file() => {
                mismatches.push(format!(
                    "transcripts/{named}: the chain restores {} bytes; the newest record says \
                     {want_size}",
                    meta.len()
                ));
                continue;
            }
            _ => {
                mismatches.push(format!(
                    "transcripts/{named}: the newest record names it ({want_size} bytes); the \
                     chain restores none"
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

/// The sha256 of a file's first `bytes` bytes: the drill's look at live, and
/// the bundle's record of each transcript as bundled (objective 149).
pub(super) fn sha256_prefix(path: &Path, bytes: u64) -> Result<String, String> {
    let file = File::open(path).map_err(|error| format!("{}: {error}", path.display()))?;
    let mut reader = file.take(bytes);
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 1 << 16];
    loop {
        let read = reader
            .read(&mut buffer)
            .map_err(|error| format!("{}: {error}", path.display()))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hex(&hasher.finalize()))
}

fn millis(time: std::io::Result<SystemTime>) -> Option<i64> {
    let elapsed = time.ok()?.duration_since(SystemTime::UNIX_EPOCH).ok()?;
    i64::try_from(elapsed.as_millis()).ok()
}

/// The restored archive against live (read only). `bundle_ms` is when the
/// newest bundle was recorded, `window_ms` its transcript window.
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
        let size = fs::metadata(&ours)
            .map_err(|error| format!("{}: {error}", ours.display()))?
            .len();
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
        let want = sha256_file(&ours)?;
        if sha256_prefix(&theirs, size)? != want {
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
        let meta = fs::metadata(live.join(&path))
            .map_err(|error| format!("{}: {error}", live.join(&path).display()))?;
        let modified = millis(meta.modified()).unwrap_or(i64::MAX);
        // Its birth when the filesystem has one: a file made before the
        // bundle and written since is no new one.
        let born = millis(meta.created()).unwrap_or(modified);
        if born >= bundle_ms {
            out.new += 1;
        } else if modified < bundle_ms.saturating_sub(window_ms) || modified >= bundle_ms {
            // Not written within the window when the bundle ran (or written
            // only since, after a pause longer than the window): no bundle
            // of the chain was to hold it.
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

/// A git command for the drill's own repositories and the read-only looks
/// at live ones: the controller's (the C locale, the allowed protocols).
fn git() -> Command {
    crate::sources::controller_git()
}

fn run_git(mut command: Command, what: &str) -> Result<String, String> {
    let (ok, stdout, stderr) = output(
        {
            command.env("GIT_TERMINAL_PROMPT", "0");
            command
        },
        what,
    )?;
    if ok {
        Ok(stdout)
    } else {
        Err(format!("{what}: {}", stderr.trim()))
    }
}

/// One source restored into `mirror`: a `git clone --mirror` of its bundle
/// in the chain's full bundle, each increment's bundle fetched on top, its
/// refs then exactly `heads` (the newest record's), and its objects
/// whole and connected (`git fsck --full`: every object read).
fn restore_repo(
    source: &str,
    unpacked: &[(PathBuf, Value)],
    heads: &BTreeMap<String, String>,
    mirror: &Path,
) -> Result<(), String> {
    let mut bundles: Vec<PathBuf> = Vec::new();
    for (directory, manifest) in unpacked {
        let entry = manifest["repos"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|repo| repo["source"].as_str() == Some(source));
        if let Some(file) = entry.and_then(|repo| repo["file"].as_str()) {
            let file = relative(file)
                .ok_or_else(|| format!("the manifest names the bundle file {file:?}"))?;
            bundles.push(directory.join(file));
        }
    }
    if heads.is_empty() {
        let mut init = git();
        init.args(["init", "-q", "--bare"]).arg(mirror);
        run_git(init, "git init --bare")?;
        return Ok(());
    }
    let Some((first, rest)) = bundles.split_first() else {
        return Err("no bundle of the chain holds it".to_string());
    };
    let mut clone = git();
    clone
        .args(["clone", "-q", "--mirror"])
        .arg(first)
        .arg(mirror);
    run_git(clone, "git clone --mirror")?;
    for bundle in rest {
        let mut fetch = git();
        fetch
            .arg("--git-dir")
            .arg(mirror)
            .args(["fetch", "-q"])
            .arg(bundle)
            .arg("+refs/*:refs/*");
        run_git(fetch, "git fetch (an increment's bundle)")?;
    }
    let listed = run_git(
        {
            let mut command = git();
            command
                .arg("--git-dir")
                .arg(mirror)
                .args(["for-each-ref", "--format=%(refname)"]);
            command
        },
        "git for-each-ref",
    )?;
    for name in listed.lines().filter(|name| !heads.contains_key(*name)) {
        let mut delete = git();
        delete
            .arg("--git-dir")
            .arg(mirror)
            .args(["update-ref", "-d", name]);
        run_git(delete, "git update-ref -d")?;
    }
    for (name, commit) in heads {
        let mut update = git();
        update
            .arg("--git-dir")
            .arg(mirror)
            .args(["update-ref", name, commit]);
        run_git(update, "git update-ref").map_err(|error| {
            format!("{name} at {commit}: the restored objects lack it ({error})")
        })?;
    }
    let mut fsck = git();
    // --full: every object read whole, not only the links between them.
    fsck.arg("--git-dir")
        .arg(mirror)
        .args(["fsck", "--full", "--no-dangling", "--no-progress"]);
    run_git(fsck, "git fsck --full")?;
    Ok(())
}

/// Whether live's `new` descends from `old` (or is it), asked of the live
/// repository read-only.
fn descends(source: &str, old: &str, new: &str) -> bool {
    git()
        .args(["-C", source, "merge-base", "--is-ancestor", old, new])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

/// Where [`restore_repos`] puts what it finds: the report's lines, the
/// mismatches and the unknown commits.
struct Found<'a> {
    lines: &'a mut Vec<String>,
    mismatches: &'a mut Vec<String>,
    unknown: &'a mut Vec<String>,
}

/// One source's refs restored and live, compared.
#[derive(Debug, Default)]
pub(super) struct Refs {
    pub(super) restored: usize,
    pub(super) same: usize,
    pub(super) newer: usize,
    pub(super) added: usize,
    pub(super) removed: usize,
    pub(super) mismatches: Vec<String>,
    /// Heads whose commit the history rewrite dropped (the commit map names
    /// no new commit): said, never a failure; nothing of an empty commit is
    /// lost.
    pub(super) dropped: Vec<String>,
    /// Heads in neither the commit map nor live: a failure, as "unknown
    /// commit", never a mismatch.
    pub(super) unknown: Vec<String>,
}

impl Refs {
    fn line(&self, source: &str) -> String {
        let mut line = format!(
            "restore-drill: missions {source}: {} refs restored (clone --mirror, fsck --full clean); \
             against live: {} the same, {} moved on since (descendants), {} added since, {} \
             removed since, {} mismatch(es)",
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

/// The restored refs against live's (`refs/heads` and `refs/tags`): each
/// restored head read through `now` (the commit map, then live:
/// [`crate::commit_now::commit_now`]; objective 178), then compared with
/// live, `descends(old, new)` asked of live. Mapped to live's commit is the
/// same, one live moved past is newer; only a commit live holds can be a
/// mismatch. A dropped head is listed in `dropped`, one in neither the map
/// nor live in `unknown`. An error of `now` (the store's) is the error.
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
            CommitNow::Commit(current) => current,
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
                "{name}: restored at {commit} (now {current}); live is at {live_at}, which does \
                 not descend from it"
            ));
        }
    }
    out.added = live
        .keys()
        .filter(|name| !restored.contains_key(*name))
        .count();
    Ok(out)
}

/// The sentence of a restored head with no commit now.
fn why(now: CommitNow, commit: &str) -> String {
    now.id_or_why("restored at", commit)
        .unwrap_or_else(|why| why)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::disallowed_methods)]
    use super::{
        Chain, ChainKey, DrillDir, Only, Outcome, chain_key, chain_of, compare_refs,
        compare_transcripts, drill_parent, floor_refusal, judge_by_record, missions_members,
        only_of, outcome, sha256_prefix, transcripts_bytes, transcripts_members,
    };
    use crate::backup::BundleRecord;
    use crate::commit_now::CommitNow;
    use serde_json::json;
    use std::collections::BTreeMap;
    use std::fs;
    use std::path::{Path, PathBuf};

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
}

//! `spawn backup restore-drill --only sync` (objective 217): the fleet's
//! notes folder, which each bundle holds since objective 216 (the record's
//! `sync` part, crate::backup::sync_dir), restored from the newest bundle
//! chain into the drill's own folder and compared with the folder, read
//! only.
//!
//! From each link of the chain only `manifest.json`, `sync/manifest.json`
//! and the files under `sync/files/` are unpacked ([`members`]), through
//! the same pipe as `--only transcripts`. Then ([`restore`]):
//!
//! - the newest record must hold the part: one with no `sync` (bundled with
//!   no notes folder set) or a dropped one (`sync.refused`) is a backup
//!   that cannot be restored;
//! - each link with a part: its `sync/manifest.json` must have the sha256
//!   its record names (`sync.manifest_sha256`); a link with no part, or a
//!   dropped one, holds no file;
//! - each file of the newest manifest comes from the newest link whose
//!   `taken` names it, into `<drill>/sync/<path>`; a file no link holds, or
//!   one restored at another size or sha256 than the newest manifest's,
//!   cannot be restored.
//!
//! Then the folder the newest record names (`sync.dir`) is compared with
//! the restored one ([`compare`]), read only: it is never written to,
//! created in or removed from; its regular files are walked and a symbolic
//! link is never followed (each file is opened `O_NOFOLLOW`). The bundle's
//! start is its `manifest.json`'s `created_at_ms`: a file the bundle read
//! was read at or after it, so any write since gives it such an mtime.
//!
//! - a file of the newest manifest: the same sha256 live, the same; other
//!   bytes with an mtime at or after the start, changed since (expected);
//!   other bytes with an earlier mtime, a mismatch (the backup holds older
//!   bytes than the folder had when the bundle began); no longer a regular
//!   file live (gone while the drill reads it included), removed since
//!   (expected); a file that cannot be read, a mismatch;
//! - a live file the manifest lacks: listed in the newest manifest's
//!   `skipped` or `changed_during_read`, said apart; else written at or
//!   after the start, made since (expected); else (objective 224) it is
//!   read once, the same way: when its size and sha256 are those of a file
//!   of the newest manifest, under any path, moved or copied since
//!   (expected: its bytes are in the backup, under another path; `mv`
//!   and `cp -p` keep a file's mtime, so a round moved aside with
//!   `mkdir` and `mv` after the bundle reads as older than it); gone by then,
//!   nothing; it cannot be read, a mismatch; else a mismatch (the backup
//!   lacks a file older than it, under this path or any other). A manifest
//!   file whose path is gone live stays removed since, even when its copy
//!   elsewhere counts as moved or copied; only these files are read beyond
//!   the manifest's own;
//! - a folder that cannot be read is one mismatch naming it.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use serde_json::Value;
use sha2::{Digest, Sha256};

use super::{BundleRecord, hex, members_of, plain_part, read_plain_file, relative};

/// The resource, recorded as `backup.drilled.sync`.
pub(super) const SYNC: &str = "sync";

/// One read: 64 KiB, so no file is held whole.
const CHUNK: usize = 64 * 1024;

/// What a bundle's listing names that `--only sync` extracts: the manifest,
/// `sync/manifest.json` and each file under `sync/files/`, at any depth, as
/// listed, once each; never a transcript slice, a repository bundle, a
/// directory (a name ending in `/`), a name with an empty, `.` or `..` part,
/// nor a name tar had to quote. A listing without the manifest is refused.
pub(super) fn members(listing: &str) -> Result<Vec<String>, String> {
    members_of(listing, |name| {
        name == "sync/manifest.json"
            || name
                .strip_prefix("sync/files/")
                .is_some_and(|file| file.split('/').all(plain_part))
    })
}

/// The bytes a sync drill writes, from the chain's records alone: each
/// link's ciphertext (`stored_bytes`) and the notes files it took
/// (`sync.taken_bytes`), and the newest record's notes folder
/// (`sync.bytes`), which they are restored into.
pub(super) fn bytes(chain: &[&BundleRecord]) -> u64 {
    let fetched = chain.iter().fold(0u64, |sum, link| {
        sum.saturating_add(link.record["stored_bytes"].as_u64().unwrap_or(0))
            .saturating_add(link.record["sync"]["taken_bytes"].as_u64().unwrap_or(0))
    });
    let restored = chain.last().map_or(0, |newest| {
        newest.record["sync"]["bytes"].as_u64().unwrap_or(0)
    });
    fetched.saturating_add(restored)
}

/// The folder the newest record's notes part names, if it names one (a
/// dropped part names it too).
pub(super) fn named_dir(newest: &BundleRecord) -> Option<PathBuf> {
    newest.record["sync"]["dir"].as_str().map(PathBuf::from)
}

/// Why the newest record holds no notes folder to restore: none at all, or
/// a dropped part. `None` when it holds one.
pub(super) fn no_part(newest: &BundleRecord) -> Option<String> {
    let sync = &newest.record["sync"];
    if !sync.is_object() {
        return Some(format!(
            "the newest bundle (event {}) holds no notes folder: it was bundled with no \
             SPAWN_BACKUP_SYNC_DIR",
            newest.event_id
        ));
    }
    if let Some(reason) = sync["refused"].as_str() {
        return Some(format!(
            "the newest bundle (event {}) dropped its notes folder: {reason}",
            newest.event_id
        ));
    }
    None
}

/// One file of a notes manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct NoteFile {
    pub(super) path: String,
    pub(super) size: u64,
    pub(super) sha256: String,
}

/// The notes folder restored: its files (the newest manifest's), how many
/// links of the chain gave them, and what the newest manifest says apart.
#[derive(Debug, Default)]
pub(super) struct Restored {
    pub(super) files: Vec<NoteFile>,
    pub(super) bytes: u64,
    pub(super) links: usize,
    /// The newest manifest's `skipped` and `changed_during_read`.
    pub(super) apart: BTreeSet<String>,
}

impl Restored {
    pub(super) fn line(&self) -> String {
        format!(
            "restore-drill: the notes folder: {} file(s), {} bytes, restored from {} bundle(s) \
             of the chain, each the newest manifest's sha256",
            self.files.len(),
            self.bytes,
            self.links
        )
    }
}

/// A link's notes manifest, read from its unpacked tree, its sha256 the
/// record's `sync.manifest_sha256`; `None` for a link with no part or a
/// dropped one (it holds no file).
fn link_manifest(record: &BundleRecord, unpacked: &Path) -> Result<Option<Value>, String> {
    let sync = &record.record["sync"];
    if !sync.is_object() || sync.get("refused").is_some() {
        return Ok(None);
    }
    let want = sync["manifest_sha256"].as_str().ok_or_else(|| {
        format!(
            "bundle {} names no sha256 of its notes manifest",
            record.event_id
        )
    })?;
    let bytes = read_plain_file(&unpacked.join("sync/manifest.json"))
        .map_err(|why| format!("bundle {}'s sync/manifest.json: {why}", record.event_id))?;
    let got = hex(&Sha256::digest(&bytes));
    if got != want {
        return Err(format!(
            "bundle {}'s sync/manifest.json has sha256 {got}, not its record's {want}",
            record.event_id
        ));
    }
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|error| format!("bundle {}'s sync/manifest.json: {error}", record.event_id))
}

/// The names a manifest lists under `field`.
fn names(manifest: &Value, field: &str) -> BTreeSet<String> {
    manifest[field]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|name| name.as_str().map(str::to_string))
        .collect()
}

/// Copy `source` to `target` in [`CHUNK`]s: its length and sha256.
fn copy_hashed(source: &Path, target: &Path) -> Result<(u64, String), String> {
    let mut input = File::open(source).map_err(|error| format!("{}: {error}", source.display()))?;
    let mut output =
        File::create(target).map_err(|error| format!("{}: {error}", target.display()))?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; CHUNK];
    let mut length = 0u64;
    loop {
        let read = input
            .read(&mut buffer)
            .map_err(|error| format!("{}: {error}", source.display()))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
        output
            .write_all(&buffer[..read])
            .map_err(|error| format!("{}: {error}", target.display()))?;
        length += read as u64;
    }
    output
        .flush()
        .map_err(|error| format!("{}: {error}", target.display()))?;
    Ok((length, hex(&hasher.finalize())))
}

/// The newest manifest's files restored into `restored`, each from the
/// newest link (of `chain`, oldest first, unpacked as `unpacked`) whose
/// `taken` names it. Any error is a backup that cannot be restored.
pub(super) fn restore(
    chain: &[&BundleRecord],
    unpacked: &[(PathBuf, Value)],
    restored: &Path,
) -> Result<Restored, String> {
    let newest = chain.last().ok_or("the chain has no link")?;
    if let Some(why) = no_part(newest) {
        return Err(why);
    }
    let mut links: Vec<(&Path, BTreeSet<String>)> = Vec::new();
    let mut newest_manifest = None;
    for (index, (record, (directory, _))) in chain.iter().zip(unpacked).enumerate() {
        let manifest = link_manifest(record, directory)?;
        if let Some(manifest) = &manifest {
            links.push((directory.as_path(), names(manifest, "taken")));
        }
        if index + 1 == chain.len() {
            newest_manifest = manifest;
        }
    }
    let manifest = newest_manifest.ok_or("the newest bundle's notes manifest is missing")?;
    let mut apart = names(&manifest, "skipped");
    apart.extend(names(&manifest, "changed_during_read"));
    let mut out = Restored {
        apart,
        ..Restored::default()
    };
    let mut used = BTreeSet::new();
    for entry in manifest["files"].as_array().into_iter().flatten() {
        let named = entry["path"].as_str().unwrap_or_default();
        let path = relative(named)
            .ok_or_else(|| format!("the newest notes manifest names the path {named:?}"))?;
        let size = entry["size"].as_u64().unwrap_or(0);
        let sha256 = entry["sha256"].as_str().unwrap_or_default().to_string();
        let (link, (directory, _)) = links
            .iter()
            .enumerate()
            .rev()
            .find(|(_, (_, taken))| taken.contains(named))
            .ok_or_else(|| format!("sync/{named}: no bundle of the chain holds it"))?;
        used.insert(link);
        let target = restored.join(&path);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).map_err(|error| format!("{}: {error}", parent.display()))?;
        }
        let source = directory.join("sync/files").join(&path);
        let (got_size, got_sha) = copy_hashed(&source, &target)
            .map_err(|_| format!("sync/{named}: the bundle that took it holds no copy"))?;
        if got_size != size || got_sha != sha256 {
            return Err(format!(
                "sync/{named}: restored at {got_size} bytes, sha256 {got_sha}; the newest \
                 manifest says {size} bytes, sha256 {sha256}"
            ));
        }
        out.bytes += size;
        out.files.push(NoteFile {
            path: named.to_string(),
            size,
            sha256,
        });
    }
    out.links = used.len();
    Ok(out)
}

/// The notes folder restored and live, compared.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Compared {
    pub(super) same: u64,
    pub(super) changed: u64,
    pub(super) removed: u64,
    pub(super) made: u64,
    /// Objective 224: live files the manifest lacks under their path,
    /// older than the bundle, whose bytes it holds under another.
    pub(super) moved: u64,
    pub(super) apart: u64,
    pub(super) mismatches: Vec<String>,
}

impl Compared {
    pub(super) fn line(&self, live: &Path) -> String {
        format!(
            "restore-drill: the notes folder against live {}: {} the same, {} changed since, {} \
             removed since, {} made since, {} moved or copied since, {} skipped or changed while \
             bundled, {} mismatch(es)",
            live.display(),
            self.same,
            self.changed,
            self.removed,
            self.made,
            self.moved,
            self.apart,
            self.mismatches.len()
        )
    }
}

/// A file's mtime in ms.
fn mtime_ms(meta: &fs::Metadata) -> i64 {
    use std::os::unix::fs::MetadataExt;
    meta.mtime()
        .saturating_mul(1000)
        .saturating_add(meta.mtime_nsec() / 1_000_000)
}

/// What the live folder holds: its regular files (relative path, mtime),
/// read without following anything, and each directory that cannot be read
/// (relative, why). An entry gone while it is read is left out.
type Listed = (BTreeMap<String, i64>, Vec<(String, String)>);

/// The live folder's regular files, or why the folder itself cannot be read.
fn list_live(live: &Path) -> Result<Listed, String> {
    let mut files = BTreeMap::new();
    let mut unreadable = Vec::new();
    let mut pending = vec![(String::new(), live.to_path_buf())];
    while let Some((relative, directory)) = pending.pop() {
        let entries = match fs::read_dir(&directory) {
            Ok(entries) => entries,
            Err(error) if relative.is_empty() => return Err(error.to_string()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                unreadable.push((relative, error.to_string()));
                continue;
            }
        };
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    unreadable.push((relative.clone(), error.to_string()));
                    break;
                }
            };
            let name = entry.file_name().to_string_lossy().to_string();
            let inner = if relative.is_empty() {
                name
            } else {
                format!("{relative}/{name}")
            };
            let path = entry.path();
            let meta = match fs::symlink_metadata(&path) {
                Ok(meta) => meta,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => {
                    unreadable.push((inner, error.to_string()));
                    continue;
                }
            };
            if meta.is_dir() {
                pending.push((inner, path));
            } else if meta.is_file() {
                files.insert(inner, mtime_ms(&meta));
            }
        }
    }
    Ok((files, unreadable))
}

/// What reading a live file found.
enum Live {
    /// Its sha256, mtime and size, read through the one open file.
    Read(String, i64, u64),
    /// No longer a regular file there (not found, now a symlink or other).
    Gone,
    /// It cannot be read.
    Unreadable(String),
}

/// A live file read without following a symlink and without waiting.
fn read_live(path: &Path) -> Live {
    use rustix::fs::{Mode, OFlags};
    use rustix::io::Errno;
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let fd = match rustix::fs::open(path, flags, Mode::empty()) {
        Ok(fd) => fd,
        Err(Errno::NOENT | Errno::LOOP) => return Live::Gone,
        Err(error) => return Live::Unreadable(std::io::Error::from(error).to_string()),
    };
    let mut file = File::from(fd);
    let meta = match file.metadata() {
        Ok(meta) => meta,
        Err(error) => return Live::Unreadable(error.to_string()),
    };
    if !meta.is_file() {
        return Live::Gone;
    }
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; CHUNK];
    let mut size = 0u64;
    loop {
        match file.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => {
                hasher.update(&buffer[..read]);
                size += read as u64;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Live::Gone,
            Err(error) => return Live::Unreadable(error.to_string()),
        }
    }
    Live::Read(hex(&hasher.finalize()), mtime_ms(&meta), size)
}

/// An epoch in ms as UTC text.
fn when(ms: i64) -> String {
    format!("{} UTC", crate::alerts::time_text(ms))
}

/// The live folder `live` compared with the restored notes folder, read
/// only, against the newest bundle's start (`start_ms`).
pub(super) fn compare(restored: &Restored, live: &Path, start_ms: i64) -> Compared {
    let mut out = Compared::default();
    let (listed, unreadable) = match list_live(live) {
        Ok(listed) => listed,
        Err(why) => {
            out.mismatches.push(format!(
                "sync/: the notes folder {} cannot be read: {why}",
                live.display()
            ));
            return out;
        }
    };
    for (directory, why) in unreadable {
        out.mismatches.push(format!(
            "sync/{directory}: this folder cannot be read: {why}"
        ));
    }
    let manifest: BTreeSet<&str> = restored
        .files
        .iter()
        .map(|file| file.path.as_str())
        .collect();
    for file in &restored.files {
        if !listed.contains_key(&file.path) {
            out.removed += 1;
            continue;
        }
        match read_live(&live.join(&file.path)) {
            Live::Gone => out.removed += 1,
            Live::Unreadable(why) => out
                .mismatches
                .push(format!("sync/{}: live cannot be read: {why}", file.path)),
            Live::Read(sha256, _, _) if sha256 == file.sha256 => out.same += 1,
            Live::Read(_, mtime, _) if mtime >= start_ms => out.changed += 1,
            Live::Read(_, mtime, _) => out.mismatches.push(format!(
                "sync/{}: live has other bytes than the backup, last written {}, before the \
                 bundle began ({}): the backup holds older bytes than the folder had then",
                file.path,
                when(mtime),
                when(start_ms)
            )),
        }
    }
    // Objective 224: the bytes the backup holds, under any path.
    let held: BTreeSet<(u64, &str)> = restored
        .files
        .iter()
        .map(|file| (file.size, file.sha256.as_str()))
        .collect();
    for (path, mtime) in &listed {
        if manifest.contains(path.as_str()) {
            continue;
        }
        if restored.apart.contains(path) {
            out.apart += 1;
            continue;
        }
        if *mtime >= start_ms {
            out.made += 1;
            continue;
        }
        match read_live(&live.join(path)) {
            Live::Gone => {}
            Live::Unreadable(why) => out
                .mismatches
                .push(format!("sync/{path}: live cannot be read: {why}")),
            Live::Read(sha256, _, size) if held.contains(&(size, sha256.as_str())) => {
                out.moved += 1;
            }
            Live::Read(..) => out.mismatches.push(format!(
                "sync/{path}: live, last written {}, before the bundle began ({}), is not in \
                 the backup, under this path or any other",
                when(*mtime),
                when(start_ms)
            )),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::super::super::{BundleRecord, hex};
    use super::{NoteFile, Restored, bytes, compare, members, no_part, restore};
    use serde_json::{Value, json};
    use sha2::{Digest, Sha256};
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};

    struct Scratch(PathBuf);
    impl Scratch {
        fn new(tag: &str) -> Self {
            let r = crate::storage::tests::scratch(tag);
            fs::create_dir_all(&r).unwrap();
            Self(r)
        }
    }
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn sha(b: &[u8]) -> String {
        hex(&Sha256::digest(b))
    }
    fn write(p: &Path, b: &[u8]) {
        if let Some(par) = p.parent() {
            fs::create_dir_all(par).unwrap();
        }
        fs::write(p, b).unwrap();
    }
    fn set_mtime(p: &Path, ms: i64) {
        fs::File::options()
            .write(true)
            .open(p)
            .unwrap()
            .set_modified(
                std::time::UNIX_EPOCH
                    + std::time::Duration::from_millis(u64::try_from(ms).unwrap()),
            )
            .unwrap();
    }
    fn file(p: &str, c: &[u8]) -> NoteFile {
        NoteFile {
            path: p.into(),
            size: c.len() as u64,
            sha256: sha(c),
        }
    }

    fn link(
        root: &Path,
        id: i64,
        taken: &[(&str, &[u8])],
        listed: &[(&str, &[u8])],
        extra: &Value,
    ) -> (BundleRecord, (PathBuf, Value)) {
        let unpacked = root.join(format!("bundle-{id}/unpacked"));
        for (p, c) in taken {
            write(&unpacked.join("sync/files").join(p), c);
        }
        let mut m = json!({
            "files": listed.iter().map(|(p, c)| json!({"path": p, "size": c.len(), "mtime_ms": 1, "mode": 420, "sha256": sha(c)})).collect::<Vec<_>>(),
            "taken": taken.iter().map(|(p, _)| *p).collect::<Vec<_>>(),
            "removed": [], "skipped": [], "changed_during_read": [],
        });
        if let (Some(mo), Some(eo)) = (m.as_object_mut(), extra.as_object()) {
            for (k, v) in eo {
                mo.insert(k.clone(), v.clone());
            }
        }
        let text = serde_json::to_vec_pretty(&m).unwrap();
        write(&unpacked.join("sync/manifest.json"), &text);
        let rec = BundleRecord {
            event_id: id,
            at_ms: 0,
            record: json!({"sync": {"dir": "/notes", "manifest_sha256": sha(&text), "taken_bytes": 10, "bytes": 100}, "stored_bytes": 1000}),
        };
        (rec, (unpacked, json!({"created_at_ms": 0})))
    }

    fn restored_of(
        links: &[(BundleRecord, (PathBuf, Value))],
        into: &Path,
    ) -> Result<Restored, String> {
        fs::create_dir_all(into).unwrap();
        let chain: Vec<&BundleRecord> = links.iter().map(|(r, _)| r).collect();
        let unpacked: Vec<(PathBuf, Value)> = links.iter().map(|(_, u)| u.clone()).collect();
        restore(&chain, &unpacked, into)
    }

    #[test]
    fn sync_drill_chain_restore_live_compare_and_floor_contract() {
        let s = Scratch::new("sync_drill");

        // 1. Multi-link chain restore: newest link wins, only newest apart recorded
        let full = link(
            &s.0,
            1,
            &[("a.md", b"old a"), ("b/c.md", b"c")],
            &[("a.md", b"old a"), ("b/c.md", b"c")],
            &json!({"skipped": ["old-link"]}),
        );
        let incr = link(
            &s.0,
            2,
            &[("a.md", b"new a")],
            &[("a.md", b"new a"), ("b/c.md", b"c")],
            &json!({"skipped": ["latest"], "changed_during_read": ["busy.md"]}),
        );
        let into = s.0.join("sync");
        let r = restored_of(&[full, incr], &into).unwrap();
        assert_eq!(
            (
                fs::read(into.join("a.md")).unwrap(),
                fs::read(into.join("b/c.md")).unwrap(),
                r.files.len(),
                r.bytes,
                r.links
            ),
            (b"new a".to_vec(), b"c".to_vec(), 2, 6, 2)
        );
        assert_eq!(
            r.apart.iter().map(String::as_str).collect::<Vec<_>>(),
            ["busy.md", "latest"]
        );
        assert!(r.line().contains("the notes folder: 2 file(s), 6 bytes"));

        // 2. Refusals: untaken file, wrong manifest sha256, wrong bytes, missing/dropped sync part
        let untaken = link(&s.0, 10, &[], &[("a.md", b"a")], &json!({}));
        assert!(
            restored_of(&[untaken], &s.0.join("r1"))
                .unwrap_err()
                .contains("no bundle of the chain holds it")
        );
        let (mut bad_sha, u2) = link(&s.0, 11, &[("a.md", b"a")], &[("a.md", b"a")], &json!({}));
        bad_sha.record["sync"]["manifest_sha256"] = json!("0".repeat(64));
        assert!(
            restored_of(&[(bad_sha, u2)], &s.0.join("r2"))
                .unwrap_err()
                .contains("not its record's")
        );
        let wrong = link(
            &s.0,
            12,
            &[("a.md", b"other")],
            &[("a.md", b"a")],
            &json!({}),
        );
        assert!(
            restored_of(&[wrong], &s.0.join("r3"))
                .unwrap_err()
                .contains("sync/a.md: restored at 5 bytes")
        );
        let (mut none, u4) = link(&s.0, 13, &[], &[], &json!({}));
        none.record = json!({"stored_bytes": 1});
        assert!(no_part(&none).is_some_and(|w| w.contains("holds no notes folder")));
        assert!(
            restored_of(&[(none, u4)], &s.0.join("r4"))
                .unwrap_err()
                .contains("holds no notes folder")
        );
        let (mut dropped, u5) = link(&s.0, 14, &[], &[], &json!({}));
        dropped.record = json!({"sync": {"dir": "/notes", "refused": "a value in a file"}});
        assert!(
            restored_of(&[(dropped, u5)], &s.0.join("r5"))
                .unwrap_err()
                .contains("dropped its notes folder: a value in a file")
        );
    }

    #[test]
    fn sync_drill_live_compare_moved_and_members_contract() {
        let s = Scratch::new("sync_drill_cmp");

        // 3. Live comparison by bytes & bundle start + unreadable dir/file/symlink
        let start = 1_800_000_000_000_i64;
        let live = s.0.join("live");
        let rest = Restored {
            files: vec![
                file("same.md", b"same"),
                file("changed.md", b"before"),
                file("set-back.md", b"bundled"),
                file("between.md", b"bundled"),
                file("removed.md", b"gone"),
            ],
            bytes: 0,
            links: 1,
            apart: ["latest".to_string()].into_iter().collect(),
        };
        for (p, b, dt) in [
            ("same.md", &b"same"[..], 0),
            ("changed.md", b"after", 5_000),
            ("set-back.md", b"other", -86_400_000),
            ("between.md", b"other", -1_000),
            ("new.md", b"new", 1),
            ("latest", b"was link", -86_400_000),
            ("old.md", b"old", -2 * 86_400_000),
        ] {
            write(&live.join(p), b);
            if dt != 0 {
                set_mtime(&live.join(p), start + dt);
            }
        }
        std::os::unix::fs::symlink("same.md", live.join("link")).unwrap();
        let cmp = compare(&rest, &live, start);
        assert_eq!(
            (
                cmp.same,
                cmp.changed,
                cmp.removed,
                cmp.made,
                cmp.apart,
                cmp.mismatches.len()
            ),
            (1, 1, 1, 1, 1, 3)
        );
        assert!(cmp.line(&live).ends_with("1 the same, 1 changed since, 1 removed since, 1 made since, 0 moved or copied since, 1 skipped or changed while bundled, 3 mismatch(es)"));

        let gone_cmp = compare(&rest, &s.0.join("no-such"), 0);
        assert_eq!((gone_cmp.mismatches.len(), gone_cmp.removed), (1, 0));
        assert!(matches!(
            super::read_live(&live.join("missing.md")),
            super::Live::Gone
        ));
        assert!(matches!(
            super::read_live(&live.join("link")),
            super::Live::Gone
        ));
    }

    #[test]
    fn sync_drill_moved_unreadable_and_members_contract() {
        let s = Scratch::new("sync_drill_mov");
        let start = 1_800_000_000_000_i64;
        // 4. Moved/copied since not a mismatch; unreadable file/copy is mismatch
        let live_m = s.0.join("live_moved");
        let old = start - 86_400_000;
        let rest_m = Restored {
            files: vec![
                file("obj-7/a.md", b"seven a"),
                file("obj-7/b/c.md", b"seven c"),
                file("kept.md", b"kept"),
            ],
            ..Restored::default()
        };
        for (p, b) in [
            ("r1/obj-7/a.md", &b"seven a"[..]),
            ("r1/obj-7/b/c.md", b"seven c"),
            ("kept.md", b"kept"),
            ("kept copy.md", b"kept"),
            ("foreign.md", b"never"),
            ("same-size.md", b"KEPT"),
        ] {
            write(&live_m.join(p), b);
            set_mtime(&live_m.join(p), old);
        }
        let cm = compare(&rest_m, &live_m, start);
        assert_eq!(
            (cm.same, cm.removed, cm.made, cm.moved, cm.mismatches.len()),
            (1, 2, 0, 3, 2)
        );
        assert!(cm.mismatches.iter().all(|l| {
            l.ends_with("is not in the backup, under this path or any other") && !l.contains("KEPT")
        }));

        let live_u = s.0.join("live_unreadable");
        write(&live_u.join("a.md"), b"a");
        write(&live_u.join("copy.md"), b"a");
        set_mtime(&live_u.join("copy.md"), start - 1_000);
        fs::set_permissions(live_u.join("copy.md"), fs::Permissions::from_mode(0o000)).unwrap();
        if fs::read(live_u.join("copy.md")).is_err() {
            let cu = compare(
                &Restored {
                    files: vec![file("a.md", b"a")],
                    ..Restored::default()
                },
                &live_u,
                start,
            );
            assert_eq!((cu.moved, cu.same, cu.mismatches.len()), (0, 1, 1));
            assert!(cu.mismatches[0].starts_with("sync/copy.md: live cannot be read"));
        }
        fs::set_permissions(live_u.join("copy.md"), fs::Permissions::from_mode(0o644)).unwrap();

        // 5. Selective members & floor byte estimate
        assert_eq!(members("./\n./manifest.json\n./sync/manifest.json\n./sync/files/a.md\n./sync/files/obj/b.md\n./sync/files/../x\n./transcripts/t.jsonl\n./sync/other.json\n").unwrap(), ["./manifest.json", "./sync/manifest.json", "./sync/files/a.md", "./sync/files/obj/b.md"]);
        assert!(members("./sync/manifest.json\n").is_err());
        let (one, _) = link(&s.0, 20, &[], &[], &json!({}));
        let (two, _) = link(&s.0, 21, &[], &[], &json!({}));
        assert_eq!(bytes(&[&one, &two]), 2120);
    }
}

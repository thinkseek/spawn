//! `spawn backup restore-drill --only sync` (objectives 217, 224).

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use serde_json::Value;
use sha2::{Digest, Sha256};

use super::{BundleRecord, hex, members_of, plain_part, read_plain_file, relative};

pub(super) const SYNC: &str = "sync";
const CHUNK: usize = 64 * 1024;

pub(super) fn members(listing: &str) -> Result<Vec<String>, String> {
    members_of(listing, |name| {
        name == "sync/manifest.json"
            || name
                .strip_prefix("sync/files/")
                .is_some_and(|file| file.split('/').all(plain_part))
    })
}

pub(super) fn bytes(chain: &[&BundleRecord]) -> u64 {
    let fetched = chain.iter().fold(0u64, |sum, link| {
        sum.saturating_add(link.record["stored_bytes"].as_u64().unwrap_or(0))
            .saturating_add(link.record["sync"]["taken_bytes"].as_u64().unwrap_or(0))
    });
    fetched.saturating_add(
        chain
            .last()
            .map_or(0, |n| n.record["sync"]["bytes"].as_u64().unwrap_or(0)),
    )
}

pub(super) fn named_dir(newest: &BundleRecord) -> Option<PathBuf> {
    newest.record["sync"]["dir"].as_str().map(PathBuf::from)
}

pub(super) fn no_part(newest: &BundleRecord) -> Option<String> {
    let sync = &newest.record["sync"];
    if !sync.is_object() {
        return Some(format!(
            "the newest bundle (event {}) holds no notes folder: it was bundled with no SPAWN_BACKUP_SYNC_DIR",
            newest.event_id
        ));
    }
    sync["refused"].as_str().map(|reason| {
        format!(
            "the newest bundle (event {}) dropped its notes folder: {reason}",
            newest.event_id
        )
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct NoteFile {
    pub(super) path: String,
    pub(super) size: u64,
    pub(super) sha256: String,
}

#[derive(Debug, Default)]
pub(super) struct Restored {
    pub(super) files: Vec<NoteFile>,
    pub(super) bytes: u64,
    pub(super) links: usize,
    pub(super) apart: BTreeSet<String>,
}

impl Restored {
    pub(super) fn line(&self) -> String {
        format!(
            "restore-drill: the notes folder: {} file(s), {} bytes, restored from {} bundle(s) of the chain, each the newest manifest's sha256",
            self.files.len(),
            self.bytes,
            self.links
        )
    }
}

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
        .map_err(|e| format!("bundle {}'s sync/manifest.json: {e}", record.event_id))
}

fn names(manifest: &Value, field: &str) -> BTreeSet<String> {
    manifest[field]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|n| n.as_str().map(str::to_string))
        .collect()
}

fn copy_hashed(source: &Path, target: &Path) -> Result<(u64, String), String> {
    let mut output = File::create(target).map_err(|e| format!("{}: {e}", target.display()))?;
    let (sha, len) = super::super::stream_sha256(source, Some(&mut output), None)
        .map_err(|e| format!("{}: {e}", source.display()))?;
    output
        .flush()
        .map_err(|e| format!("{}: {e}", target.display()))?;
    Ok((len, sha))
}

pub(super) fn restore(
    chain: &[&BundleRecord],
    unpacked: &[(PathBuf, Value)],
    restored: &Path,
) -> Result<Restored, String> {
    let newest = chain.last().ok_or("the chain has no link")?;
    if let Some(why) = no_part(newest) {
        return Err(why);
    }
    let (mut links, mut newest_manifest) = (Vec::new(), None);
    for (i, (record, (dir, _))) in chain.iter().zip(unpacked).enumerate() {
        let manifest = link_manifest(record, dir)?;
        if let Some(m) = &manifest {
            links.push((dir.as_path(), names(m, "taken")));
        }
        if i + 1 == chain.len() {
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
        let (link, (dir, _)) = links
            .iter()
            .enumerate()
            .rev()
            .find(|(_, (_, taken))| taken.contains(named))
            .ok_or_else(|| format!("sync/{named}: no bundle of the chain holds it"))?;
        used.insert(link);
        let target = restored.join(&path);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
        }
        let (got_size, got_sha) = copy_hashed(&dir.join("sync/files").join(&path), &target)
            .map_err(|_| format!("sync/{named}: the bundle that took it holds no copy"))?;
        if got_size != size || got_sha != sha256 {
            return Err(format!(
                "sync/{named}: restored at {got_size} bytes, sha256 {got_sha}; the newest manifest says {size} bytes, sha256 {sha256}"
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

#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Compared {
    pub(super) same: u64,
    pub(super) changed: u64,
    pub(super) removed: u64,
    pub(super) made: u64,
    pub(super) moved: u64,
    pub(super) apart: u64,
    pub(super) mismatches: Vec<String>,
}

impl Compared {
    pub(super) fn line(&self, live: &Path) -> String {
        format!(
            "restore-drill: the notes folder against live {}: {} the same, {} changed since, {} removed since, {} made since, {} moved or copied since, {} skipped or changed while bundled, {} mismatch(es)",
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

fn mtime_ms(meta: &fs::Metadata) -> i64 {
    use std::os::unix::fs::MetadataExt;
    meta.mtime()
        .saturating_mul(1000)
        .saturating_add(meta.mtime_nsec() / 1_000_000)
}

type Listed = (BTreeMap<String, i64>, Vec<(String, String)>);

fn list_live(live: &Path) -> Result<Listed, String> {
    let (mut files, mut unreadable, mut pending) = (
        BTreeMap::new(),
        Vec::new(),
        vec![(String::new(), live.to_path_buf())],
    );
    while let Some((relative, dir)) = pending.pop() {
        let entries = match fs::read_dir(&dir) {
            Ok(e) => e,
            Err(e) if relative.is_empty() => return Err(e.to_string()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                unreadable.push((relative, e.to_string()));
                continue;
            }
        };
        for entry in entries {
            let entry = match entry {
                Ok(e) => e,
                Err(e) => {
                    unreadable.push((relative.clone(), e.to_string()));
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
            match fs::symlink_metadata(&path) {
                Ok(m) if m.is_dir() => pending.push((inner, path)),
                Ok(m) if m.is_file() => {
                    files.insert(inner, mtime_ms(&m));
                }
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => unreadable.push((inner, e.to_string())),
            }
        }
    }
    Ok((files, unreadable))
}

#[derive(Debug, PartialEq, Eq)]
enum Live {
    Read(String, i64, u64),
    Gone,
    Unreadable(String),
}

fn read_live(path: &Path) -> Live {
    use rustix::fs::{Mode, OFlags};
    use rustix::io::Errno;
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let mut file = match rustix::fs::open(path, flags, Mode::empty()) {
        Ok(fd) => File::from(fd),
        Err(Errno::NOENT | Errno::LOOP) => return Live::Gone,
        Err(e) => return Live::Unreadable(std::io::Error::from(e).to_string()),
    };
    let meta = match file.metadata() {
        Ok(m) if m.is_file() => m,
        Ok(_) => return Live::Gone,
        Err(e) => return Live::Unreadable(e.to_string()),
    };
    let (mut hasher, mut buf, mut size) = (Sha256::new(), vec![0u8; CHUNK], 0u64);
    loop {
        match file.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                hasher.update(&buf[..n]);
                size += n as u64;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Live::Gone,
            Err(e) => return Live::Unreadable(e.to_string()),
        }
    }
    Live::Read(hex(&hasher.finalize()), mtime_ms(&meta), size)
}

fn when(ms: i64) -> String {
    format!("{} UTC", crate::alerts::time_text(ms))
}

pub(super) fn compare(restored: &Restored, live: &Path, start_ms: i64) -> Compared {
    let mut out = Compared::default();
    let (listed, unreadable) = match list_live(live) {
        Ok(l) => l,
        Err(why) => {
            out.mismatches.push(format!(
                "sync/: the notes folder {} cannot be read: {why}",
                live.display()
            ));
            return out;
        }
    };
    for (dir, why) in unreadable {
        out.mismatches
            .push(format!("sync/{dir}: this folder cannot be read: {why}"));
    }
    let manifest: BTreeSet<&str> = restored.files.iter().map(|f| f.path.as_str()).collect();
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
            Live::Read(sha, _, _) if sha == file.sha256 => out.same += 1,
            Live::Read(_, mtime, _) if mtime >= start_ms => out.changed += 1,
            Live::Read(_, mtime, _) => out.mismatches.push(format!(
                "sync/{}: live has other bytes than the backup, last written {}, before the bundle began ({}): the backup holds older bytes than the folder had then",
                file.path,
                when(mtime),
                when(start_ms)
            )),
        }
    }
    let held: BTreeSet<(u64, &str)> = restored
        .files
        .iter()
        .map(|f| (f.size, f.sha256.as_str()))
        .collect();
    for (path, mtime) in &listed {
        if manifest.contains(path.as_str()) {
            continue;
        }
        if restored.apart.contains(path) {
            out.apart += 1;
        } else if *mtime >= start_ms {
            out.made += 1;
        } else {
            match read_live(&live.join(path)) {
                Live::Gone => {}
                Live::Unreadable(why) => out
                    .mismatches
                    .push(format!("sync/{path}: live cannot be read: {why}")),
                Live::Read(sha, _, size) if held.contains(&(size, sha.as_str())) => out.moved += 1,
                Live::Read(..) => out.mismatches.push(format!(
                    "sync/{path}: live, last written {}, before the bundle began ({}), is not in the backup, under this path or any other",
                    when(*mtime),
                    when(start_ms)
                )),
            }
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

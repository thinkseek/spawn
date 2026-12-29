//! Fleet notes folder in the daily bundle (`SPAWN_BACKUP_SYNC_DIR`, objective 216).

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::Write as _;
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use rustix::fs::OFlags;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

pub(super) const LOCAL_MANIFEST: &str = ".backup-sync-manifest.json";
pub(super) const DEFAULT_SCAN: &str = "/usr/local/lib/spawn/redact/secret-scan-files.py";
const SEARCHED_RAW: [&str; 3] = ["binary (NUL bytes)", "not UTF-8 text", "high entropy"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Entry {
    pub(super) path: String,
    pub(super) size: u64,
    pub(super) mtime_ms: i64,
    pub(super) mode: u32,
    pub(super) sha256: String,
}

impl Entry {
    fn json(&self) -> Value {
        json!({"path": self.path, "size": self.size, "mtime_ms": self.mtime_ms, "mode": self.mode, "sha256": self.sha256})
    }

    fn from_json(v: &Value) -> Option<Self> {
        Some(Self {
            path: v["path"].as_str()?.to_string(),
            size: v["size"].as_u64()?,
            mtime_ms: v["mtime_ms"].as_i64()?,
            mode: u32::try_from(v["mode"].as_u64()?).ok()?,
            sha256: v["sha256"].as_str()?.to_string(),
        })
    }
}

pub(super) struct Part {
    pub(super) record: Value,
    pub(super) manifest: Value,
    pub(super) local: Option<Vec<u8>>,
}

pub(super) struct Run<'a> {
    pub(super) dir: &'a Path,
    pub(super) stage: &'a Path,
    pub(super) full: bool,
    pub(super) base: Option<&'a Value>,
    pub(super) root: &'a Path,
    pub(super) scan: &'a str,
}

pub(super) fn take(run: &Run) -> Part {
    match take_part(run) {
        Ok(part) => part,
        Err(reason) => {
            let _ = fs::remove_dir_all(run.stage.join("sync"));
            Part {
                record: json!({"dir": run.dir.display().to_string(), "refused": reason}),
                manifest: json!({"refused": reason}),
                local: None,
            }
        }
    }
}

pub(super) fn write_local(root: &Path, bytes: &[u8]) -> Result<(), String> {
    let path = root.join(LOCAL_MANIFEST);
    let part = root.join(format!("{LOCAL_MANIFEST}.part"));
    match fs::symlink_metadata(&part) {
        Ok(meta) if !meta.file_type().is_file() => {
            return Err(format!("{}: refusing non-file part", part.display()));
        }
        Ok(_) => fs::remove_file(&part).map_err(|e| format!("{}: {e}", part.display()))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("{}: {e}", part.display())),
    }
    let flags = (OFlags::NOFOLLOW | OFlags::CLOEXEC).bits().cast_signed();
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(flags)
        .open(&part)
        .map_err(|e| format!("{}: {e}", part.display()))?;
    let write = (|| -> std::io::Result<()> {
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
        file.write_all(bytes)?;
        file.sync_all()
    })();
    drop(file);
    if let Err(e) = write
        .and_then(|()| fs::rename(&part, &path))
        .and_then(|()| File::open(root)?.sync_all())
    {
        let _ = fs::remove_file(&part);
        return Err(format!("{}: {e}", path.display()));
    }
    Ok(())
}

type Walked = (Vec<(String, PathBuf)>, Vec<String>);

fn walk(dir: &Path) -> Result<Walked, String> {
    let (mut files, mut skipped, mut pending) = (
        Vec::new(),
        Vec::new(),
        vec![(String::new(), dir.to_path_buf())],
    );
    while let Some((relative, path)) = pending.pop() {
        let shown = if relative.is_empty() { "." } else { &relative };
        let mut names = Vec::new();
        for entry in fs::read_dir(&path).map_err(|e| format!("cannot read {shown}: {e}"))? {
            names.push(
                entry
                    .map_err(|e| format!("cannot read {shown}: {e}"))?
                    .file_name(),
            );
        }
        names.sort();
        for entry_name in names.into_iter().rev() {
            let inner = path.join(&entry_name);
            let Some(text) = entry_name.to_str() else {
                skipped.push(format!("skipped {} (not UTF-8)", inner.display()));
                continue;
            };
            let inner_rel = if relative.is_empty() {
                text.to_string()
            } else {
                format!("{relative}/{text}")
            };
            let meta = fs::symlink_metadata(&inner)
                .map_err(|e| format!("cannot read {inner_rel}: {e}"))?;
            if meta.is_dir() {
                pending.push((inner_rel, inner));
            } else if meta.is_file() {
                files.push((inner_rel, inner));
            } else {
                skipped.push(inner_rel);
            }
        }
    }
    files.sort();
    skipped.sort();
    Ok((files, skipped))
}

fn stat(path: &Path) -> std::io::Result<Option<(u64, i64, u32)>> {
    use std::os::unix::fs::MetadataExt;
    let meta = fs::symlink_metadata(path)?;
    if !meta.is_file() {
        return Ok(None);
    }
    let mtime_ms = meta
        .mtime()
        .saturating_mul(1000)
        .saturating_add(meta.mtime_nsec() / 1_000_000);
    Ok(Some((meta.len(), mtime_ms, meta.mode() & 0o7777)))
}

fn read_stable(
    relative: &str,
    path: &Path,
    target: Option<&Path>,
) -> Result<Option<Entry>, String> {
    let cannot = |e: std::io::Error| format!("cannot read {relative}: {e}");
    for _ in 0..2 {
        let Some(before) = stat(path).map_err(cannot)? else {
            return Ok(None);
        };
        let (sha256, length) = match target {
            Some(target) => {
                let mut copy =
                    File::create(target).map_err(|e| format!("{}: {e}", target.display()))?;
                let (copied, length) =
                    super::stream_sha256(path, Some(&mut copy), None).map_err(cannot)?;
                let (again, _) = super::stream_sha256(path, None, None).map_err(cannot)?;
                if again != copied {
                    continue;
                }
                (copied, length)
            }
            None => super::stream_sha256(path, None, None).map_err(cannot)?,
        };
        if stat(path).map_err(cannot)? == Some(before) && length == before.0 {
            return Ok(Some(Entry {
                path: relative.to_string(),
                size: before.0,
                mtime_ms: before.1,
                mode: before.2,
                sha256,
            }));
        }
    }
    if let Some(target) = target {
        let _ = fs::remove_file(target);
    }
    Ok(None)
}

pub(super) fn base_manifest(
    root: &Path,
    base: Option<&Value>,
) -> Result<BTreeMap<String, Entry>, String> {
    let base = base.ok_or("no base bundle")?;
    if base["keys"].as_array().is_none_or(Vec::is_empty) {
        return Err("the base bundle was not stored".to_string());
    }
    let want = base["sync"]["manifest_sha256"]
        .as_str()
        .ok_or("the base bundle holds no notes folder")?;
    let bytes = fs::read(root.join(LOCAL_MANIFEST))
        .map_err(|e| format!("no local copy of its manifest: {e}"))?;
    if super::hex(&Sha256::digest(&bytes)) != want {
        return Err("the local copy of its manifest is not the stored one".to_string());
    }
    let manifest: Value =
        serde_json::from_slice(&bytes).map_err(|e| format!("its manifest does not read: {e}"))?;
    manifest["files"]
        .as_array()
        .ok_or("its manifest names no files")?
        .iter()
        .map(|e| {
            Entry::from_json(e)
                .map(|e| (e.path.clone(), e))
                .ok_or_else(|| "its manifest holds an entry it cannot read".to_string())
        })
        .collect()
}

pub(super) fn changed(now: &Entry, base: Option<&Entry>) -> bool {
    base.is_none_or(|b| b.size != now.size || b.mtime_ms != now.mtime_ms || b.sha256 != now.sha256)
}

fn take_part(run: &Run) -> Result<Part, String> {
    let (files, skipped) = walk(run.dir)?;
    let (base, base_manifest) = if run.full {
        (None, "not used: a full bundle".to_string())
    } else {
        match base_manifest(run.root, run.base) {
            Ok(base) => (Some(base), "used".to_string()),
            Err(why) => (None, format!("unusable: {why}")),
        }
    };
    let sync = run.stage.join("sync");
    let staged_files = sync.join("files");
    fs::create_dir_all(&staged_files).map_err(|e| format!("{}: {e}", staged_files.display()))?;
    let (mut entries, mut taken, mut changed_during_read) = (Vec::new(), Vec::new(), Vec::new());
    let (mut bytes, mut taken_bytes) = (0u64, 0u64);
    for (relative, path) in &files {
        let Some(read) = read_stable(relative, path, None)? else {
            changed_during_read.push(relative.clone());
            continue;
        };
        let entry = if base.is_none() || changed(&read, base.as_ref().and_then(|b| b.get(relative)))
        {
            let target = staged_files.join(relative);
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
            }
            let Some(copied) = read_stable(relative, path, Some(&target))? else {
                changed_during_read.push(relative.clone());
                continue;
            };
            taken.push(relative.clone());
            taken_bytes += copied.size;
            copied
        } else {
            read
        };
        bytes += entry.size;
        entries.push(entry);
    }
    let present: BTreeSet<&str> = files.iter().map(|(p, _)| p.as_str()).collect();
    let removed: Vec<String> = base
        .as_ref()
        .map(|b| {
            b.keys()
                .filter(|p| !present.contains(p.as_str()))
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    let manifest_bytes = serde_json::to_vec_pretty(&json!({
        "files": entries.iter().map(Entry::json).collect::<Vec<_>>(),
        "taken": taken, "removed": removed, "skipped": skipped,
        "changed_during_read": changed_during_read,
    }))
    .map_err(|e| e.to_string())?;
    fs::write(sync.join("manifest.json"), &manifest_bytes)
        .map_err(|e| format!("sync/manifest.json: {e}"))?;
    let manifest_sha256 = super::hex(&Sha256::digest(&manifest_bytes));
    let scan = scan(run.scan, &sync)?;
    let kind = if run.full { "full" } else { "incremental" };
    Ok(Part {
        record: json!({
            "dir": run.dir.display().to_string(), "kind": kind, "base_manifest": base_manifest,
            "files": entries.len(), "bytes": bytes, "taken": taken.len(),
            "taken_bytes": taken_bytes, "removed": removed.len(), "skipped": skipped,
            "changed_during_read": changed_during_read, "manifest_sha256": manifest_sha256,
            "scan": scan,
        }),
        manifest: json!({"kind": kind, "files": "sync/files", "manifest": "sync/manifest.json", "manifest_sha256": manifest_sha256}),
        local: Some(manifest_bytes),
    })
}

fn scan(tool: &str, staged: &Path) -> Result<Value, String> {
    if !Path::new(tool).is_file() {
        return Err(format!("the value scan {tool} is missing"));
    }
    let out = Command::new("python3")
        .args(["-I", tool])
        .arg(staged)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .map_err(|e| format!("the value scan did not run: {e}"))?;
    judge_scan(
        out.status.code(),
        &String::from_utf8_lossy(&out.stdout),
        &format!("{}/", staged.display()),
    )
}

pub(super) fn judge_scan(code: Option<i32>, stdout: &str, prefix: &str) -> Result<Value, String> {
    let unseen: Vec<(String, String)> = stdout
        .lines()
        .filter_map(|line| {
            let (why, path) = line.strip_prefix("not seen into (")?.split_once("): ")?;
            let path = path
                .strip_prefix(&format!("{prefix}files/"))
                .or_else(|| path.strip_prefix(prefix))
                .unwrap_or(path);
            Some((path.to_string(), why.to_string()))
        })
        .collect();
    match code {
        Some(0) => Ok(json!({"exit": 0, "unseen": []})),
        Some(1) => {
            Err("the value scan found a credential value or a private key block".to_string())
        }
        Some(3) => {
            let blind: BTreeSet<&str> = unseen
                .iter()
                .map(|(_, w)| w.as_str())
                .filter(|w| !SEARCHED_RAW.contains(w))
                .collect();
            if unseen.is_empty() || !blind.is_empty() {
                let whys = if blind.is_empty() {
                    "none named".to_string()
                } else {
                    blind.into_iter().collect::<Vec<_>>().join(", ")
                };
                return Err(format!(
                    "the value scan could not search {} place(s) ({whys})",
                    unseen.len()
                ));
            }
            let places: Vec<Value> = unseen
                .iter()
                .map(|(path, why)| json!({"path": path, "why": why}))
                .collect();
            Ok(json!({"exit": 3, "unseen": places}))
        }
        Some(code) => Err(format!("the value scan failed (exit {code})")),
        None => Err("the value scan was killed".to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Entry, LOCAL_MANIFEST, Run, base_manifest, changed, judge_scan, take, write_local,
    };
    use serde_json::{Value, json};
    use sha2::{Digest, Sha256};
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn sync_dir_scan_manifest_trust_and_incremental_contract() {
        // 1. Secret scan exit codes & unseen raw handling
        let pfx = "/w/.spawn-backup-bundle-1-ab0/stage/sync/";
        let raw = format!(
            "files: 3; not seen into: 3\n\
             not seen into (binary (NUL bytes)): {pfx}files/obj-7/shot.png\n\
             not seen into (not UTF-8 text): {pfx}files/a.bin\n\
             not seen into (high entropy): {pfx}manifest.json\n"
        );
        assert_eq!(
            judge_scan(Some(3), &raw, pfx).unwrap(),
            json!({"exit": 3, "unseen": [
                {"path": "obj-7/shot.png", "why": "binary (NUL bytes)"},
                {"path": "a.bin", "why": "not UTF-8 text"},
                {"path": "manifest.json", "why": "high entropy"},
            ]})
        );
        let blind = judge_scan(
            Some(3),
            &format!("{raw}not seen into (damaged zstd (ZstdError)): {pfx}files/old.zst\n"),
            pfx,
        )
        .unwrap_err();
        assert!(blind.contains("damaged zstd") && !blind.contains("old.zst"));
        assert!(judge_scan(Some(3), "files: 1\n", pfx).is_err());
        assert!(
            !judge_scan(Some(1), &format!("value in {pfx}files/leak.md\n"), pfx)
                .unwrap_err()
                .contains("leak.md")
        );
        assert!(
            judge_scan(Some(2), "", pfx).is_err()
                && judge_scan(Some(4), "", pfx).is_err()
                && judge_scan(None, "", pfx).is_err()
        );
        assert_eq!(
            judge_scan(Some(0), "files: 2\n", pfx).unwrap(),
            json!({"exit": 0, "unseen": []})
        );

        // 2. Base manifest trust & changed() detection
        let root = std::env::temp_dir().join(format!("spawn-sync-dir-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let entry = |p: &str, sz: u64, mt: i64, s: &str| Entry {
            path: p.into(),
            size: sz,
            mtime_ms: mt,
            mode: 0o644,
            sha256: s.into(),
        };
        let b_ent = entry("a.md", 2, 5, "ab");
        assert!(
            !changed(&b_ent, Some(&b_ent))
                && changed(&b_ent, None)
                && changed(&entry("a.md", 2, 6, "ab"), Some(&b_ent))
                && changed(&entry("a.md", 2, 5, "cd"), Some(&b_ent))
                && changed(&entry("a.md", 3, 5, "ab"), Some(&b_ent))
        );

        let manifest = json!({"files": [{"path": "a.md", "size": 2, "mtime_ms": 5, "mode": 420, "sha256": "ab"}]});
        let bytes = serde_json::to_vec_pretty(&manifest).unwrap();
        let sha = super::super::hex(&Sha256::digest(&bytes));
        let stored = json!({"keys": ["bundles/x"], "sync": {"manifest_sha256": sha}});
        assert_eq!(base_manifest(&root, None).unwrap_err(), "no base bundle");
        assert_eq!(
            base_manifest(
                &root,
                Some(&json!({"keys": [], "sync": {"manifest_sha256": sha}}))
            )
            .unwrap_err(),
            "the base bundle was not stored"
        );
        assert_eq!(
            base_manifest(
                &root,
                Some(&json!({"keys": ["k"], "sync": {"refused": "x"}}))
            )
            .unwrap_err(),
            "the base bundle holds no notes folder"
        );
        assert!(
            base_manifest(&root, Some(&stored))
                .unwrap_err()
                .starts_with("no local copy of its manifest")
        );
        write_local(&root, &bytes).unwrap();
        assert_eq!(
            base_manifest(&root, Some(&stored)).unwrap().get("a.md"),
            Some(&b_ent)
        );
        std::fs::write(
            root.join(LOCAL_MANIFEST),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();
        assert_eq!(
            base_manifest(&root, Some(&stored)).unwrap_err(),
            "the local copy of its manifest is not the stored one"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn sync_dir_full_incremental_take_and_unreadable_contract() {
        let root = std::env::temp_dir().join(format!("spawn-sync-take-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        // 3. Full + incremental take & unreadable dir refusal
        let (dir, ws) = (root.join("notes"), root.join("ws"));
        std::fs::create_dir_all(dir.join("obj")).unwrap();
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(dir.join("a.md"), "a\n").unwrap();
        std::fs::write(dir.join("obj/b.md"), "b\n").unwrap();
        std::fs::write(dir.join("gone.md"), "g\n").unwrap();
        std::os::unix::fs::symlink("obj", dir.join("latest")).unwrap();
        let tool = root.join("scan.py");
        std::fs::write(&tool, "import sys\nprint('files: 1')\nsys.exit(0)\n").unwrap();
        let tool_s = tool.display().to_string();

        let s1 = root.join("stage1");
        let p1 = take(&Run {
            dir: &dir,
            stage: &s1,
            full: true,
            base: None,
            root: &ws,
            scan: &tool_s,
        });
        assert_eq!(
            (
                &p1.record["kind"],
                &p1.record["files"],
                &p1.record["taken"],
                &p1.record["skipped"]
            ),
            (&json!("full"), &json!(3), &json!(3), &json!(["latest"]))
        );
        assert_eq!(
            p1.record["manifest_sha256"],
            super::super::hex(&Sha256::digest(
                std::fs::read(s1.join("sync/manifest.json")).unwrap()
            ))
        );
        assert!(!s1.join("sync/files/latest").exists());
        write_local(&ws, p1.local.as_deref().unwrap()).unwrap();

        std::fs::write(dir.join("a.md"), "a changed\n").unwrap();
        std::fs::write(dir.join("obj/c.md"), "c\n").unwrap();
        std::fs::remove_file(dir.join("gone.md")).unwrap();
        let s2 = root.join("stage2");
        let p2 = take(&Run {
            dir: &dir,
            stage: &s2,
            full: false,
            base: Some(&json!({"keys": ["bundles/x"], "sync": p1.record})),
            root: &ws,
            scan: &tool_s,
        });
        let m2: Value =
            serde_json::from_slice(&std::fs::read(s2.join("sync/manifest.json")).unwrap()).unwrap();
        assert_eq!(
            (
                &p2.record["base_manifest"],
                &p2.record["taken"],
                &p2.record["removed"],
                &m2["taken"],
                &m2["removed"]
            ),
            (
                &json!("used"),
                &json!(2),
                &json!(1),
                &json!(["a.md", "obj/c.md"]),
                &json!(["gone.md"])
            )
        );
        assert!(!s2.join("sync/files/obj/b.md").exists());

        std::fs::create_dir_all(dir.join("locked")).unwrap();
        std::fs::set_permissions(dir.join("locked"), std::fs::Permissions::from_mode(0o000))
            .unwrap();
        if std::fs::read_dir(dir.join("locked")).is_err() {
            let s3 = root.join("stage3");
            let p3 = take(&Run {
                dir: &dir,
                stage: &s3,
                full: true,
                base: None,
                root: &ws,
                scan: &tool_s,
            });
            assert!(
                p3.record["refused"].as_str().unwrap().contains("locked")
                    && !s3.join("sync").exists()
            );
        }
        std::fs::set_permissions(dir.join("locked"), std::fs::Permissions::from_mode(0o700))
            .unwrap();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn sync_dir_write_local_refuses_symlink_part() {
        let root = std::env::temp_dir().join(format!("spawn-sync-part-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let victim = root.join("victim");
        std::fs::write(&victim, b"keep").unwrap();
        std::os::unix::fs::symlink(&victim, root.join(format!("{LOCAL_MANIFEST}.part"))).unwrap();
        assert!(write_local(&root, b"new").is_err());
        assert_eq!(std::fs::read(&victim).unwrap(), b"keep");
        assert!(!root.join(LOCAL_MANIFEST).exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn sync_dir_write_local_replaces_stale_part_and_skips_non_utf8_names() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt as _;
        let root = std::env::temp_dir().join(format!("spawn-sync-stale-{}", std::process::id()));
        let dir = root.join("notes");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&dir).unwrap();
        let part = root.join(format!("{LOCAL_MANIFEST}.part"));
        std::fs::write(&part, b"stale").unwrap();
        write_local(&root, b"fresh").unwrap();
        assert_eq!(std::fs::read(root.join(LOCAL_MANIFEST)).unwrap(), b"fresh");
        assert!(!part.exists());
        std::fs::write(dir.join("ok.md"), b"ok").unwrap();
        let bad = OsString::from_vec(b"bad\xff.md".to_vec());
        std::fs::write(dir.join(&bad), b"bad").unwrap();
        let (files, skipped) = super::walk(&dir).unwrap();
        assert_eq!(
            files.iter().map(|(p, _)| p.as_str()).collect::<Vec<_>>(),
            vec!["ok.md"]
        );
        assert!(
            skipped.iter().any(|s| s.contains("not UTF-8")),
            "{skipped:?}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}

//! `spawn store put|plan|get|list|verify`: upload-only off-host segment store for transcripts & sessions.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use spawn_core::server_error::now_ms;

use super::{Key, Lock, Scratch, Settings, Stamp, hex, random_hex};
use crate::Flags;
use crate::config::env_value;

pub(super) const USAGE: &str = "usage: spawn store put --area transcripts|sessions [--from <dir>] [--root <dir>]\n       \
spawn store plan --area <area> [--from <dir>] [--root <dir>] [--list <file>]\n       \
spawn store get --area <area> --path <file> --into <dir> [--root <dir>]\n       \
spawn store list|verify --area <area> [--root <dir>]\n\
the bucket: SPAWN_STORE_BUCKET, one R2_BUCKETS lists in ~/.config/spawn/r2-store.env (SPAWN_STORE_ENV_FILE)";

const MANIFEST_VERSION: u32 = 2;
const SEGMENT_MAX: u64 = 64 * 1024 * 1024;
const CRED_STORE_R2: &str = "r2-store.credentials";

pub(crate) const AREAS: [&str; 2] = ["transcripts", "sessions"];
pub(crate) const KEEP_WRITES: [(&str, &str); 2] = [("", "transcripts"), ("", "sessions")];
pub(crate) const TEST_PREFIXES: [&str; 2] = ["locktest/", "probe/"];
pub(crate) const PARTIAL_MARK: &str = ".spawn-store-get.partial";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Entry {
    pub(crate) path: String,
    pub(crate) size: u64,
    pub(crate) mtime_ns: i128,
    pub(crate) sha256: String,
    pub(crate) segments: Vec<Segment>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Segment {
    pub(crate) offset: u64,
    pub(crate) length: u64,
    pub(crate) name: String,
    pub(crate) stored: u64,
    pub(crate) etag: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Manifest {
    pub(crate) version: u32,
    pub(crate) generation: u64,
    pub(crate) area: String,
    pub(crate) host: String,
    pub(crate) account: String,
    pub(crate) made_ms: i64,
    pub(crate) files: Vec<Entry>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Put {
    Written,
    Existed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Head {
    pub(crate) length: u64,
    pub(crate) etag: String,
    pub(crate) sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Listed {
    pub(crate) key: String,
    pub(crate) size: u64,
    pub(crate) etag: String,
}

pub(crate) trait Reader {
    fn head(&self, key: &str) -> Result<Option<Head>, String>;
    fn get(&self, key: &str) -> Result<Option<Vec<u8>>, String>;
    fn list(&self, prefix: &str) -> Result<Vec<Listed>, String>;
    fn sealed_with(&self, _key: &str) -> Result<String, String> {
        super::key_name(None)
    }
}

pub(crate) trait Bucket: Reader {
    fn put_new(&self, key: &str, file: &Path, sha256: &str) -> Result<Put, String>;
}

impl Bucket for Settings {
    fn put_new(&self, key: &str, file: &Path, sha256: &str) -> Result<Put, String> {
        super::put_new_object(self, key, file, sha256)
    }
}

impl Reader for Settings {
    fn head(&self, key: &str) -> Result<Option<Head>, String> {
        super::head_object(self, key)
    }
    fn get(&self, key: &str) -> Result<Option<Vec<u8>>, String> {
        super::get_object_bytes(self, key).map(|found| found.map(|(b, _)| b))
    }
    fn list(&self, prefix: &str) -> Result<Vec<Listed>, String> {
        super::list_prefix(self, prefix)
    }
    fn sealed_with(&self, key: &str) -> Result<String, String> {
        let response = super::bucket_request(self, &super::Req::new("HEAD", key))?;
        if response.status != 200 {
            return Err(format!("HEAD {key} answered {}", response.status));
        }
        super::object_key(key, &response.headers)
    }
}

struct ReadOnly<'a>(&'a Settings);

impl Reader for ReadOnly<'_> {
    fn head(&self, key: &str) -> Result<Option<Head>, String> {
        self.0.head(key)
    }
    fn get(&self, key: &str) -> Result<Option<Vec<u8>>, String> {
        self.0.get(key)
    }
    fn list(&self, prefix: &str) -> Result<Vec<Listed>, String> {
        self.0.list(prefix)
    }
    fn sealed_with(&self, key: &str) -> Result<String, String> {
        self.0.sealed_with(key)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Plan {
    Unchanged,
    Append { from: u64 },
    Whole,
}

pub(crate) fn plan(
    last: Option<&Entry>,
    size: u64,
    mtime_ns: i128,
    prefix_matches: impl FnOnce(&Entry) -> Result<bool, String>,
) -> Result<Plan, String> {
    let Some(last) = last else {
        return Ok(Plan::Whole);
    };
    if size == last.size && mtime_ns == last.mtime_ns {
        return Ok(Plan::Unchanged);
    }
    if size > last.size && prefix_matches(last)? {
        return Ok(Plan::Append { from: last.size });
    }
    Ok(Plan::Whole)
}

pub(crate) fn ranges(from: u64, size: u64, max: u64) -> Vec<(u64, u64)> {
    let (mut out, mut at, step) = (Vec::new(), from, max.max(1));
    while at < size {
        let len = (size - at).min(step);
        out.push((at, len));
        at += len;
    }
    out
}

pub(crate) fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    let mut block = [0u8; 64];
    if key.len() > 64 {
        block[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let inner = Sha256::new()
        .chain_update(block.map(|b| b ^ 0x36))
        .chain_update(data)
        .finalize();
    Sha256::new()
        .chain_update(block.map(|b| b ^ 0x5c))
        .chain_update(inner)
        .finalize()
        .into()
}

fn name_key_of(file: &Path) -> Result<[u8; 32], String> {
    let secret = crate::config::read_capped(
        super::private_file(file, "the backup key")?,
        &format!("the backup key {}", file.display()),
    )?;
    // FROZEN segment-name derivation domain label.
    Ok(Sha256::new()
        .chain_update(b"spawn store: segment names\0")
        .chain_update(&secret)
        .finalize()
        .into())
}

#[derive(Debug, Clone)]
pub(crate) struct Keys {
    pub(crate) prefix: String,
    pub(crate) area: String,
    pub(crate) host: String,
    pub(crate) account: String,
}

impl Keys {
    pub(crate) fn segment(&self, name: &str) -> String {
        let shard: String = name.chars().take(2).collect();
        format!("{}{}/segments/{shard}/{name}", self.prefix, self.area)
    }
    pub(crate) fn manifests(&self) -> String {
        format!(
            "{}{}/manifests/{}/{}/",
            self.prefix, self.area, self.host, self.account
        )
    }
    pub(crate) fn manifest(&self, generation: u64, stamp: &str, random: &str) -> String {
        format!(
            "{}{generation:012}-{stamp}-{random}.json.gpg",
            self.manifests()
        )
    }
}

pub(crate) fn locked_forever(bucket: &str) -> bool {
    bucket.ends_with("-keep")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    Keep,
    Work,
    Other,
}

pub(crate) fn kind(bucket: &str) -> Kind {
    if locked_forever(bucket) {
        Kind::Keep
    } else if bucket.ends_with("-work") {
        Kind::Work
    } else {
        Kind::Other
    }
}

pub(crate) fn may_write(
    prefix: &str,
    area: &str,
    bucket: &str,
    enabled: Option<&str>,
) -> Result<(), String> {
    let on = enabled == Some("1");
    let test = TEST_PREFIXES.iter().any(|t| prefix.starts_with(t));
    let k = kind(bucket);
    let allowed = match k {
        Kind::Keep => on && KEEP_WRITES.contains(&(prefix, area)),
        Kind::Work => test && AREAS.contains(&area),
        Kind::Other => false,
    };
    if allowed {
        return Ok(());
    }
    Err(match k {
        Kind::Keep if test => "refused: a test object (a locktest/ or probe/ prefix) goes only to the work bucket, never the keep bucket, whose objects are there for good".into(),
        Kind::Keep if !on => "refused: the store is switched off (SPAWN_STORE_ENABLED is not 1), so it writes nothing to the keep bucket".into(),
        Kind::Keep => format!("refused: the keep bucket takes only the store's own keys (no SPAWN_BACKUP_PREFIX; area transcripts or sessions), not {area} under {prefix:?}"),
        Kind::Work => format!("refused: the work bucket takes only a test object (a locktest/ or probe/ prefix, area transcripts or sessions), not {area} under {prefix:?}"),
        Kind::Other => "refused: SPAWN_STORE_BUCKET names neither the keep nor the work bucket (a name ending in -keep or -work); the store writes nowhere else (the old bucket is spawn backup's)".into(),
    })
}

pub(super) fn resolve_store_credential_path(
    cred_dir: Option<&Path>,
    explicit: Option<PathBuf>,
    home: &Path,
) -> Result<PathBuf, String> {
    if let Some(path) = crate::config::load_credential_file(cred_dir, CRED_STORE_R2)? {
        return Ok(path);
    }
    Ok(explicit.unwrap_or_else(|| home.join(".config/spawn/r2-store.env")))
}

pub(crate) fn store_r2(file: &Path, bucket: Option<&str>) -> Result<super::R2, String> {
    let what = format!("the store credential {}", file.display());
    let text = String::from_utf8(crate::config::read_capped(
        super::private_file(file, "the store credential")?,
        &what,
    )?)
    .map_err(|_| format!("{what} is not valid UTF-8"))?;
    let vars = super::parse_env_file(&text);
    let needed = |name: &str| {
        vars.get(name)
            .filter(|v| !v.trim().is_empty())
            .cloned()
            .ok_or_else(|| format!("{name} is not set in {}", file.display()))
    };
    let bucket = bucket
        .map(str::trim)
        .filter(|b| !b.is_empty())
        .ok_or("SPAWN_STORE_BUCKET is required: the bucket the store reads and writes")?;
    if !needed("R2_BUCKETS")?.split(',').any(|l| l.trim() == bucket) {
        return Err(format!(
            "SPAWN_STORE_BUCKET names a bucket R2_BUCKETS in {} does not list",
            file.display()
        ));
    }
    Ok(super::R2 {
        endpoint: needed("R2_ENDPOINT")?,
        bucket: bucket.to_string(),
        access_key: needed("R2_ACCESS_KEY_ID")?,
        secret_key: needed("R2_SECRET_ACCESS_KEY")?,
    })
}

#[derive(Debug, Clone)]
struct Source {
    path: String,
    file: PathBuf,
    size: u64,
    mtime_ns: i128,
}

fn mtime_ns(meta: &fs::Metadata) -> i128 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| i128::try_from(d.as_nanos()).unwrap_or(i128::MAX))
}

fn walk(
    base: &Path,
    dir: &Path,
    out: &mut Vec<Source>,
    said: &mut Vec<String>,
) -> Result<(), String> {
    let entries = match fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(format!("{}: {e}", dir.display())),
    };
    let mut entries: Vec<_> = entries.filter_map(Result::ok).collect();
    entries.sort_by_key(fs::DirEntry::file_name);
    for entry in entries {
        let path = entry.path();
        let meta = fs::symlink_metadata(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        let ft = meta.file_type();
        if ft.is_symlink() {
            said.push(format!("skipped {} (a symlink)", path.display()));
        } else if ft.is_dir() {
            walk(base, &path, out, said)?;
        } else if ft.is_file() {
            let rel = path
                .strip_prefix(base)
                .map_err(|_| format!("{} is not under {}", path.display(), base.display()))?;
            let Some(text) = rel.to_str() else {
                said.push(format!("skipped {} (not UTF-8)", path.display()));
                continue;
            };
            out.push(Source {
                path: text.to_string(),
                file: path,
                size: meta.len(),
                mtime_ns: mtime_ns(&meta),
            });
        }
    }
    Ok(())
}

fn sources(area: &str, from: &Path, said: &mut Vec<String>) -> Result<Vec<Source>, String> {
    let meta = fs::symlink_metadata(from).map_err(|e| format!("{}: {e}", from.display()))?;
    if !meta.file_type().is_dir() {
        return Err(format!(
            "{} is not a directory (a symlink is refused)",
            from.display()
        ));
    }
    let mut out = Vec::new();
    match area {
        "transcripts" => walk(from, from, &mut out, said)?,
        "sessions" => {
            for sub in ["projects", "file-history"] {
                let root = from.join(sub);
                match fs::symlink_metadata(&root) {
                    Ok(m) if !m.file_type().is_dir() => {
                        return Err(format!(
                            "{} is not a directory (a symlink is refused)",
                            root.display()
                        ));
                    }
                    Ok(_) => walk(from, &root, &mut out, said)?,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => return Err(format!("{}: {e}", root.display())),
                }
            }
            let history = from.join("history.jsonl");
            if let Ok(m) = fs::symlink_metadata(&history) {
                if m.file_type().is_file() {
                    out.push(Source {
                        path: "history.jsonl".to_string(),
                        file: history,
                        size: m.len(),
                        mtime_ns: mtime_ns(&m),
                    });
                } else {
                    said.push(format!(
                        "skipped {} (not a regular file)",
                        history.display()
                    ));
                }
            }
        }
        other => return Err(format!("unknown area {other} (transcripts or sessions)")),
    }
    out.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(out)
}

fn hash_prefix(file: &mut File, length: u64, hasher: &mut Sha256) -> Result<u64, String> {
    file.seek(SeekFrom::Start(0)).map_err(|e| e.to_string())?;
    let mut buf = vec![0u8; 64 * 1024];
    let mut rem = length;
    while rem > 0 {
        let want = usize::try_from(rem.min(buf.len() as u64)).unwrap_or(buf.len());
        let n = file.read(&mut buf[..want]).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        rem -= n as u64;
    }
    Ok(length - rem)
}

pub(crate) struct Store<'a, B: Reader> {
    pub(crate) bucket: &'a B,
    pub(crate) keys: Keys,
    pub(crate) name_key: [u8; 32],
    pub(crate) seal: &'a dyn Fn(&Path, &Path) -> Result<(), String>,
    pub(crate) open: &'a dyn Fn(&Path, &Path) -> Result<(), String>,
    pub(crate) scratch: &'a Path,
    pub(crate) nonce: &'a dyn Fn() -> Result<String, String>,
}

struct Sent {
    wrote: bool,
    stored: u64,
    etag: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Verified {
    pub(crate) named: u64,
    pub(crate) present: u64,
    pub(crate) missing: u64,
    pub(crate) wrong: u64,
    pub(crate) unnamed: u64,
    pub(crate) hashed: u64,
}

impl Verified {
    pub(crate) fn ok(&self) -> bool {
        self.missing == 0 && self.wrong == 0
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct PutCounts {
    pub(crate) files: u64,
    pub(crate) unchanged: u64,
    pub(crate) appended: u64,
    pub(crate) whole: u64,
    pub(crate) segments_written: u64,
    pub(crate) segments_found: u64,
    pub(crate) bytes_written: u64,
    pub(crate) manifest: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct PlanCounts {
    pub(crate) files: u64,
    pub(crate) unchanged: u64,
    pub(crate) appended: u64,
    pub(crate) whole: u64,
    pub(crate) bytes: u64,
    pub(crate) send: u64,
    pub(crate) by_group: BTreeMap<String, (u64, u64, u64)>,
    pub(crate) listed: Vec<(String, u64)>,
}

pub(crate) fn group(area: &str, path: &str) -> String {
    let parts: Vec<&str> = path.split('/').collect();
    let dirs = &parts[..parts.len() - 1];
    if dirs.is_empty() {
        return if area == "sessions" && path == "history.jsonl" {
            path.to_string()
        } else {
            "(top)".to_string()
        };
    }
    let depth = if area == "transcripts" { 1 } else { 2 };
    dirs[..depth.min(dirs.len())].join("/")
}

fn classify(source: &Source, previous: Option<&Entry>) -> Result<(Plan, File), String> {
    let mut file =
        File::open(&source.file).map_err(|e| format!("{}: {e}", source.file.display()))?;
    let p = plan(previous, source.size, source.mtime_ns, |last| {
        let mut h = Sha256::new();
        let got = hash_prefix(&mut file, last.size, &mut h)?;
        if got != last.size {
            return Err(format!("read {got} of {} bytes", last.size));
        }
        Ok(hex(&h.finalize()) == last.sha256)
    })?;
    Ok((p, file))
}

fn last_by_path(last: Option<&Manifest>, reuse: bool) -> BTreeMap<&str, &Entry> {
    last.filter(|_| reuse)
        .iter()
        .flat_map(|m| &m.files)
        .map(|e| (e.path.as_str(), e))
        .collect()
}

impl<B: Reader> Store<'_, B> {
    pub(crate) fn newest(&self) -> Result<Option<(String, Manifest)>, String> {
        let Some(key) = self.newest_key()? else {
            return Ok(None);
        };
        let manifest: Manifest = serde_json::from_slice(&self.open_object(&key)?)
            .map_err(|e| format!("the manifest {key}: {e}"))?;
        if manifest.version != MANIFEST_VERSION {
            return Err(format!(
                "the manifest {key} is of version {}, not {MANIFEST_VERSION}",
                manifest.version
            ));
        }
        Ok(Some((key, manifest)))
    }

    fn newest_key(&self) -> Result<Option<String>, String> {
        let prefix = self.keys.manifests();
        Ok(self
            .bucket
            .list(&prefix)?
            .into_iter()
            .map(|l| l.key)
            .filter(|k| {
                k.ends_with(".json.gpg")
                    && k.strip_prefix(&prefix)
                        .and_then(|r| r.get(..13))
                        .is_some_and(|h| {
                            h.ends_with('-') && h[..12].bytes().all(|b| b.is_ascii_digit())
                        })
            })
            .max())
    }

    fn open_object(&self, key: &str) -> Result<Vec<u8>, String> {
        let sealed = self
            .bucket
            .get(key)?
            .ok_or_else(|| format!("{key} is not in the bucket"))?;
        let at = self.scratch.join(format!("get-{}", random_hex(6)?));
        let opened = self.scratch.join(format!("open-{}", random_hex(6)?));
        fs::write(&at, &sealed).map_err(|e| format!("{}: {e}", at.display()))?;
        (self.open)(&at, &opened)?;
        let bytes = fs::read(&opened).map_err(|e| format!("{}: {e}", opened.display()));
        let _ = fs::remove_file(&at);
        let _ = fs::remove_file(&opened);
        bytes
    }

    fn plan(&self, sources: &[Source]) -> Result<PlanCounts, String> {
        let last = self.newest()?.map(|(_, m)| m);
        self.plan_after(sources, last.as_ref(), true)
    }

    fn plan_after(
        &self,
        sources: &[Source],
        last: Option<&Manifest>,
        reuse: bool,
    ) -> Result<PlanCounts, String> {
        let by_path = last_by_path(last, reuse);
        let mut counts = PlanCounts::default();
        for source in sources {
            let (p, _) = classify(source, by_path.get(source.path.as_str()).copied())?;
            let send = match p {
                Plan::Unchanged => {
                    counts.unchanged += 1;
                    0
                }
                Plan::Append { from } => {
                    counts.appended += 1;
                    source.size - from
                }
                Plan::Whole => {
                    counts.whole += 1;
                    source.size
                }
            };
            counts.files += 1;
            counts.bytes += source.size;
            counts.send += send;
            let g = counts
                .by_group
                .entry(group(&self.keys.area, &source.path))
                .or_default();
            g.0 += 1;
            g.1 += source.size;
            g.2 += send;
            counts.listed.push((source.path.clone(), source.size));
        }
        Ok(counts)
    }
}

impl<B: Bucket> Store<'_, B> {
    fn send(&self, key: &str, bytes: &[u8]) -> Result<Sent, String> {
        if let Some(head) = self.bucket.head(key)? {
            single_put(key, &head.etag)?;
            return Ok(Sent {
                wrote: false,
                stored: head.length,
                etag: head.etag,
            });
        }
        let plain = self.scratch.join(format!("plain-{}", random_hex(6)?));
        let sealed = self.scratch.join(format!("sealed-{}", random_hex(6)?));
        fs::write(&plain, bytes).map_err(|e| format!("{}: {e}", plain.display()))?;
        let result = (|| {
            (self.seal)(&plain, &sealed)?;
            let length = super::file_len(&sealed)?;
            let md5 = super::md5_file(&sealed)?;
            let sealed_sha256 = super::sha256_file(&sealed)?;
            let wrote = self.bucket.put_new(key, &sealed, &sealed_sha256)? == Put::Written;
            let head = self
                .bucket
                .head(key)?
                .ok_or_else(|| format!("{key}: not there after its PUT"))?;
            single_put(key, &head.etag)?;
            if wrote && (head.length != length || head.etag != md5 || head.sha256 != sealed_sha256)
            {
                return Err(format!(
                    "{key}: read back {} bytes, ETag {:?}, sha256 {}; sent {length} bytes, MD5 {md5:?}, sha256 {sealed_sha256}",
                    head.length, head.etag, head.sha256
                ));
            }
            Ok(Sent {
                wrote,
                stored: head.length,
                etag: head.etag,
            })
        })();
        let _ = fs::remove_file(&plain);
        let _ = fs::remove_file(&sealed);
        result
    }

    fn segment(
        &self,
        name: &str,
        bytes: &[u8],
        known: &mut BTreeMap<String, (u64, String)>,
        counts: &mut PutCounts,
    ) -> Result<(u64, String), String> {
        if let Some(held) = known.get(name) {
            return Ok(held.clone());
        }
        let key = self.keys.segment(name);
        let sent = self.send(&key, bytes)?;
        if sent.wrote {
            counts.segments_written += 1;
            counts.bytes_written += sent.stored;
        } else {
            self.adopt(&key, name, bytes)?;
            counts.segments_found += 1;
        }
        known.insert(name.to_string(), (sent.stored, sent.etag.clone()));
        Ok((sent.stored, sent.etag))
    }

    fn adopt(&self, key: &str, name: &str, bytes: &[u8]) -> Result<(), String> {
        let found = self
            .open_object(key)
            .map_err(|e| format!("{key}: found, but cannot be read back: {e}"))?;
        if found.len() != bytes.len() || hex(&hmac_sha256(&self.name_key, &found)) != name {
            return Err(format!(
                "{key}: the object found there is not this segment ({} bytes against {}); not adopted, nothing written over it",
                found.len(),
                bytes.len()
            ));
        }
        Ok(())
    }

    fn put(&self, sources: &[Source], made_ms: i64) -> Result<PutCounts, String> {
        let last = self.newest()?.map(|(_, m)| m);
        self.put_after(sources, made_ms, last.as_ref(), true)
    }

    fn put_after(
        &self,
        sources: &[Source],
        made_ms: i64,
        last: Option<&Manifest>,
        reuse: bool,
    ) -> Result<PutCounts, String> {
        let generation = last.map_or(0, |m| m.generation) + 1;
        let by_path = last_by_path(last, reuse);
        let mut known: BTreeMap<String, (u64, String)> = by_path
            .values()
            .flat_map(|e| {
                e.segments
                    .iter()
                    .map(|s| (s.name.clone(), (s.stored, s.etag.clone())))
            })
            .collect();
        let (mut counts, mut files) = (PutCounts::default(), Vec::new());
        for source in sources {
            counts.files += 1;
            let previous = by_path.get(source.path.as_str()).copied();
            let (p, mut file) = classify(source, previous)?;
            let (from, mut segments) = match (p, previous) {
                (Plan::Unchanged, Some(entry)) => {
                    counts.unchanged += 1;
                    files.push(entry.clone());
                    continue;
                }
                (Plan::Append { from }, Some(entry)) => {
                    counts.appended += 1;
                    (from, entry.segments.clone())
                }
                _ => {
                    counts.whole += 1;
                    (0, Vec::new())
                }
            };
            let mut whole = Sha256::new();
            hash_prefix(&mut file, from, &mut whole)
                .map_err(|e| format!("{}: {e}", source.file.display()))?;
            for (offset, length) in ranges(from, source.size, SEGMENT_MAX) {
                let mut bytes = Vec::with_capacity(usize::try_from(length).unwrap_or(0));
                (&mut file)
                    .take(length)
                    .read_to_end(&mut bytes)
                    .map_err(|e| format!("{}: {e}", source.file.display()))?;
                if bytes.len() as u64 != length {
                    return Err(format!(
                        "{}: shorter than listed ({} of {length} bytes at {offset}): changed while read",
                        source.file.display(),
                        bytes.len()
                    ));
                }
                whole.update(&bytes);
                let name = hex(&hmac_sha256(&self.name_key, &bytes));
                let (stored, etag) = self.segment(&name, &bytes, &mut known, &mut counts)?;
                segments.push(Segment {
                    offset,
                    length,
                    name,
                    stored,
                    etag,
                });
            }
            files.push(Entry {
                path: source.path.clone(),
                size: source.size,
                mtime_ns: source.mtime_ns,
                sha256: hex(&whole.finalize()),
                segments,
            });
        }
        let manifest = Manifest {
            version: MANIFEST_VERSION,
            generation,
            area: self.keys.area.clone(),
            host: self.keys.host.clone(),
            account: self.keys.account.clone(),
            made_ms,
            files,
        };
        let text = serde_json::to_vec(&manifest).map_err(|e| e.to_string())?;
        let key = self
            .keys
            .manifest(generation, &Stamp::at(made_ms).text(), &(self.nonce)()?);
        let sent = self.send(&key, &text)?;
        if !sent.wrote {
            return Err(format!("{key}: a manifest key that already existed"));
        }
        counts.bytes_written += sent.stored;
        counts.manifest = key;
        Ok(counts)
    }

    pub(crate) fn rebuild(&self, entry: &Entry) -> Result<Vec<u8>, String> {
        let mut bytes = Vec::with_capacity(usize::try_from(entry.size).unwrap_or(0));
        for seg in &entry.segments {
            if seg.offset != bytes.len() as u64 {
                return Err(format!(
                    "{}: a segment at {} after {} bytes",
                    entry.path,
                    seg.offset,
                    bytes.len()
                ));
            }
            let part = self.open_object(&self.keys.segment(&seg.name))?;
            if part.len() as u64 != seg.length
                || hex(&hmac_sha256(&self.name_key, &part)) != seg.name
            {
                return Err(format!(
                    "{}: the segment {} is not what was sent",
                    entry.path, seg.name
                ));
            }
            bytes.extend_from_slice(&part);
        }
        if bytes.len() as u64 != entry.size || hex(&Sha256::digest(&bytes)) != entry.sha256 {
            return Err(format!(
                "{}: rebuilt, it is not the file the manifest names",
                entry.path
            ));
        }
        Ok(bytes)
    }

    pub(crate) fn verify(&self, manifest: &Manifest) -> Result<Verified, String> {
        let named: BTreeMap<String, (u64, &str)> = manifest
            .files
            .iter()
            .flat_map(|e| &e.segments)
            .map(|s| (self.keys.segment(&s.name), (s.stored, s.etag.as_str())))
            .collect();
        let held: BTreeMap<String, (u64, String)> = self
            .bucket
            .list(&format!("{}{}/segments/", self.keys.prefix, self.keys.area))?
            .into_iter()
            .map(|l| (l.key, (l.size, l.etag)))
            .collect();
        let mut found = Verified {
            named: named.len() as u64,
            ..Verified::default()
        };
        for (key, (stored, etag)) in &named {
            match held.get(key) {
                None => found.missing += 1,
                Some((s, e)) if s == stored && e == etag => found.present += 1,
                Some(_) => found.wrong += 1,
            }
        }
        found.unnamed = held.keys().filter(|k| !named.contains_key(*k)).count() as u64;
        let mut sample: Vec<&Entry> = manifest.files.iter().take(2).collect();
        if let Some(largest) = manifest.files.iter().max_by_key(|e| e.size)
            && !sample.iter().any(|e| e.path == largest.path)
        {
            sample.push(largest);
        }
        if found.ok() {
            for entry in sample {
                self.rebuild(entry)?;
                found.hashed += 1;
            }
        }
        Ok(found)
    }
}

fn single_put(key: &str, etag: &str) -> Result<(), String> {
    if etag.len() == 32
        && etag
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        Ok(())
    } else {
        Err(format!(
            "{key}: ETag {etag:?} is not one PUT's MD5 (a multipart object?); not recorded"
        ))
    }
}

pub(crate) fn restore(into: &Path, path: &str, bytes: &[u8]) -> Result<(), String> {
    restore_with(into, path, bytes, |file| file.write_all(bytes))
}

pub(crate) fn restore_with(
    into: &Path,
    path: &str,
    bytes: &[u8],
    write: impl FnOnce(&mut File) -> std::io::Result<()>,
) -> Result<(), String> {
    use spawn_host::agent_files::Created;
    let relative = spawn_host::tree_path::TreePath::from_bytes(path.as_bytes());
    let confirm = |file: &mut File| {
        let mut held = Vec::with_capacity(bytes.len());
        file.take(bytes.len() as u64 + 1).read_to_end(&mut held)?;
        if held == bytes {
            Ok(())
        } else {
            Err(std::io::Error::other(format!(
                "the file holds {} bytes, not the {} verified (changed while written)",
                held.len(),
                bytes.len()
            )))
        }
    };
    match spawn_host::agent_files::create_with(into, &relative, PARTIAL_MARK, write, confirm) {
        Ok(Created::Written) => Ok(()),
        Ok(Created::Exists(taken)) => Err(format!(
            "refused: {} already holds something at {taken}; nothing written",
            into.display()
        )),
        Ok(Created::Partial { partial, why }) => Err(format!(
            "{path}: not restored ({why}); the bytes written are left at {} (a partial restore: nothing was removed, and a restore into the same place refuses until it is moved away)",
            into.join(partial.as_path()).display()
        )),
        Ok(Created::Unkept { why }) => Err(format!(
            "{path}: not restored ({why}); the bytes written have no name: nothing was named, moved or removed"
        )),
        Err(e) => Err(format!("refused: {path} under {}: {e}", into.display())),
    }
}

pub(crate) fn command(arguments: &[String]) -> Result<i32, String> {
    let Some(verb) = arguments.first() else {
        return Err(USAGE.to_string());
    };
    let flags = Flags::parse(&arguments[1..]).map_err(|e| format!("{e}\n{USAGE}"))?;
    let area = flags
        .get("area")
        .ok_or_else(|| format!("--area is required\n{USAGE}"))?;
    if !AREAS.contains(&area.as_str()) {
        return Err(format!(
            "unknown area {area} (transcripts or sessions)\n{USAGE}"
        ));
    }
    let credential = resolve_store_credential_path(
        env_value("CREDENTIALS_DIRECTORY").as_deref().map(Path::new),
        env_value("SPAWN_STORE_ENV_FILE").map(PathBuf::from),
        &super::home(),
    )?;
    let settings = Settings::with_r2(&flags, || {
        store_r2(&credential, env_value("SPAWN_STORE_BUCKET").as_deref())
    })?;
    let scratch = Scratch::new("store")?;
    let keys = Keys {
        prefix: settings.prefix.clone(),
        area: area.clone(),
        host: host_name(),
        account: env_value("USER").unwrap_or_else(|| "unknown".to_string()),
    };
    let seal = |i: &Path, o: &Path| super::seal(&settings, i, o);
    let open = |i: &Path, o: &Path| super::decrypt(&settings, i, o);
    let store = Store {
        bucket: &settings,
        keys,
        name_key: name_key_of(&settings.key_file)?,
        seal: &seal,
        open: &open,
        scratch: &scratch.path,
        nonce: &|| random_hex(4),
    };
    let sealing = settings
        .seal
        .as_ref()
        .map(|k| k.name.clone())
        .map_err(Clone::clone)?;
    let older_key = match older_key(&store, &sealing) {
        Ok(k) => k,
        Err(reason) => {
            eprintln!("spawn store {verb}: {reason}");
            return Ok(2);
        }
    };
    let open_older = |i: &Path, o: &Path| match &older_key {
        Some(k) => super::decrypt_with(k, i, o),
        None => Err("no other key".to_string()),
    };
    let older = older_key
        .as_ref()
        .map(|k| -> Result<Store<'_, Settings>, String> {
            Ok(Store {
                bucket: &settings,
                keys: store.keys.clone(),
                name_key: name_key_of(&k.file)?,
                seal: &seal,
                open: &open_older,
                scratch: &scratch.path,
                nonce: &|| random_hex(4),
            })
        })
        .transpose()?;
    let reading = older.as_ref().unwrap_or(&store);
    match verb.as_str() {
        "put" => put_verb(&store, older.as_ref(), &settings, &flags, &area, &sealing),
        "plan" => {
            let reader = ReadOnly(&settings);
            let planner = Store {
                bucket: &reader,
                keys: store.keys.clone(),
                name_key: store.name_key,
                seal: store.seal,
                open: store.open,
                scratch: store.scratch,
                nonce: store.nonce,
            };
            plan_verb(&planner, older.as_ref(), &settings, &flags, &area)
        }
        "get" => get_verb(reading, &flags, &area),
        "list" => list_verb(reading, &area),
        "verify" => verify_verb(reading, &area),
        other => Err(format!("unknown store command {other}\n{USAGE}")),
    }
}

fn older_key<B: Reader>(store: &Store<'_, B>, sealing: &str) -> Result<Option<Key>, String> {
    let Some(newest) = store.newest_key()? else {
        return Ok(None);
    };
    let named = store.bucket.sealed_with(&newest)?;
    if named == sealing {
        return Ok(None);
    }
    super::reading_key(&named, "the last manifest").map(Some)
}

fn list_verb(store: &Store<'_, Settings>, area: &str) -> Result<i32, String> {
    let listed = store.bucket.list(&store.keys.manifests())?;
    println!("store list {area}: {} manifest(s)", listed.len());
    if let Some((key, manifest)) = store.newest()? {
        println!("newest {key}");
        for e in &manifest.files {
            println!("{} {} {} {}", e.path, e.size, e.sha256, e.segments.len());
        }
    }
    Ok(0)
}

fn verify_verb(store: &Store<'_, Settings>, area: &str) -> Result<i32, String> {
    let (key, manifest) = store
        .newest()?
        .ok_or("no manifest in the bucket for this area, host and account")?;
    let found = store.verify(&manifest)?;
    println!(
        "store verify {area}: {key}: {} file(s), {} object(s) named: {} present with their size and MD5, {} missing, {} of another size or MD5; {} not named by it; {} file(s) rebuilt and hashed",
        manifest.files.len(),
        found.named,
        found.present,
        found.missing,
        found.wrong,
        found.unnamed,
        found.hashed
    );
    Ok(i32::from(!found.ok()))
}

fn put_verb(
    store: &Store<'_, Settings>,
    older: Option<&Store<'_, Settings>>,
    settings: &Settings,
    flags: &Flags,
    area: &str,
    sealing: &str,
) -> Result<i32, String> {
    may_write(
        &settings.prefix,
        area,
        &settings.r2.bucket,
        env_value("SPAWN_STORE_ENABLED").as_deref(),
    )?;
    let _lock = Lock::acquire(&settings.root)?;
    let mut said = Vec::new();
    let srcs = sources(area, &from_dir(settings, flags, area), &mut said)?;
    for line in &said {
        println!("store put {area}: {line}");
    }
    let counts = match older {
        Some(older) => {
            let last = older.newest()?.map(|(_, m)| m);
            store.put_after(&srcs, now_ms(), last.as_ref(), false)?
        }
        None => store.put(&srcs, now_ms())?,
    };
    println!("store put {area}: {}", put_summary(&counts));
    let record = serde_json::json!({
        "type": "backup.stored", "sealed_with": sealing, "area": area,
        "host": store.keys.host, "account": store.keys.account, "manifest": counts.manifest,
        "files": counts.files, "unchanged": counts.unchanged, "grown": counts.appended,
        "whole": counts.whole, "segments_written": counts.segments_written,
        "segments_found": counts.segments_found, "bytes_written": counts.bytes_written,
    });
    crate::config::open_store()?
        .backup_record(&record)
        .map_err(|e| format!("backup.stored: {e}"))?;
    Ok(0)
}

fn from_dir(settings: &Settings, flags: &Flags, area: &str) -> PathBuf {
    match flags.get("from") {
        Some(from) => PathBuf::from(from),
        None if area == "transcripts" => settings.root.join(spawn_host::TRANSCRIPT_DIRECTORY),
        None => claude_dir(crate::config::env_value, &super::home()),
    }
}

pub(super) fn claude_dir(lookup: impl Fn(&str) -> Option<String>, home: &Path) -> PathBuf {
    let with_home =
        |name: &str| lookup(name).or_else(|| (name == "HOME").then(|| home.display().to_string()));
    match crate::runtime::claude_config_dir(with_home) {
        Ok(Some(dir)) => PathBuf::from(dir),
        _ => home.join(".claude"),
    }
}

fn files_text(files: u64, unchanged: u64, grown: u64, whole: u64) -> String {
    format!("{files} file(s): {unchanged} unchanged, {grown} grown, {whole} whole")
}

pub(crate) fn put_summary(c: &PutCounts) -> String {
    format!(
        "{}; {} segment(s) written ({} bytes), {} already there; manifest {}",
        files_text(c.files, c.unchanged, c.appended, c.whole),
        c.segments_written,
        c.bytes_written,
        c.segments_found,
        c.manifest
    )
}

pub(crate) fn plan_summary(c: &PlanCounts) -> String {
    format!(
        "{}; {} bytes, {} of them to send (before encryption; a segment already in the bucket is not sent again)",
        files_text(c.files, c.unchanged, c.appended, c.whole),
        c.bytes,
        c.send
    )
}

fn plan_verb<R: Reader>(
    store: &Store<'_, R>,
    older: Option<&Store<'_, Settings>>,
    settings: &Settings,
    flags: &Flags,
    area: &str,
) -> Result<i32, String> {
    let mut list = flags
        .get("list")
        .map(|p| create_list(Path::new(&p)))
        .transpose()?;
    let mut said = Vec::new();
    let srcs = sources(area, &from_dir(settings, flags, area), &mut said)?;
    let counts = match older {
        Some(older) => {
            let prev = older.newest()?.map(|(_, m)| m);
            store.plan_after(&srcs, prev.as_ref(), false)?
        }
        None => store.plan(&srcs)?,
    };
    let bucket = match kind(&settings.r2.bucket) {
        Kind::Keep => "keep",
        Kind::Work => "work",
        Kind::Other => "other",
    };
    for line in plan_lines(area, bucket, &settings.prefix, &said, &counts) {
        println!("{line}");
    }
    if let Some(file) = list.as_mut() {
        write_list(file, &counts.listed)?;
    }
    Ok(0)
}

pub(crate) fn plan_lines(
    area: &str,
    bucket: &str,
    prefix: &str,
    said: &[String],
    counts: &PlanCounts,
) -> Vec<String> {
    let mut skipped: BTreeMap<&str, u64> = BTreeMap::new();
    for line in said {
        let why = line
            .rfind(" (")
            .and_then(|at| line[at + 2..].strip_suffix(')'))
            .unwrap_or("other");
        *skipped.entry(why).or_default() += 1;
    }
    let mut lines: Vec<String> = skipped
        .into_iter()
        .map(|(why, count)| {
            format!("store plan {area}: {count} entry(ies) skipped as put skips them ({why})")
        })
        .collect();
    lines.push(format!(
        "store plan {area}: the {bucket} bucket, prefix {prefix:?}; nothing is sent"
    ));
    lines.push(format!("store plan {area}: {}", plan_summary(counts)));
    for (g, (files, bytes, send)) in &counts.by_group {
        lines.push(format!(
            "store plan {area}: {g}: {files} file(s), {bytes} bytes, {send} to send"
        ));
    }
    lines
}

pub(crate) fn create_list(path: &Path) -> Result<File, String> {
    use std::os::unix::fs::OpenOptionsExt as _;
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map_err(|e| format!("--list {}: {e} (never written over)", path.display()))
}

pub(crate) fn write_list(file: &mut File, listed: &[(String, u64)]) -> Result<(), String> {
    for (path, size) in listed {
        let quoted = serde_json::to_string(path).map_err(|e| e.to_string())?;
        writeln!(file, "{size}\t{quoted}").map_err(|e| format!("--list: {e}"))?;
    }
    file.sync_all().map_err(|e| format!("--list: {e}"))
}

fn get_verb(store: &Store<'_, Settings>, flags: &Flags, area: &str) -> Result<i32, String> {
    let path = flags
        .get("path")
        .ok_or_else(|| format!("--path is required\n{USAGE}"))?;
    let into = PathBuf::from(
        flags
            .get("into")
            .ok_or_else(|| format!("--into is required\n{USAGE}"))?,
    );
    let (_, manifest) = store
        .newest()?
        .ok_or("no manifest in the bucket for this area, host and account")?;
    let entry = manifest
        .files
        .iter()
        .find(|e| e.path == path)
        .ok_or_else(|| format!("{path} is not in the newest manifest"))?;
    let bytes = store.rebuild(entry)?;
    restore(&into, &entry.path, &bytes)?;
    println!(
        "store get {area}: {} ({} bytes, sha256 {})",
        into.join(&entry.path).display(),
        entry.size,
        entry.sha256
    );
    Ok(0)
}

fn host_name() -> String {
    fs::read_to_string("/etc/hostname")
        .ok()
        .map(|n| n.trim().to_string())
        .filter(|n| {
            !n.is_empty()
                && n.chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.')
        })
        .unwrap_or_else(|| "host".to_string())
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod audit131_tests {
    use super::Keys;

    #[test]
    fn segment_shard_is_utf8_boundary_safe() {
        let keys = Keys {
            prefix: "p/".into(),
            area: "transcripts".into(),
            host: "h".into(),
            account: "a".into(),
        };
        assert_eq!(keys.segment("abcdef"), "p/transcripts/segments/ab/abcdef");
        assert_eq!(keys.segment("éclair"), "p/transcripts/segments/éc/éclair");
        assert_eq!(keys.segment("é"), "p/transcripts/segments/é/é");
        assert_eq!(keys.segment(""), "p/transcripts/segments//");
    }
}

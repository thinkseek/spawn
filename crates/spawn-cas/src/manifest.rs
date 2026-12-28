//! manifest-v1: data snapshot manifests and `pins/prov/<ref>` retention pins.

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs;
use std::io::{self, Read};
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Component, Path, PathBuf};

use crate::store::{check_name, open_nofollow, open_plain_file};
use crate::{Algo, CasError, Digest, NS_DATA, Store, is_hex64, sha256_of, sha256_reader};

pub(crate) const MANIFEST_V1: &str = "manifest-v1";
/// The pin owner of data snapshots (`pins/prov/<ref>`).
pub const PROV_PIN_OWNER: &str = "prov";
/// How many snapshots of a data ref its pin keeps whole, newest first.
pub const KEEP_SNAPSHOTS: usize = 3;

const SNAPSHOT_LINE: &str = "# snapshot ";
const MANIFESTS_LINE: &str = "# manifests";

#[derive(Debug, Default)]
struct SnapshotPin {
    snapshots: Vec<(Digest, Vec<Digest>)>,
    manifests: Vec<Digest>,
}

/// One regular file of a snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManifestEntry {
    /// Path relative to the snapshot root.
    pub path: Vec<u8>,
    /// SHA-256 digest of the file's bytes.
    pub digest: Digest,
    /// File size when built; `None` when parsed.
    pub size: Option<u64>,
}

/// A manifest-v1: regular files of a snapshot, sorted bytewise, each once.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Manifest {
    entries: Vec<ManifestEntry>,
}

fn bad(line: usize, reason: &'static str) -> CasError {
    CasError::BadManifest { line, reason }
}

fn valid_path(path: &[u8]) -> Result<(), &'static str> {
    if path.is_empty() {
        Err("an empty path")
    } else if path.contains(&b'\n') {
        Err("a path with a newline")
    } else if path.contains(&0) {
        Err("a path with a NUL byte")
    } else if path
        .split(|&b| b == b'/')
        .any(|p| matches!(p, b"" | b"." | b".."))
    {
        Err("not a plain relative path")
    } else {
        Ok(())
    }
}

impl Manifest {
    /// Build a manifest from `entries`, validating paths and rejecting duplicates.
    pub fn from_entries(mut entries: Vec<ManifestEntry>) -> Result<Self, CasError> {
        entries.sort_by(|l, r| l.path.cmp(&r.path));
        for (at, entry) in entries.iter().enumerate() {
            valid_path(&entry.path).map_err(|r| bad(at + 1, r))?;
            if entry.digest.algo() != Algo::Sha256 {
                return Err(bad(at + 1, "a manifest-v1 digest is SHA-256"));
            }
            if at > 0 && entries[at - 1].path == entry.path {
                return Err(bad(at + 1, "a path twice"));
            }
        }
        Ok(Self { entries })
    }

    /// Walk `root` and hash every regular file without following symlinks.
    pub fn build(root: &Path) -> Result<Self, CasError> {
        let root = fs::canonicalize(root)?;
        if !fs::symlink_metadata(&root)?.is_dir() {
            return Err(CasError::NotPlain(root));
        }
        let mut entries = Vec::new();
        walk(&root, &root, &mut Vec::new(), &mut entries)?;
        Self::from_entries(entries)
    }

    /// Parse manifest-v1 bytes (`<64 hex>  <path>\n`, strictly sorted bytewise).
    pub fn parse(bytes: &[u8]) -> Result<Self, CasError> {
        let mut entries: Vec<ManifestEntry> = Vec::new();
        if bytes.is_empty() {
            return Ok(Self { entries });
        }
        let Some(body) = bytes.strip_suffix(b"\n") else {
            return Err(bad(
                bytes.split(|&b| b == b'\n').count(),
                "the last line is not ended",
            ));
        };
        for (at, line) in body.split(|&b| b == b'\n').enumerate() {
            let number = at + 1;
            if line.len() < 67 || &line[64..66] != b"  " {
                return Err(bad(number, "not <64 hex>  <path>"));
            }
            let hex = std::str::from_utf8(&line[..64]).map_err(|_| bad(number, "not hex"))?;
            if !is_hex64(hex) {
                return Err(bad(number, "not 64 lowercase hex digits"));
            }
            let path = line[66..].to_vec();
            valid_path(&path).map_err(|r| bad(number, r))?;
            if entries.last().is_some_and(|last| last.path >= path) {
                return Err(bad(number, "not sorted bytewise, or a path twice"));
            }
            entries.push(ManifestEntry {
                path,
                digest: Digest::from_parts(Algo::Sha256, hex)?,
                size: None,
            });
        }
        Ok(Self { entries })
    }

    /// The files, sorted bytewise.
    pub fn entries(&self) -> &[ManifestEntry] {
        &self.entries
    }

    /// Number of files.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether the manifest lists no file.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Canonical `tree_sha256_v1` line list bytes.
    pub fn text(&self) -> Vec<u8> {
        let mut text = Vec::with_capacity(self.entries.len() * 100);
        for entry in &self.entries {
            text.extend_from_slice(entry.digest.hex().as_bytes());
            text.extend_from_slice(b"  ");
            text.extend_from_slice(&entry.path);
            text.push(b'\n');
        }
        text
    }

    /// The snapshot's identity (`sha256:<tree_sha256_v1>`).
    pub fn digest(&self) -> Digest {
        sha256_of(&self.text())
    }

    /// Total bytes across entries (`0` for a parsed manifest).
    pub fn bytes(&self) -> u64 {
        self.entries.iter().filter_map(|e| e.size).sum()
    }

    /// Entries under top-level directory `top`, with paths relative to it.
    #[must_use]
    pub fn subtree(&self, top: &[u8]) -> Self {
        let mut prefix = top.to_vec();
        prefix.push(b'/');
        let from = self
            .entries
            .partition_point(|e| e.path.as_slice() < prefix.as_slice());
        Self {
            entries: self.entries[from..]
                .iter()
                .map_while(|e| {
                    e.path
                        .strip_prefix(prefix.as_slice())
                        .map(|rest| ManifestEntry {
                            path: rest.to_vec(),
                            digest: e.digest.clone(),
                            size: e.size,
                        })
                })
                .collect(),
        }
    }

    /// Distinct file digests listed in this manifest.
    pub fn object_digests(&self) -> BTreeSet<Digest> {
        self.entries.iter().map(|e| e.digest.clone()).collect()
    }
}

fn lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

const MAX_SYMLINK_HOPS: usize = 40;

fn resolved(path: &Path) -> PathBuf {
    resolved_at(path, 0)
}

fn resolved_at(path: &Path, hops: usize) -> PathBuf {
    if hops > MAX_SYMLINK_HOPS {
        return PathBuf::new();
    }
    let mut existing = path.to_path_buf();
    let mut rest = Vec::new();
    loop {
        match fs::canonicalize(&existing) {
            Ok(mut real) => {
                for part in rest.iter().rev() {
                    real.push(part);
                }
                return lexical(&real);
            }
            Err(e) if e.raw_os_error() == Some(libc::ELOOP) => return PathBuf::new(),
            Err(_) => {
                if let Ok(meta) = fs::symlink_metadata(&existing)
                    && meta.file_type().is_symlink()
                    && let Ok(target) = fs::read_link(&existing)
                {
                    let base = existing.parent().unwrap_or(Path::new(""));
                    let mut expanded = lexical(&base.join(target));
                    for part in rest.iter().rev() {
                        expanded.push(part);
                    }
                    return resolved_at(&expanded, hops + 1);
                }
                let Some(name) = existing.file_name().map(OsStr::to_os_string) else {
                    return lexical(path);
                };
                rest.push(name);
                if !existing.pop() {
                    return lexical(path);
                }
            }
        }
    }
}

fn walk(
    root: &Path,
    directory: &Path,
    relative: &mut Vec<u8>,
    entries: &mut Vec<ManifestEntry>,
) -> Result<(), CasError> {
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        let path = entry.path();
        let before = relative.len();
        if !relative.is_empty() {
            relative.push(b'/');
        }
        relative.extend_from_slice(entry.file_name().as_bytes());
        if kind.is_symlink() {
            let target = fs::read_link(&path)?;
            let pointed = directory.join(&target);
            if !lexical(&pointed).starts_with(root) || !resolved(&pointed).starts_with(root) {
                return Err(CasError::SymlinkEscape {
                    link: PathBuf::from(OsStr::from_bytes(relative)),
                    target,
                });
            }
        } else if kind.is_dir() {
            walk(root, &path, relative, entries)?;
        } else if kind.is_file() {
            let mut file = open_plain_file(&path)?;
            let size = file.metadata()?.len();
            let digest = sha256_reader(&mut file)?;
            entries.push(ManifestEntry {
                path: relative.clone(),
                digest,
                size: Some(size),
            });
        }
        relative.truncate(before);
    }
    Ok(())
}

/// What [`Store::keep_snapshots`] did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct KeepReport {
    /// Snapshots kept whole, newest first.
    pub kept: Vec<Digest>,
    /// Snapshots dropped from the pin.
    pub dropped: Vec<Digest>,
    /// Unpinned data-only file objects removed.
    pub removed: usize,
}

impl Store {
    /// Store `manifest` (and its file objects unless `digest_only`) in `data`.
    pub fn put_snapshot(
        &self,
        root: &Path,
        manifest: &Manifest,
        digest_only: bool,
    ) -> Result<Digest, CasError> {
        if !digest_only {
            let mut seen = BTreeSet::new();
            for entry in manifest.entries() {
                if !seen.insert(&entry.digest) {
                    continue;
                }
                if self.has(&entry.digest) {
                    self.touch(NS_DATA, &entry.digest)?;
                    continue;
                }
                let mut file = open_plain_file(&root.join(OsStr::from_bytes(&entry.path)))?;
                self.put(NS_DATA, &mut file, &entry.digest)?;
            }
        }
        self.put_bytes(NS_DATA, &manifest.text())
    }

    /// Read, verify, and parse `snapshot`'s manifest.
    pub fn snapshot_manifest(&self, snapshot: &Digest) -> Result<Manifest, CasError> {
        Manifest::parse(&self.read(snapshot)?)
    }

    /// Digests referenced by `snapshot` missing from this store.
    pub fn snapshot_missing(&self, snapshot: &Digest) -> Result<Vec<Digest>, CasError> {
        Ok(self
            .snapshot_manifest(snapshot)?
            .object_digests()
            .into_iter()
            .filter(|d| !self.has(d))
            .collect())
    }

    /// Re-hash the snapshot's manifest and every file object.
    pub fn verify_snapshot(&self, snapshot: &Digest) -> Result<Manifest, CasError> {
        let manifest = self.snapshot_manifest(snapshot)?;
        for digest in manifest.object_digests() {
            self.verify(&digest)?;
        }
        Ok(manifest)
    }

    /// Snapshots `pins/prov/<name>` keeps whole, newest first.
    pub fn kept_snapshots(&self, name: &str) -> Result<Vec<Digest>, CasError> {
        Ok(self
            .snapshot_pin(name)?
            .snapshots
            .into_iter()
            .map(|(s, _)| s)
            .collect())
    }

    /// Every manifest pinned forever under `pins/prov/<name>`, sorted.
    pub fn kept_manifests(&self, name: &str) -> Result<Vec<Digest>, CasError> {
        let pin = self.snapshot_pin(name)?;
        let mut manifests: BTreeSet<Digest> = pin.manifests.into_iter().collect();
        manifests.extend(pin.snapshots.into_iter().map(|(s, _)| s));
        Ok(manifests.into_iter().collect())
    }

    fn snapshot_pin(&self, name: &str) -> Result<SnapshotPin, CasError> {
        check_name("pin name", name)?;
        let path = self.root().join("pins").join(PROV_PIN_OWNER).join(name);
        let mut text = String::new();
        let mut pin = SnapshotPin::default();
        match open_nofollow(&path).and_then(|mut f| f.read_to_string(&mut text)) {
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(pin),
            Err(e) => return Err(e.into()),
        }
        let mut in_manifests = false;
        for line in text.lines() {
            if line == MANIFESTS_LINE {
                in_manifests = true;
            } else if let Some(s) = line.strip_prefix(SNAPSHOT_LINE) {
                in_manifests = false;
                pin.snapshots.push((Digest::parse(s.trim())?, Vec::new()));
            } else if let Ok(d) = Digest::parse(line.trim()) {
                if in_manifests {
                    pin.manifests.push(d);
                } else if let Some((_, digests)) = pin.snapshots.last_mut() {
                    digests.push(d);
                }
            }
        }
        Ok(pin)
    }

    /// Update `pins/prov/<name>` to keep the newest [`KEEP_SNAPSHOTS`] whole and prune dropped files.
    pub fn keep_snapshots(&self, name: &str, snapshots: &[Digest]) -> Result<KeepReport, CasError> {
        use std::fmt::Write as _;
        check_name("pin name", name)?;
        let mut kept = Vec::new();
        for s in snapshots {
            if kept.len() < KEEP_SNAPSHOTS && !kept.contains(s) {
                kept.push(s.clone());
            }
        }
        let _lock = self.lock_gc()?;
        let before = self.snapshot_pin(name)?;
        let mut manifests: BTreeSet<Digest> = before.manifests.into_iter().collect();
        manifests.extend(before.snapshots.iter().map(|(s, _)| s.clone()));
        manifests.extend(snapshots.iter().cloned());

        let mut text = format!("# {MANIFEST_V1} snapshots of {name}, newest first\n");
        let mut pinned_now = manifests.clone();
        for s in &kept {
            let _ = writeln!(text, "{SNAPSHOT_LINE}{s}\n{s}");
            let objects = match self.snapshot_manifest(s) {
                Ok(m) => m.object_digests(),
                Err(e) if e.is_not_found() => BTreeSet::new(),
                Err(e) => return Err(e),
            };
            for d in objects {
                let _ = writeln!(text, "{d}");
                pinned_now.insert(d);
            }
        }
        let _ = writeln!(text, "{MANIFESTS_LINE}");
        for m in &manifests {
            let _ = writeln!(text, "{m}");
        }
        self.write_pin_text(PROV_PIN_OWNER, name, &text)?;

        let mut report = KeepReport {
            kept: kept.clone(),
            ..KeepReport::default()
        };
        let mut candidates = BTreeSet::new();
        for (s, digests) in before.snapshots {
            if !kept.contains(&s) {
                report.dropped.push(s.clone());
                candidates.extend(digests.into_iter().filter(|d| *d != s));
            }
        }
        if !candidates.is_empty() {
            let pinned = self.pinned()?;
            for d in candidates {
                if !pinned.contains(&d)
                    && !pinned_now.contains(&d)
                    && !self.namespaces_of(&d)?.iter().any(|ns| ns != NS_DATA)
                    && self.remove_object(&d)?
                {
                    report.removed += 1;
                }
            }
        }
        Ok(report)
    }
}

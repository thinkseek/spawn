//! Disk usage sampling, workspace breakdown, and `spawn storage` dispatch.

use std::path::{Path, PathBuf};

mod d6_ops;

pub(crate) use d6_ops::{USAGE, ensure_store_gc_fence_bound};

use serde_json::{Value, json};
use spawn_postgres::PostgresStore;

pub(crate) fn command(rest: &[String]) -> Result<i32, String> {
    match rest.split_first() {
        Some((verb, tail)) if verb == "disks" => crate::disk::command(tail),
        _ => d6_ops::command(rest),
    }
}

pub(crate) const SAMPLE_EVERY_MS: i64 = 3_600_000;
const RETRY_MS: i64 = 60_000;
pub(crate) const ARCHIVE: &str = ".transcripts";
pub(crate) const PROGRESS: &str = ".transcripts-progress";
pub(crate) const SHARED_CACHES: &str = ".caches";
const CACHEDIR_TAG_SIGNATURE: &[u8] = b"Signature: 8a477f597d28d172789f06886806bc55";
pub(crate) const WORKSPACE_BREAKDOWN_MAX_ENTRIES: usize = 200_000;
pub(crate) const WORKSPACE_BREAKDOWN_TOP_LIMIT: usize = 32;
const BUILD_CACHE_DIRS: &str = "target .zig-cache zig-out node_modules .venv __pycache__ \
    .pytest_cache .mypy_cache .ruff_cache .cache dist build";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SharedCacheSizes {
    pub(crate) path: PathBuf,
    pub(crate) sizes: Sizes,
    pub(crate) enabled: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct WorkspaceDiskUsage {
    pub(crate) name: String,
    pub(crate) total_bytes: u64,
    pub(crate) repo_bytes: u64,
    pub(crate) git_bytes: u64,
    pub(crate) build_cache_bytes: u64,
    pub(crate) files: u64,
    pub(crate) truncated: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct WorkspaceBreakdown {
    pub(crate) workspace_count: usize,
    pub(crate) total_bytes: u64,
    pub(crate) repo_bytes: u64,
    pub(crate) git_bytes: u64,
    pub(crate) build_cache_bytes: u64,
    pub(crate) files: u64,
    pub(crate) truncated: bool,
    pub(crate) workspaces: Vec<WorkspaceDiskUsage>,
}

pub(crate) fn is_cachedir_tagged(dir: &Path) -> bool {
    use rustix::fs::{FileType, Mode, OFlags};
    let Ok(tag) = rustix::fs::open(
        dir.join("CACHEDIR.TAG"),
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    ) else {
        return false;
    };
    if !rustix::fs::fstat(&tag)
        .is_ok_and(|s| FileType::from_raw_mode(s.st_mode) == FileType::RegularFile)
    {
        return false;
    }
    let (mut head, mut got) = ([0_u8; CACHEDIR_TAG_SIGNATURE.len()], 0);
    while got < head.len() {
        match rustix::io::read(&tag, &mut head[got..]) {
            Ok(0) | Err(_) => break,
            Ok(n) => got += n,
        }
    }
    head[..got] == *CACHEDIR_TAG_SIGNATURE
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Sizes {
    pub(crate) bytes: u64,
    pub(crate) files: u64,
}

pub(crate) fn walk(path: &Path, skip: &[PathBuf]) -> Sizes {
    let (mut sizes, mut pending) = (Sizes::default(), vec![path.to_path_buf()]);
    while let Some(dir) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            let child = entry.path();
            if skip.contains(&child) {
                continue;
            }
            if kind.is_dir() {
                pending.push(child);
            } else if kind.is_file()
                && let Ok(m) = entry.metadata()
            {
                sizes.bytes = sizes.bytes.saturating_add(m.len());
                sizes.files += 1;
            }
        }
    }
    sizes
}

pub(crate) fn archive_path(root: &Path) -> PathBuf {
    root.join(ARCHIVE)
}
pub(crate) fn archive(root: &Path) -> Sizes {
    walk(&archive_path(root), &[])
}

pub(crate) const TEST_SCHEMAS_SEEN: &str = "test-schemas-seen.json";

pub(crate) fn workspaces(root: &Path) -> Sizes {
    walk(
        root,
        &[
            root.join(ARCHIVE),
            root.join(PROGRESS),
            root.join(SHARED_CACHES),
            root.join(spawn_host::workspace::BACKEND_MARKER),
            root.join(TEST_SCHEMAS_SEEN),
            root.join(format!("{TEST_SCHEMAS_SEEN}.partial")),
        ],
    )
}

pub(crate) fn shared_cache_sizes(path: &Path) -> Sizes {
    if std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_dir()) {
        walk(path, &[])
    } else {
        Sizes::default()
    }
}

pub(crate) fn shared_caches_with(
    root: Option<&Path>,
    lookup: &dyn Fn(&str) -> Option<String>,
) -> Option<SharedCacheSizes> {
    if let Ok(Some(configured)) = crate::runtime::resolve_shared_build_cache(lookup, root) {
        return Some(SharedCacheSizes {
            sizes: shared_cache_sizes(&configured),
            path: configured,
            enabled: true,
        });
    }
    let default_dir = root?.join(SHARED_CACHES);
    std::fs::symlink_metadata(&default_dir)
        .is_ok_and(|m| m.file_type().is_dir())
        .then(|| SharedCacheSizes {
            sizes: walk(&default_dir, &[]),
            path: default_dir,
            enabled: false,
        })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UsageBucket {
    Repo,
    Git,
    BuildCache,
}

fn is_build_cache_dir(dir: &Path, name: &std::ffi::OsStr) -> bool {
    name.to_str()
        .is_some_and(|r| BUILD_CACHE_DIRS.split_whitespace().any(|n| n == r))
        || is_cachedir_tagged(dir)
}

fn measure_workspace_dir(name: String, dir: PathBuf, remaining: &mut usize) -> WorkspaceDiskUsage {
    let (mut usage, mut pending) = (
        WorkspaceDiskUsage {
            name,
            ..Default::default()
        },
        vec![(dir, UsageBucket::Repo)],
    );
    while let Some((cur, bucket)) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(&cur) else {
            continue;
        };
        for entry in entries.flatten() {
            if *remaining == 0 {
                usage.truncated = true;
                return usage;
            }
            *remaining -= 1;
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            let cname = entry.file_name();
            if kind.is_dir() {
                let cpath = entry.path();
                let next = match bucket {
                    UsageBucket::Repo if cname == ".git" => UsageBucket::Git,
                    UsageBucket::Repo if is_build_cache_dir(&cpath, &cname) => {
                        UsageBucket::BuildCache
                    }
                    other => other,
                };
                pending.push((cpath, next));
            } else if kind.is_file()
                && let Ok(meta) = entry.metadata()
            {
                let len = meta.len();
                let target = match if bucket == UsageBucket::Repo && cname == ".git" {
                    UsageBucket::Git
                } else {
                    bucket
                } {
                    UsageBucket::Repo => &mut usage.repo_bytes,
                    UsageBucket::Git => &mut usage.git_bytes,
                    UsageBucket::BuildCache => &mut usage.build_cache_bytes,
                };
                *target = target.saturating_add(len);
                usage.total_bytes = usage.total_bytes.saturating_add(len);
                usage.files += 1;
            }
        }
    }
    usage
}

pub(crate) fn workspace_breakdown(root: &Path, max_entries: usize) -> WorkspaceBreakdown {
    let Ok(entries) = std::fs::read_dir(root) else {
        return WorkspaceBreakdown::default();
    };
    let mut candidates: Vec<(String, PathBuf)> = entries
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|k| k.is_dir()))
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            (!name.starts_with('.')).then(|| (name, e.path()))
        })
        .collect();
    candidates.sort_by(|(a, _), (b, _)| a.cmp(b));
    let mut remaining = max_entries;
    let mut measured = Vec::with_capacity(candidates.len());
    let mut out = WorkspaceBreakdown {
        workspace_count: candidates.len(),
        ..Default::default()
    };
    for (name, path) in candidates {
        let ws = measure_workspace_dir(name, path, &mut remaining);
        out.total_bytes = out.total_bytes.saturating_add(ws.total_bytes);
        out.repo_bytes = out.repo_bytes.saturating_add(ws.repo_bytes);
        out.git_bytes = out.git_bytes.saturating_add(ws.git_bytes);
        out.build_cache_bytes = out.build_cache_bytes.saturating_add(ws.build_cache_bytes);
        out.files = out.files.saturating_add(ws.files);
        out.truncated |= ws.truncated;
        measured.push(ws);
    }
    measured.sort_by(|a, b| {
        b.total_bytes
            .cmp(&a.total_bytes)
            .then_with(|| a.name.cmp(&b.name))
    });
    measured.truncate(WORKSPACE_BREAKDOWN_TOP_LIMIT);
    out.workspaces = measured;
    out
}

pub(crate) fn projects_path() -> PathBuf {
    PathBuf::from(crate::runtime::claude_projects())
}

pub(crate) const SESSION_BACKUP_STATUS: &str = "SPAWN_SESSION_BACKUP_STATUS";

pub(crate) fn session_backup_status() -> Option<PathBuf> {
    crate::env_value(SESSION_BACKUP_STATUS)
        .filter(|p| !p.trim().is_empty())
        .map(PathBuf::from)
}

pub(crate) fn session_backup_bytes(status: Option<&Path>) -> Option<u64> {
    serde_json::from_str::<Value>(&std::fs::read_to_string(status?).ok()?).ok()?["estimated_bytes"]
        .as_u64()
}

pub(crate) fn record(
    archive: Sizes,
    projects: Sizes,
    database: Option<u64>,
    session_backups: Option<u64>,
) -> Value {
    let mut rec = json!({
        "type": "host.storage",
        "archive_bytes": archive.bytes, "archive_files": archive.files,
        "projects_bytes": projects.bytes, "projects_files": projects.files,
    });
    if let Some(d) = database {
        rec["database_bytes"] = json!(d);
    }
    if let Some(s) = session_backups {
        rec["session_backup_bytes"] = json!(s);
    }
    rec
}

pub(crate) fn database_bytes(store: &PostgresStore) -> Option<u64> {
    store.database_size().ok()?["bytes"].as_u64()
}

pub(crate) struct Sampler {
    root: Option<PathBuf>,
    projects: PathBuf,
    status: Option<PathBuf>,
    last_ms: Option<i64>,
}

impl Sampler {
    pub(crate) fn new(root: Option<&Path>) -> Self {
        Self::with(root, projects_path()).with_status(session_backup_status())
    }

    pub(crate) fn with(root: Option<&Path>, projects: PathBuf) -> Self {
        Self {
            root: root.map(Path::to_path_buf),
            projects,
            status: None,
            last_ms: None,
        }
    }

    pub(crate) fn with_status(mut self, status: Option<PathBuf>) -> Self {
        self.status = status;
        self
    }

    pub(crate) fn due(&self, now_ms: i64) -> bool {
        self.last_ms
            .is_none_or(|last| now_ms.saturating_sub(last) >= SAMPLE_EVERY_MS)
    }

    pub(crate) fn measure(&self, database: Option<u64>) -> Value {
        record(
            self.root.as_deref().map(archive).unwrap_or_default(),
            walk(&self.projects, &[]),
            database,
            session_backup_bytes(self.status.as_deref()),
        )
    }

    pub(crate) fn check_with(
        &mut self,
        now_ms: i64,
        database: impl FnOnce() -> Option<u64>,
        write: impl FnOnce(&Value) -> Result<i64, String>,
    ) -> Result<Option<String>, String> {
        if !self.due(now_ms) {
            return Ok(None);
        }
        let sample = self.measure(database());
        if let Err(e) = write(&sample) {
            self.last_ms = Some(now_ms.saturating_sub(SAMPLE_EVERY_MS - RETRY_MS));
            return Err(format!("storage sample: {e}"));
        }
        self.last_ms = Some(now_ms);
        Ok(Some(format!(
            "storage: the archive holds {} in {} files, Claude Code's projects {} in {} files",
            crate::disk::gib(sample["archive_bytes"].as_u64().unwrap_or_default()),
            sample["archive_files"],
            crate::disk::gib(sample["projects_bytes"].as_u64().unwrap_or_default()),
            sample["projects_files"],
        )))
    }

    pub(crate) fn check(
        &mut self,
        store: &PostgresStore,
        now_ms: i64,
    ) -> Result<Option<String>, String> {
        self.check_with(
            now_ms,
            || database_bytes(store),
            |s| store.host_record(s).map_err(|e| e.to_string()),
        )
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::{SAMPLE_EVERY_MS, Sampler, Sizes, archive, walk, workspaces};
    use serde_json::json;
    use std::path::{Path, PathBuf};

    pub(crate) fn scratch(case: &str) -> PathBuf {
        static CALLS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let call = CALLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let parent = std::env::temp_dir();
        std::fs::create_dir_all(&parent).expect("tmp");
        let path = parent.join(format!(
            "spawn-storage-{}-{nanos:x}-{call}-{case}",
            std::process::id()
        ));
        std::fs::create_dir(&path).unwrap_or_else(|e| panic!("scratch {}: {e}", path.display()));
        path
    }

    pub(crate) fn file(path: &Path, bytes: usize) {
        std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        std::fs::write(path, vec![0_u8; bytes]).expect("write");
    }

    #[test]
    fn walk_sampler_and_shared_caches_matrix() {
        use std::os::unix::fs::PermissionsExt;

        let root = scratch("storage-all");
        let ext = scratch("storage-ext");
        file(&ext.join("out.bin"), 9999);
        file(&root.join(".transcripts/a/a1.jsonl"), 3000);
        file(&root.join(".transcripts-progress/a/x.json"), 70);
        file(&root.join(".caches/zig/a.o"), 1200);
        std::os::unix::fs::symlink(ext.join("out.bin"), root.join(".caches/link.bin")).unwrap();
        file(&root.join(spawn_host::workspace::BACKEND_MARKER), 4);
        file(&root.join("agent_c/src/big.bin"), 2000);
        std::os::unix::fs::symlink(root.join(".transcripts"), root.join("agent_c/link")).unwrap();
        assert_eq!(
            (
                archive(&root),
                workspaces(&root),
                super::shared_caches_with(Some(&root), &|k| (k == "SPAWN_SHARED_BUILD_CACHES")
                    .then(|| "1".into()))
                .unwrap()
                .sizes,
            ),
            (
                Sizes {
                    bytes: 3000,
                    files: 1
                },
                Sizes {
                    bytes: 2000,
                    files: 1
                },
                Sizes {
                    bytes: 1200,
                    files: 1
                },
            )
        );

        let shut = root.join("shut");
        file(&shut.join("b"), 400);
        std::fs::set_permissions(&shut, std::fs::Permissions::from_mode(0o000)).unwrap();
        let readable = std::fs::read_dir(&shut).is_ok();
        let got = walk(&root.join("shut"), &[]);
        std::fs::set_permissions(&shut, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(got.bytes, if readable { 400 } else { 0 });

        let status = root.join("status.json");
        std::fs::write(
            &status,
            r#"{"at":1,"accounts":[],"estimated_bytes":41943040,"free_bytes":1}"#,
        )
        .unwrap();
        let mut sampler =
            Sampler::with(Some(&root), root.join("projects")).with_status(Some(status));
        let mut emitted = Vec::new();
        let mut record = |v: &serde_json::Value| {
            emitted.push(v.clone());
            Ok(i64::try_from(emitted.len()).unwrap())
        };
        assert!(
            sampler
                .check_with(1_000, || Some(7000), &mut record)
                .unwrap()
                .is_some()
        );
        assert!(
            sampler
                .check_with(1_000 + SAMPLE_EVERY_MS - 1, || None, |_| Ok(1))
                .unwrap()
                .is_none()
        );
        assert!(
            sampler
                .check_with(1_000 + SAMPLE_EVERY_MS, || None, &mut record)
                .unwrap()
                .is_some()
        );
        assert_eq!(
            (
                &emitted[0]["database_bytes"],
                &emitted[0]["session_backup_bytes"],
                emitted[1].get("database_bytes")
            ),
            (&json!(7000), &json!(41_943_040), None)
        );
        let t2 = 1_000 + 2 * SAMPLE_EVERY_MS;
        assert!(
            sampler
                .check_with(t2, || None, |_| Err("down".into()))
                .is_err()
        );
        assert!(!sampler.due(t2 + 59_999) && sampler.due(t2 + 60_000));
        for d in [root, ext] {
            let _ = std::fs::remove_dir_all(&d);
        }
    }

    #[test]
    fn workspace_breakdown_classification_truncation_and_top32_matrix() {
        const CARGO_TAG_SIG: &str = "Signature: 8a477f597d28d172789f06886806bc55\n# cargo\n";
        let ext = scratch("storage-bd-ext");
        file(&ext.join("out.bin"), 9999);
        let bd = scratch("bd");
        file(&bd.join("ws_big/.git/objects/pack"), 400);
        file(&bd.join("ws_big/src/main.rs"), 150);
        file(&bd.join("ws_big/target/a"), 10);
        std::fs::create_dir_all(bd.join("ws_big/tagged")).unwrap();
        std::fs::write(bd.join("ws_big/tagged/CACHEDIR.TAG"), CARGO_TAG_SIG).unwrap();
        file(&bd.join("ws_big/tagged/blob"), 300);
        std::os::unix::fs::symlink(&ext, bd.join("ws_big/ext_link")).unwrap();
        let full = super::workspace_breakdown(&bd, 10_000);
        assert_eq!(
            (
                full.workspaces[0].git_bytes,
                full.workspaces[0].repo_bytes,
                full.workspaces[0].build_cache_bytes
            ),
            (400, 150, 310 + CARGO_TAG_SIG.len() as u64)
        );
        assert!(super::workspace_breakdown(&bd, 2).truncated);

        let top = scratch("top32");
        for i in 0..35_usize {
            file(
                &top.join(format!("ws_{i:02}/f.bin")),
                if i < 2 { 500 } else { 100 + i },
            );
        }
        let capped = super::workspace_breakdown(&top, 10_000);
        assert_eq!(
            (
                capped.workspace_count,
                capped.workspaces.len(),
                capped.workspaces[0].name.as_str(),
                capped.workspaces[2].name.as_str()
            ),
            (35, 32, "ws_00", "ws_34")
        );
        for d in [ext, bd, top] {
            let _ = std::fs::remove_dir_all(&d);
        }
    }
}
